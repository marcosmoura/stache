//! The single-writer actor: it owns [`TilingState`], applies pure transitions
//! and publishes immutable snapshots.
//!
//! [`Engine::turn`] is the whole loop body and takes its time from a [`Clock`],
//! so tests drive it deterministically; [`spawn_actor`] wraps it in a std thread
//! that sleeps on the mailbox until work, a geometry deadline or cancellation.
//! Native reads happen in the [`EffectRunner`], never in the actor, and their
//! results come back as tagged completions. Frame writes are the one mutation:
//! [`FrameControl`] gates and tracks them.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use stache_macos::applications::LifecycleKind;
use stache_macos::windows::{
    ApplicationChange, EventQueue, WindowChange, WindowEventKind, WindowInstance,
};
use stache_macos::{ApplicationId, DisplayId};
use stache_sdk::CancellationToken;

mod borders;
mod diag;
mod frames;
mod lanes;

pub use borders::BorderNotes;
#[cfg(test)]
pub use borders::ENGINE_FAULT;
pub use diag::Diag;
pub use frames::{DRAIN_QUANTUM, DrainOutcome, FRAME_PLAN_DEADLINE, FrameControl, FrameJob};
pub use lanes::{READ_THREAD_PREFIX, READ_WORKERS};

use crate::animation::{AnimationControl, AnimationJob, AnimationSettings};
use crate::backend::WindowBackend;
use crate::drag::{ButtonState, DragSignal, GESTURE_TIMEOUT, LostCause, RELEASE_POLL};
use crate::events::{Ingress, RETIME_EPSILON, Wake, flush_period};
use crate::state::{
    AppInfo, Cause, CompletionResult, Effect, Health, HealthFault, Input, Phase, Scope, Stamp,
    TabOutbox, TilingSnapshot, TilingState, transition,
};
use crate::visibility::{
    ApplicationActions, Exec, FallbackDone, Observation, Planned, VisibilityControl,
};
use crate::workspaces::visibility_requirement;

/// Inputs processed before the loop re-checks cancellation and timers.
pub const MAX_INPUTS_PER_TURN: usize = 256;
/// Effects queued for the effects thread, and reads queued over every lane.
pub const RUNNER_CAPACITY: usize = 64;
/// Wait budget for one backend hop.
pub const BACKEND_BUDGET: Duration = Duration::from_secs(5);
/// How long after a native tab group event the application is listed again, so
/// `AppKit`'s transient window states have passed.
pub const TAB_SETTLE_DELAY: Duration = Duration::from_millis(150);
/// Settle listings repeated for windows that were still in transition.
pub const MAX_TAB_SETTLE_RETRIES: u8 = 4;
/// The waits before each time-based retry of a transient track failure (an
/// application that has not finished launching). After the last one the
/// application is left to the activation and relaunch retries.
pub const TRACK_RETRY_BACKOFF: [Duration; 5] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
/// The waits before each re-read of a tracked window known without a
/// `CGWindowID` or without a frame (adopted while macOS was still churning its
/// accessibility elements, for example during a display change). After the
/// last one the window is left to later events and listings.
pub const INCOMPLETE_REREAD_BACKOFF: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];
/// The waits before each re-read of the active application's focused window
/// after an unresolved read (an Electron or Catalyst application right after an
/// unhide often answers with no focused window yet). After the last one the
/// focus is left to later events.
pub const FOCUS_REREAD_BACKOFF: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];
/// The actor thread name.
pub const ACTOR_THREAD_NAME: &str = "stache-tiling-actor";

/// A monotonic time source.
pub trait Clock: Send + Sync {
    /// The current instant.
    fn now(&self) -> Instant;
}

/// The real clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant { Instant::now() }
}

/// A manually advanced clock for deterministic tests.
#[cfg(any(test, feature = "testing"))]
pub struct ManualClock {
    base: Instant,
    offset: Mutex<Duration>,
}

#[cfg(any(test, feature = "testing"))]
impl Default for ManualClock {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            offset: Mutex::new(Duration::ZERO),
        }
    }
}

#[cfg(any(test, feature = "testing"))]
impl ManualClock {
    /// Moves time forward.
    pub fn advance(&self, by: Duration) {
        *self.offset.lock().unwrap_or_else(PoisonError::into_inner) += by;
    }
}

#[cfg(any(test, feature = "testing"))]
impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.base + *self.offset.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Read-only application facts (the production one wraps `NSWorkspace`).
pub trait AppDirectory: Send + Sync {
    /// Every running application with metadata.
    fn running(&self) -> Vec<AppInfo>;
    /// One application's metadata, when known.
    fn describe(&self, application: ApplicationId) -> Option<AppInfo>;
}

/// The latest published snapshot, swapped under a short lock.
pub struct SnapshotCell {
    current: Mutex<Arc<TilingSnapshot>>,
}

impl Default for SnapshotCell {
    fn default() -> Self {
        Self {
            current: Mutex::new(Arc::new(TilingSnapshot::initial())),
        }
    }
}

impl SnapshotCell {
    /// The atomic snapshot; never a field-by-field sample.
    #[must_use]
    pub fn load(&self) -> Arc<TilingSnapshot> {
        Arc::clone(&self.current.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn publish(&self, snapshot: TilingSnapshot) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(snapshot);
    }
}

// ------------------------------------------------------------------ runner

/// Why an effect could not be queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerError {
    /// The bounded queue is full.
    Full,
    /// The runner stopped.
    Closed,
}

/// Executes read-only effects away from the actor.
pub trait EffectRunner: Send + Sync {
    /// Queues an effect without blocking.
    ///
    /// # Errors
    ///
    /// [`RunnerError`]: nothing was queued, so no completion will follow.
    fn submit(&self, effect: Effect) -> Result<(), RunnerError>;

    /// Stops accepting and joins any worker.
    fn close(&self);
}

/// What an effect needs to run.
#[derive(Clone)]
pub struct EffectEnv {
    /// The backend (reads, plus gated frame writes through [`FrameControl`]).
    pub backend: Arc<dyn WindowBackend>,
    /// Application facts.
    pub directory: Arc<dyn AppDirectory>,
    /// Where completions go.
    pub ingress: Arc<Ingress>,
    /// Cancels in-flight reads.
    pub cancel: CancellationToken,
    /// Gates and tracks frame writes.
    pub frames: Arc<FrameControl>,
    /// The visibility ledger, seal and executors.
    pub visibility: Arc<VisibilityControl>,
    /// Native hide, unhide and activation; `None` without an application
    /// observation (nothing is hidden and focus cannot activate).
    pub actions: Option<Arc<ApplicationActions>>,
    /// The animation worker handle: inert until an enabled configuration.
    pub animation: Arc<AnimationControl>,
    /// The native border route: the effects thread hides an application's
    /// borders through it right before `HideApps`. `None` composes none.
    pub borders: Option<Arc<crate::borders::SharedBorderRoute>>,
}

impl EffectEnv {
    fn deadline() -> Instant { Instant::now() + BACKEND_BUDGET }

    fn complete(&self, stamp: Stamp, result: CompletionResult) {
        // A closed mailbox means the actor is gone; nobody is waiting.
        let _ = self.ingress.submit(Input::Completion { stamp, result });
    }

    fn refresh(&self, stamp: Stamp, application: ApplicationId) {
        let outcome = self.backend.refresh(
            stamp.epoch,
            application,
            self.cancel.clone(),
            Some(Self::deadline()),
        );
        self.complete(stamp, CompletionResult::Refresh(application, outcome));
    }

    fn snapshot(&self, stamp: Stamp, window: WindowInstance) {
        let outcome = self.backend.snapshot(window, &self.cancel, Some(Self::deadline()));
        self.complete(stamp, CompletionResult::Snapshot(window, outcome));
    }

    fn read_focus(&self, stamp: Stamp, application: ApplicationId) {
        let outcome = self.backend.focused_window(
            stamp.epoch,
            application,
            &self.cancel,
            Some(Self::deadline()),
        );
        self.complete(stamp, CompletionResult::Focus(application, outcome));
    }

    /// Runs one effect. Reads (`track`, `refresh`, `untrack`, `snapshot`, the
    /// application listing) and the gated frame write; the write is the only
    /// path that can move a window.
    #[allow(clippy::too_many_lines)] // one linear dispatch over every effect
    pub fn run(&self, effect: &Effect) {
        match *effect {
            Effect::Track { stamp, application, pid } => {
                let outcome = self.backend.track(
                    stamp.epoch,
                    application,
                    pid,
                    self.cancel.clone(),
                    Some(Self::deadline()),
                );
                self.complete(stamp, CompletionResult::Track(application, outcome));
            }
            Effect::Refresh { stamp, application } => self.refresh(stamp, application),
            Effect::ReadFocus { stamp, application } => self.read_focus(stamp, application),
            Effect::Snapshot { stamp, window } => self.snapshot(stamp, window),
            // The window server's frame; without one, the snapshot as before.
            // Only a frame the in-flight write explains; any other (a
            // fullscreen entry, a user drag) gets the full read at once.
            Effect::ReadGeometry {
                stamp,
                window,
                cg_window_id,
                start,
                target,
            } => {
                let frame = (!self.cancel.is_cancelled())
                    .then(|| self.backend.window_bounds(cg_window_id))
                    .flatten()
                    .filter(|frame| crate::state::explained_by_travel(frame, &start, &target));
                match frame {
                    Some(frame) => self.complete(stamp, CompletionResult::Geometry(window, frame)),
                    None => self.snapshot(stamp, window),
                }
            }
            Effect::Untrack { stamp, application } => {
                let _ = self.backend.untrack(
                    stamp.epoch,
                    application,
                    &self.cancel,
                    Some(Self::deadline()),
                );
            }
            Effect::ListApplications { stamp } => {
                let apps = self.directory.running();
                let _ = self.ingress.submit(Input::Applications { stamp, apps });
            }
            Effect::WriteFrame {
                stamp,
                revision,
                plan_sequence,
                window,
                cg_window_id,
                target,
                components,
                from,
                animate,
                refresh_hz,
                display,
                cross_display,
            } => {
                if animate {
                    let job = AnimationJob {
                        stamp,
                        revision,
                        plan_sequence,
                        window,
                        cg_window_id,
                        from,
                        target,
                        components,
                        period: flush_period(refresh_hz),
                        display,
                        cross_display,
                        settings: AnimationSettings::default(),
                    };
                    // Accepted: the worker acknowledges and finishes it. Refused
                    // (disabled, stopped, full): written directly below.
                    if self.animation.submit(job).is_ok() {
                        return;
                    }
                }
                // Asynchronous: the reply posts the completion and finishes the
                // write from the shard thread (or inline when the write is inert),
                // so this runner never waits on a native frame write.
                let ingress = Arc::clone(&self.ingress);
                let frames = Arc::clone(&self.frames);
                let job = FrameJob {
                    generation: stamp.registry,
                    revision,
                    plan_sequence,
                    window,
                    target,
                    components,
                };
                self.frames.submit_direct(&*self.backend, &self.cancel, &job, move |outcome| {
                    // A closed mailbox means the actor is gone; nobody waits.
                    let _ = ingress.submit(Input::Completion {
                        stamp,
                        result: CompletionResult::Frame {
                            window,
                            plan_sequence,
                            revision,
                            outcome,
                        },
                    });
                    frames.finish(window, plan_sequence);
                });
            }
            Effect::CancelFrame { window } => self.frames.cancel(window),
            Effect::HideApps {
                stamp,
                ref applications,
                defer_fallback,
            } => {
                // Every application's borders hide first, all at once, and the
                // effects thread waits at most `BORDER_HIDE_WAIT` in total for
                // the main thread to order them out. The hides are never
                // delayed further for borders.
                if let Some(route) = &self.borders {
                    let _ = route.hide_applications_bounded(applications);
                }
                let exec = self.exec(stamp);
                if defer_fallback {
                    // A refused hide's fallback waits for the batch's
                    // `HideFallback`, queued after the shows.
                    let sent = self.visibility.execute_public_hides(&exec, applications);
                    for (&application, sent) in applications.iter().zip(sent) {
                        if let Some(sent) = sent {
                            self.hide_finished(stamp, application, sent);
                        }
                    }
                } else {
                    let sent = self.visibility.execute_hides(&exec, applications);
                    for (&application, sent) in applications.iter().zip(sent) {
                        self.hide_finished(stamp, application, sent);
                    }
                }
            }
            Effect::HideFallback { stamp } => {
                for done in self.visibility.execute_deferred_fallbacks(&self.exec(stamp)) {
                    match done {
                        FallbackDone::Hide(application, sent) => {
                            self.hide_finished(stamp, application, sent);
                        }
                        FallbackDone::Unhide(application) => {
                            self.complete(stamp, CompletionResult::Visibility(application));
                        }
                    }
                }
            }
            Effect::UnhideApp { stamp, application } => {
                // A refused unhide's fallback waits for the batch's
                // `HideFallback`, which completes it.
                if self.visibility.execute_unhide(&self.exec(stamp), application) {
                    self.complete(stamp, CompletionResult::Visibility(application));
                }
            }
            Effect::ActivateApp { stamp, application } => {
                self.visibility.execute_activate(&self.exec(stamp), application);
                self.complete(stamp, CompletionResult::Visibility(application));
            }
            Effect::Focus { stamp, window } => {
                self.visibility.execute_focus(
                    &self.exec(stamp),
                    &self.frames,
                    stamp.registry,
                    window,
                );
                self.visibility.finish_focus();
                // The actor re-orders the window's border above it on this
                // completion.
                if let Some(route) = &self.borders {
                    route.note_raised(window);
                }
                self.complete(stamp, CompletionResult::Visibility(window.application()));
            }
            Effect::Publish => {}
        }
    }

    /// One hide's outcome is known: completes it.
    fn hide_finished(&self, stamp: Stamp, application: ApplicationId, sent: bool) {
        // A hide that provably did not go out must not leave the borders gated
        // until a shown observation that never comes.
        if !sent && let Some(route) = &self.borders {
            route.note_application_shown(application);
        }
        self.complete(stamp, CompletionResult::Visibility(application));
    }

    /// The kept hide fallbacks will never run: each refused hide is reported
    /// not sent and its borders are released.
    pub fn abandon_deferred_fallbacks(&self) {
        for application in self.visibility.abandon_deferred_fallbacks() {
            if let Some(route) = &self.borders {
                route.note_application_shown(application);
            }
        }
    }

    fn exec(&self, stamp: Stamp) -> Exec<'_> {
        Exec {
            actions: self.actions.as_deref(),
            backend: &*self.backend,
            epoch: stamp.epoch,
            cancel: &self.cancel,
        }
    }

    /// An effect that will never run (the worker was cancelled).
    pub fn discard(&self, effect: &Effect) {
        match *effect {
            Effect::WriteFrame { window, plan_sequence, .. } => {
                self.frames.finish(window, plan_sequence);
            }
            Effect::HideApps { ref applications, .. } => {
                for &application in applications {
                    self.visibility.cancel_planned(Planned::Hide(application));
                }
            }
            Effect::HideFallback { .. } => self.abandon_deferred_fallbacks(),
            Effect::UnhideApp { application, .. } => {
                self.visibility.cancel_planned(Planned::Unhide(application));
            }
            Effect::ActivateApp { application, .. } => {
                self.visibility.cancel_planned(Planned::Activate(application));
            }
            Effect::Focus { .. } => self.visibility.finish_focus(),
            _ => {}
        }
    }
}

/// Runs each effect inline on submit. Deterministic; used by tests.
pub struct InlineRunner {
    env: EffectEnv,
}

impl InlineRunner {
    /// An inline runner.
    #[must_use]
    pub const fn new(env: EffectEnv) -> Self { Self { env } }
}

impl EffectRunner for InlineRunner {
    fn submit(&self, effect: Effect) -> Result<(), RunnerError> {
        self.env.run(&effect);
        Ok(())
    }

    fn close(&self) {}
}

/// The effects thread and the read lanes.
///
/// The effects thread drains a bounded queue in submission order; the read
/// lanes (see [`lanes`]) are drained by [`READ_WORKERS`] workers. Hide, unhide,
/// activation, focus, frame dispatch, application listing and frame
/// cancellation go to the effects thread; reads go to their application's
/// lane.
pub struct ThreadRunner {
    sender: Mutex<Option<SyncSender<Effect>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    pool: lanes::SharedPool,
    readers: Vec<Mutex<Option<JoinHandle<()>>>>,
    _cancel_listener: stache_sdk::CancelListener,
}

/// The effects thread name.
pub const EFFECTS_THREAD_NAME: &str = "stache-tiling-effects";

impl ThreadRunner {
    /// Starts the effects worker with a queue of `capacity` effects and the
    /// read workers with `capacity` queued reads over every lane.
    ///
    /// # Errors
    ///
    /// A thread could not be spawned (the ones already started are joined).
    pub fn spawn(env: EffectEnv, capacity: usize) -> io::Result<Self> {
        let pool: lanes::SharedPool = Arc::new(lanes::ReadPool::new(capacity));
        let mut readers: Vec<Mutex<Option<JoinHandle<()>>>> = Vec::with_capacity(READ_WORKERS);
        let stop = |pool: &lanes::ReadPool, readers: Vec<Mutex<Option<JoinHandle<()>>>>| {
            pool.close();
            for reader in readers {
                if let Some(handle) = reader.into_inner().unwrap_or_else(PoisonError::into_inner) {
                    let _ = handle.join();
                }
            }
        };
        for n in 1..=READ_WORKERS {
            let worker_pool = Arc::clone(&pool);
            let worker_env = env.clone();
            match std::thread::Builder::new()
                .name(format!("{READ_THREAD_PREFIX}-{n}"))
                .spawn(move || worker_pool.work(&worker_env))
            {
                Ok(handle) => readers.push(Mutex::new(Some(handle))),
                Err(error) => {
                    stop(&pool, readers);
                    return Err(error);
                }
            }
        }
        let (sender, receiver) = sync_channel::<Effect>(capacity.max(1));
        let effects_pool = Arc::clone(&pool);
        let cancel = env.cancel.clone();
        let worker =
            std::thread::Builder::new().name(EFFECTS_THREAD_NAME.to_owned()).spawn(move || {
                while let Ok(effect) = receiver.recv() {
                    if env.cancel.is_cancelled() {
                        env.discard(&effect);
                    } else {
                        env.run(&effect);
                    }
                    if let Effect::Focus { window, .. } = effect {
                        effects_pool.focus_finished(window.application());
                    }
                }
                // A batch whose `HideFallback` never came: nothing runs them.
                env.abandon_deferred_fallbacks();
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                stop(&pool, readers);
                return Err(error);
            }
        };
        let listener_pool = Arc::clone(&pool);
        let cancel_listener = cancel.on_cancel(Arc::new(move || listener_pool.cancelled()));
        Ok(Self {
            sender: Mutex::new(Some(sender)),
            worker: Mutex::new(Some(worker)),
            pool,
            readers,
            _cancel_listener: cancel_listener,
        })
    }

    /// Reads queued on the lanes and not started.
    #[cfg(test)]
    pub(crate) fn queued_reads(&self) -> usize { self.pool.queued() }

    /// Reads started on the lanes so far.
    #[cfg(test)]
    pub(crate) fn started_reads(&self) -> usize { self.pool.started() }

    /// Applications with a lane or a focus count.
    #[cfg(test)]
    pub(crate) fn lane_entries(&self) -> (usize, usize) { self.pool.tracked_applications() }

    fn close_admission(&self) {
        drop(self.sender.lock().unwrap_or_else(PoisonError::into_inner).take());
        self.pool.close();
    }
}

/// Joins the thread in `slot` if it finishes within `timeout`. A thread that
/// does not finish keeps its handle in `slot` (never detached) so a retry can
/// join it. `true` when nothing is left to join.
pub fn join_within(slot: &Mutex<Option<JoinHandle<()>>>, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now().checked_add(timeout);
    loop {
        {
            let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
            match guard.as_ref() {
                None => return true,
                Some(handle) if handle.is_finished() => {
                    let handle = guard.take();
                    drop(guard);
                    if let Some(handle) = handle {
                        let _ = handle.join();
                    }
                    return true;
                }
                Some(_) => {}
            }
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

impl ThreadRunner {
    /// Closes admission and joins the effects worker and every read worker if
    /// they end within `timeout`, one bound for all of them.
    ///
    /// A worker stuck in a native call is not detached: its handle stays so a
    /// later call can join it. `true` when every worker is joined.
    #[must_use]
    pub fn close_within(&self, timeout: Duration) -> bool {
        self.close_admission();
        let deadline = Instant::now().checked_add(timeout);
        let left = || deadline.map_or(timeout, |d| d.saturating_duration_since(Instant::now()));
        let mut joined = join_within(&self.worker, left());
        for reader in &self.readers {
            joined &= join_within(reader, left());
        }
        joined
    }
}

impl EffectRunner for ThreadRunner {
    fn submit(&self, effect: Effect) -> Result<(), RunnerError> {
        if let Some(application) = lanes::read_application(&effect) {
            return self.pool.submit(application, effect);
        }
        let sender = self.sender.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Some(sender) = sender else {
            return Err(RunnerError::Closed);
        };
        // Counted before it can run, so a focus read submitted from now on
        // waits for it; a refused one counts as finished at once.
        let focus = match effect {
            Effect::Focus { window, .. } => Some(window.application()),
            _ => None,
        };
        if let Some(application) = focus {
            self.pool.focus_submitted(application);
        }
        sender.try_send(effect).map_err(|error| {
            if let Some(application) = focus {
                self.pool.focus_finished(application);
            }
            match error {
                TrySendError::Full(_) => RunnerError::Full,
                TrySendError::Disconnected(_) => RunnerError::Closed,
            }
        })
    }

    fn close(&self) {
        self.close_admission();
        let worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        for reader in &self.readers {
            let handle = reader.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
    }
}

// ------------------------------------------------------------------- engine

/// What one turn did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Inputs applied.
    pub processed: usize,
    /// When the next geometry flush is due.
    pub next_deadline: Option<Instant>,
    /// The actor can no longer continue.
    pub halted: bool,
}

/// The actor loop body.
pub struct Engine {
    state: Option<TilingState>,
    ingress: Arc<Ingress>,
    cell: Arc<SnapshotCell>,
    runner: Arc<dyn EffectRunner>,
    sink: Arc<EventQueue>,
    clock: Arc<dyn Clock>,
    halted: bool,
    hook: Option<Arc<dyn Fn() + Send + Sync>>,
    rates: BTreeMap<DisplayId, Option<f64>>,
    frames: Option<Arc<FrameControl>>,
    visibility: Option<Arc<VisibilityControl>>,
    /// The native border engine (actor thread only), when composed.
    border_side: Option<borders::BorderSide>,
    animation: Option<Arc<AnimationControl>>,
    /// The generation's published-state point; `None` publishes nothing.
    published: Option<crate::published::Publication>,
    last_admission: crate::events::AdmissionStats,
    /// The drag gesture being timed and when it is abandoned.
    gesture_watch: Option<(u64, Instant)>,
    /// Whether a mouse button is physically held; `None` reads nothing and
    /// gestures start only at the tap's down.
    buttons: Option<Arc<dyn ButtonState>>,
    /// Applications that were ours to unhide and still read hidden.
    released_hidden: BTreeSet<ApplicationId>,
    /// Native tab group settle listings: when each application is listed and
    /// how many times a listing already had to be repeated.
    settle: BTreeMap<ApplicationId, SettleEntry>,
    /// Backoff of transient track failures.
    track_retry: BTreeMap<ApplicationId, TrackRetry>,
    /// Backoff of re-reads of incomplete windows.
    incomplete: BTreeMap<WindowInstance, IncompleteRetry>,
    /// Backoff of the unresolved focus read of the active application, keyed
    /// by the state's `PendingFocus::reread`.
    focus_reread: Option<FocusReread>,
    /// This turn's `Focus` effects (and the focus reads of their applications
    /// queued after them), sent within the turn's visibility batch: after the
    /// hides of the applications that are not frontmost.
    deferred_focus: Vec<Effect>,
    /// A batch kept hide fallbacks whose `HideFallback` could not be queued:
    /// the next turn queues it.
    fallback_owed: bool,
    /// Since when each application has had parked windows (status).
    park_since: BTreeMap<ApplicationId, Instant>,
    /// When each restore was acknowledged: it settles once its echoes passed.
    restore_acked: BTreeMap<WindowInstance, Instant>,
    /// Failed park or restore writes already logged.
    park_failed_logged: BTreeSet<WindowInstance>,
    /// When each application last read shown (the activation grace).
    shown_at: BTreeMap<ApplicationId, Instant>,
    diag: Diag,
}

/// The active application's time-based focus re-read.
#[derive(Clone, Copy, Debug)]
struct FocusReread {
    key: (ApplicationId, u64),
    due: Option<Instant>,
    /// Re-reads issued so far.
    attempts: u8,
}

/// How long after an application reads shown the ledger triggers of
/// forced-visible parking wait for an activation that may still follow
/// (option A: an activation is decided by its focus read, never by a park).
pub const ACTIVATION_GRACE: Duration = Duration::from_millis(100);

/// How long a restore's settle echoes are absorbed after its acknowledgement
/// before the window's frames are ordinary again (forced-visible parking).
pub const RESTORE_ECHO_SETTLE: Duration = Duration::from_millis(300);

/// The answer to [`Input::StopParking`]: the windows whose restore the stop
/// turn left queued or running, once that turn ran (forced-visible parking,
/// part 03). Clones share one answer.
#[derive(Clone, Default)]
pub struct StopAck(Arc<(Mutex<Option<Vec<WindowInstance>>>, std::sync::Condvar)>);

impl StopAck {
    /// A fresh, unanswered acknowledgement.
    #[must_use]
    pub fn new() -> Self { Self::default() }

    /// Answers with the restored windows; a second answer is ignored.
    pub fn answer(&self, windows: Vec<WindowInstance>) {
        let (slot, ready) = &*self.0;
        let mut answer = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if answer.is_none() {
            *answer = Some(windows);
        }
        drop(answer);
        ready.notify_all();
    }

    /// Waits at most `timeout` for the answer.
    #[must_use]
    pub fn wait(&self, timeout: Duration) -> Option<Vec<WindowInstance>> {
        let (slot, ready) = &*self.0;
        ready
            .wait_timeout_while(
                slot.lock().unwrap_or_else(PoisonError::into_inner),
                timeout,
                |answer| answer.is_none(),
            )
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .clone()
    }
}

impl std::fmt::Debug for StopAck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("StopAck") }
}

impl PartialEq for StopAck {
    fn eq(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

/// Writes `home` to every parked window before the seal (forced-visible
/// parking, part 03; overview decision 10): one actor turn releases them and
/// queues their restore writes, then this waits for those writes. Everything
/// fits in `budget` (the frame drain's). `Err` is the stop note of a turn or a
/// write that did not answer in time; nothing is owed for it, and the seal
/// that follows makes a write still queued inert.
///
/// # Errors
///
/// The note when the actor or a restore write did not answer within `budget`.
pub fn restore_parked_before_seal(
    ingress: &Ingress,
    frames: &FrameControl,
    budget: Duration,
) -> Result<usize, String> {
    let started = Instant::now();
    let ack = StopAck::new();
    if ingress.submit(Input::StopParking(ack.clone())).is_err() {
        return Err("parked windows were not restored: the actor is gone".to_owned());
    }
    let Some(windows) = ack.wait(budget) else {
        return Err(
            "parked windows were not restored: the stop turn did not run in time".to_owned(),
        );
    };
    let left = budget.saturating_sub(started.elapsed());
    if frames.wait_windows_idle(&windows, left, &CancellationToken::new()) {
        Ok(windows.len())
    } else {
        Err(format!(
            "{} parked window restore(s) did not answer before the seal",
            windows.len()
        ))
    }
}

/// One incomplete window's time-based re-read.
#[derive(Clone, Copy, Debug, Default)]
struct IncompleteRetry {
    due: Option<Instant>,
    /// Re-reads issued so far.
    attempts: u8,
}

/// One application's time-based track retry.
#[derive(Clone, Copy, Debug, Default)]
struct TrackRetry {
    due: Option<Instant>,
    /// Retries issued so far.
    attempts: u8,
    /// A retry was submitted and the state has not consumed it yet.
    submitted: bool,
    /// The backoff schedule ran out.
    gave_up: bool,
}

/// One application's pending settle listing.
#[derive(Clone, Copy, Debug, Default)]
struct SettleEntry {
    due: Option<Instant>,
    attempts: u8,
}

/// A move or resize notification, a window snapshot event, a read answering
/// one, or the readback of our own frame write.
const fn observes_geometry(input: &Input) -> bool {
    match input {
        Input::Window(event) => matches!(
            event.kind,
            WindowEventKind::Window {
                change: WindowChange::Moved | WindowChange::Resized,
                ..
            } | WindowEventKind::Snapshot { .. }
        ),
        Input::Completion { result, .. } => matches!(
            result,
            CompletionResult::Snapshot(..)
                | CompletionResult::Geometry(..)
                | CompletionResult::Frame { .. }
        ),
        _ => false,
    }
}

/// One item of a turn's visibility batch, in send order.
#[derive(Clone, Debug, PartialEq)]
enum Outgoing {
    /// One `HideApps` of these applications.
    Hides(Vec<ApplicationId>),
    /// A planned unhide or desktop host activation.
    Show(Planned),
    /// A held-back transition effect (`Focus`, or a focus read after it).
    Transition(Effect),
}

/// Orders one turn's planned requests and held-back focus effects:
///
/// 1. the hides of every application that is not `frontmost`, together;
/// 2. what makes the target frontmost: the unhide of a windowless desktop host
///    (it shows nothing), the desktop host activation, then each `Focus`
///    preceded by the planned unhide of its application;
/// 3. the hide of `frontmost`, after the activation, so macOS does not pick
///    another application to activate, together with the hide of `last`;
/// 4. every remaining unhide.
///
/// `last` is the hide macOS would refuse in step 1 because nothing else stays
/// visible (see [`crate::workspaces::last_of_early_hides`]). It moves to step
/// 3 when an unhide goes out before that point; otherwise it goes right after
/// the first remaining unhide, so something is shown before it (or last, when
/// the batch shows nothing at all).
fn order_batch(
    planned: Vec<Planned>,
    focus: Vec<Effect>,
    frontmost: Option<ApplicationId>,
    last: Option<ApplicationId>,
    host: &dyn Fn(ApplicationId) -> bool,
) -> Vec<Outgoing> {
    let mut hides = Vec::new();
    let mut front_hide = Vec::new();
    let mut last_hide = None;
    let mut activations = Vec::new();
    let mut unhides = Vec::new();
    for request in planned {
        match request {
            Planned::Hide(application) if Some(application) == frontmost => {
                front_hide.push(application);
            }
            Planned::Hide(application) if Some(application) == last => {
                last_hide = Some(application);
            }
            Planned::Hide(application) => hides.push(application),
            Planned::Activate(_) => activations.push(request),
            Planned::Unhide(_) => unhides.push(request),
        }
    }
    let mut batch = Vec::new();
    if !hides.is_empty() {
        batch.push(Outgoing::Hides(hides));
    }
    let (host_unhides, mut unhides): (Vec<_>, Vec<_>) = unhides
        .into_iter()
        .partition(|request| matches!(request, Planned::Unhide(application) if host(*application)));
    batch.extend(host_unhides.into_iter().map(Outgoing::Show));
    batch.extend(activations.into_iter().map(Outgoing::Show));
    for effect in focus {
        if let Effect::Focus { window, .. } = &effect
            && let Some(index) = unhides
                .iter()
                .position(|request| *request == Planned::Unhide(window.application()))
        {
            batch.push(Outgoing::Show(unhides.remove(index)));
        }
        batch.push(Outgoing::Transition(effect));
    }
    let shown = |batch: &[Outgoing]| {
        batch.iter().any(|item| matches!(item, Outgoing::Show(Planned::Unhide(_))))
    };
    let mut unhides = unhides.into_iter();
    if let Some(application) = last_hide.take_if(|_| shown(&batch)) {
        front_hide.push(application);
    }
    if !front_hide.is_empty() {
        batch.push(Outgoing::Hides(front_hide));
    }
    if let Some(application) = last_hide {
        batch.extend(unhides.next().map(Outgoing::Show));
        batch.push(Outgoing::Hides(vec![application]));
    }
    batch.extend(unhides.map(Outgoing::Show));
    batch
}

const fn effect_stamp(effect: &Effect) -> Option<Stamp> {
    match effect {
        Effect::Track { stamp, .. }
        | Effect::Refresh { stamp, .. }
        | Effect::Snapshot { stamp, .. }
        | Effect::ReadGeometry { stamp, .. }
        | Effect::ReadFocus { stamp, .. }
        | Effect::Untrack { stamp, .. }
        | Effect::ListApplications { stamp }
        | Effect::HideApps { stamp, .. }
        | Effect::HideFallback { stamp }
        | Effect::UnhideApp { stamp, .. }
        | Effect::ActivateApp { stamp, .. }
        | Effect::Focus { stamp, .. }
        | Effect::WriteFrame { stamp, .. } => Some(*stamp),
        Effect::CancelFrame { .. } | Effect::Publish => None,
    }
}

impl Engine {
    /// An engine over `state`.
    #[must_use]
    pub fn new(
        state: TilingState,
        ingress: Arc<Ingress>,
        cell: Arc<SnapshotCell>,
        runner: Arc<dyn EffectRunner>,
        sink: Arc<EventQueue>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            state: Some(state),
            ingress,
            cell,
            runner,
            sink,
            clock,
            halted: false,
            hook: None,
            rates: BTreeMap::new(),
            frames: None,
            visibility: None,
            border_side: None,
            animation: None,
            published: None,
            last_admission: crate::events::AdmissionStats::default(),
            gesture_watch: None,
            buttons: None,
            released_hidden: BTreeSet::new(),
            settle: BTreeMap::new(),
            track_retry: BTreeMap::new(),
            incomplete: BTreeMap::new(),
            focus_reread: None,
            deferred_focus: Vec::new(),
            fallback_owed: false,
            park_since: BTreeMap::new(),
            restore_acked: BTreeMap::new(),
            park_failed_logged: BTreeSet::new(),
            shown_at: BTreeMap::new(),
            diag: Diag::default(),
        }
    }

    /// Reports phase changes, failed applications, missing frames, intents and
    /// visibility requests through the host logger.
    pub fn set_logger(
        &mut self,
        logger: Option<stache_sdk::ScopedLogger>,
        origin: crate::logclock::LogOrigin,
    ) {
        self.diag = Diag::new(logger, origin);
    }

    /// Calls `hook` at the start of every turn (tests use it to stall the actor).
    pub fn set_turn_hook(&mut self, hook: Arc<dyn Fn() + Send + Sync>) { self.hook = Some(hook); }

    /// Shares the animation control: the engine copies its instant-fallback
    /// applications into the state before each transition and reports lease
    /// problems and terminations to it.
    pub fn set_animation_control(&mut self, animation: Arc<AnimationControl>) {
        self.animation = Some(animation);
    }

    /// Sets the button state source: a move or resize of a tiled window while a
    /// button is held starts a gesture, and a held gesture whose up never
    /// arrives ends when the source shows the release.
    pub fn set_button_state(&mut self, buttons: Arc<dyn ButtonState>) {
        self.buttons = Some(buttons);
    }

    /// Shares the frame issuance control with the runner's environment.
    pub fn set_frame_control(&mut self, frames: Arc<FrameControl>) { self.frames = Some(frames); }

    /// Shares the visibility control with the runner's environment. The actor
    /// is its only planner and observer.
    pub fn set_visibility_control(&mut self, visibility: Arc<VisibilityControl>) {
        self.visibility = Some(visibility);
    }

    /// Hands the native border engine to the actor, which owns it from now on.
    /// The engine follows `borders.enabled` of the accepted configuration, so a
    /// disabled configuration creates no overlay.
    pub fn set_border_engine(
        &mut self,
        engine: crate::borders::BorderEngine,
        notes: BorderNotes,
        lifecycle: Arc<crate::borders::BorderLifecycle>,
    ) {
        let side = borders::BorderSide::new(engine, notes, lifecycle);
        // A queued Space fact wakes the actor like a sink notification does.
        let ingress = Arc::clone(&self.ingress);
        side.set_space_waker(Arc::new({
            let ingress = Arc::clone(&ingress);
            move || ingress.notify_sink()
        }));
        // So does a note from live follow (a private hide, unhide, reorder, close).
        side.set_live_waker(Arc::new(move || ingress.notify_sink()));
        self.border_side = Some(side);
    }

    /// Forwards each published snapshot's display projection to `publisher`
    /// when the projection changed.
    pub fn set_state_publisher(
        &mut self,
        publisher: stache_sdk::StatePublisher<crate::published::TilingPublishedState>,
    ) {
        self.published = Some(crate::published::Publication::new(publisher));
    }

    /// The published snapshot cell.
    #[must_use]
    pub fn cell(&self) -> Arc<SnapshotCell> { Arc::clone(&self.cell) }

    fn route(&self, kind: &WindowEventKind) -> Option<DisplayId> {
        match kind {
            WindowEventKind::Window {
                window,
                change: WindowChange::Moved | WindowChange::Resized,
            } => self.state.as_ref().and_then(|state| state.display_of(*window)),
            _ => None,
        }
    }

    /// Drains the sink, admits, applies up to [`MAX_INPUTS_PER_TURN`] inputs and
    /// publishes.
    pub fn turn(&mut self) -> Turn {
        if self.halted {
            return Turn {
                processed: 0,
                next_deadline: None,
                halted: true,
            };
        }
        if let Some(hook) = &self.hook {
            hook();
        }
        let now = self.clock.now();
        self.ingress.take_sink_dirty();
        // Space and Mission Control facts first: the gate must be current before
        // any input's border update.
        self.poll_border_spaces(now);
        let batch = self.sink.drain();
        let routed: Vec<_> = batch
            .events
            .into_iter()
            .map(|event| {
                let route = self.route(&event.kind);
                (event, route)
            })
            .collect();
        let inputs = self.ingress.with(|pipeline| {
            pipeline.admit_sink_drop(batch.dropped);
            for (event, route) in routed {
                pipeline.admit_event(event, route, now);
            }
            let mut inputs = pipeline.take(MAX_INPUTS_PER_TURN);
            inputs.extend(pipeline.due_geometry(now));
            inputs
        });
        let mut processed = 0;
        for input in inputs {
            if !self.apply(input, now) {
                return Turn {
                    processed,
                    next_deadline: None,
                    halted: true,
                };
            }
            processed += 1;
        }
        let (visibility_due, planned) = self.reconcile_visibility(now);
        let (parked, grace_due) = self.park_after_plan(&planned, now);
        let restore_due = self.settle_restores(now);
        self.publish_if_changed(processed + usize::from(parked || restore_due.1));
        let restore_due = restore_due.0;
        let gesture_due = self.watch_gesture(now);
        let settle_due = self.fire_settles(now);
        let retry_due = self.fire_track_retries(now);
        let incomplete_due = self.fire_incomplete_rereads(now);
        let focus_due = self.fire_focus_rereads(now);
        let borders_due = self.tick_borders(now);
        let geometry = self.ingress.with(|pipeline| pipeline.geometry().next_deadline());
        Turn {
            processed,
            next_deadline: [
                geometry,
                gesture_due,
                visibility_due,
                settle_due,
                retry_due,
                incomplete_due,
                focus_due,
                borders_due,
                restore_due,
                grace_due,
            ]
            .into_iter()
            .flatten()
            .min(),
            halted: false,
        }
    }

    /// Takes what the transition asked of the clock: log the tab group
    /// handovers and schedule one coalesced settle listing per application.
    ///
    /// A fresh trigger arms the timer once (further triggers while it waits are
    /// coalesced into it). A retry, requested because a listing skipped windows
    /// that were still in transition, arms it again until the retries run out;
    /// then the windows still waiting for a successor are closed for real.
    fn note_tab_outbox(&mut self, state: &TilingState, outbox: TabOutbox, now: Instant) {
        for (old, new) in outbox.handovers {
            self.diag.handover(state, old, new);
        }
        for note in outbox.notes {
            self.diag.slot_note(state, note);
        }
        for (application, retry) in outbox.settle {
            let entry = self.settle.entry(application).or_default();
            if retry {
                entry.attempts = entry.attempts.saturating_add(1);
                let expired = entry.attempts > MAX_TAB_SETTLE_RETRIES;
                self.diag.settle_retry(state, application, entry.attempts, expired);
                if expired {
                    self.settle.remove(&application);
                    let _ = self.ingress.submit(Input::SettleExpired(application));
                    continue;
                }
            } else if entry.due.is_none() {
                entry.attempts = 0;
            }
            entry.due.get_or_insert(now + TAB_SETTLE_DELAY);
        }
    }

    /// Lists the applications whose settle delay passed (as a tab-settle
    /// unconfirmed marking, so the one reconcile path issues the refresh) and
    /// returns when the next one is due.
    fn fire_settles(&mut self, now: Instant) -> Option<Instant> {
        let due: Vec<ApplicationId> = self
            .settle
            .iter()
            .filter(|(_, entry)| entry.due.is_some_and(|due| due <= now))
            .map(|(application, _)| *application)
            .collect();
        for application in due {
            if let Some(entry) = self.settle.get_mut(&application) {
                entry.due = None;
                if entry.attempts == 0 {
                    self.settle.remove(&application);
                }
            }
            let _ = self
                .ingress
                .submit(Input::Unconfirmed(Scope::App(application), Cause::TabSettle));
        }
        self.settle.values().filter_map(|entry| entry.due).min()
    }

    /// Retries the applications whose track failed for a plausibly transient
    /// reason (typically one that is still launching), on the
    /// [`TRACK_RETRY_BACKOFF`] schedule, and returns when the next retry is due.
    /// The backoff is bounded; later attempts remain the activation, relaunch
    /// and sign-of-life retries of the state.
    fn fire_track_retries(&mut self, now: Instant) -> Option<Instant> {
        let state = self.state.as_ref()?;
        self.track_retry.retain(|application, entry| {
            let live = state.startup.failed.contains(application)
                || state.startup.awaiting.contains(application)
                || state.startup.transient.contains(application);
            live && (entry.gave_up || state.apps.contains_key(application))
        });
        for application in &state.startup.transient {
            let entry = self.track_retry.entry(*application).or_default();
            if entry.submitted || entry.due.is_some() || entry.gave_up {
                continue;
            }
            let Some(delay) = TRACK_RETRY_BACKOFF.get(usize::from(entry.attempts)).copied() else {
                entry.gave_up = true;
                self.diag.track_gave_up(state, *application, entry.attempts);
                continue;
            };
            entry.due = Some(now + delay);
            self.diag.track_retry_armed(state, *application, entry.attempts + 1, delay);
        }
        // A submitted retry is consumed once the state no longer lists the failure.
        for (application, entry) in &mut self.track_retry {
            if entry.submitted && !state.startup.transient.contains(application) {
                entry.submitted = false;
            }
        }
        let mut next: Option<Instant> = None;
        for (application, entry) in &mut self.track_retry {
            let Some(due) = entry.due else { continue };
            if due <= now {
                entry.due = None;
                entry.attempts += 1;
                entry.submitted = true;
                let _ = self.ingress.submit(Input::RetryTrack(*application));
            } else {
                next = Some(next.map_or(due, |other| other.min(due)));
            }
        }
        next
    }

    /// Re-reads tracked windows known without a `CGWindowID` or a frame on the
    /// [`INCOMPLETE_REREAD_BACKOFF`] schedule, and returns when the next re-read
    /// is due. A window that becomes complete or leaves is forgotten.
    fn fire_incomplete_rereads(&mut self, now: Instant) -> Option<Instant> {
        let Some(state) = self.state.as_ref() else {
            self.incomplete.clear();
            return None;
        };
        let incomplete: BTreeSet<WindowInstance> = state.incomplete_windows().collect();
        self.incomplete.retain(|token, _| incomplete.contains(token));
        let mut next: Option<Instant> = None;
        for token in incomplete {
            let entry = self.incomplete.entry(token).or_default();
            let due = if let Some(due) = entry.due {
                due
            } else {
                let Some(delay) =
                    INCOMPLETE_REREAD_BACKOFF.get(usize::from(entry.attempts)).copied()
                else {
                    continue;
                };
                *entry.due.insert(now + delay)
            };
            if due <= now {
                entry.due = None;
                entry.attempts = entry.attempts.saturating_add(1);
                let _ = self.ingress.submit(Input::RereadIncomplete(token));
                // Arm the next wait at once so the turn wakes for it.
                if let Some(delay) =
                    INCOMPLETE_REREAD_BACKOFF.get(usize::from(entry.attempts)).copied()
                {
                    let due = now + delay;
                    entry.due = Some(due);
                    next = Some(next.map_or(due, |other| other.min(due)));
                }
            } else {
                next = Some(next.map_or(due, |other| other.min(due)));
            }
        }
        next
    }

    /// Re-reads the active application's focused window after an unresolved
    /// read, on the [`FOCUS_REREAD_BACKOFF`] schedule, and returns when the
    /// next re-read is due. Nothing is armed while a read is in flight; the
    /// backoff ends with the state's `PendingFocus::reread` or when the schedule
    /// runs out.
    fn fire_focus_rereads(&mut self, now: Instant) -> Option<Instant> {
        let Some(key) = self.state.as_ref().and_then(|state| state.pending_focus.reread) else {
            self.focus_reread = None;
            return None;
        };
        let inflight = self
            .state
            .as_ref()
            .is_some_and(|state| state.pending_focus.inflight.contains(&key.0));
        let entry = match &mut self.focus_reread {
            Some(entry) if entry.key == key => entry,
            slot => slot.insert(FocusReread { key, due: None, attempts: 0 }),
        };
        if inflight {
            return None;
        }
        let due = if let Some(due) = entry.due {
            due
        } else {
            let delay = FOCUS_REREAD_BACKOFF.get(usize::from(entry.attempts)).copied()?;
            *entry.due.insert(now + delay)
        };
        if due > now {
            return Some(due);
        }
        entry.due = None;
        entry.attempts = entry.attempts.saturating_add(1);
        let _ = self.ingress.submit(Input::RereadFocus(key.0));
        None
    }

    /// Times the drag gesture in progress. One that outlives
    /// [`GESTURE_TIMEOUT`] is abandoned as a lost observation (no up is
    /// invented), so a missed up cannot hold the planner back forever. Returns
    /// when the actor must wake for it.
    ///
    /// While the gesture waits for its up and a button state source exists, the
    /// actor also wakes every [`RELEASE_POLL`] and ends the gesture when no
    /// button is held (the tap missed the up). Nothing wakes without a gesture.
    fn watch_gesture(&mut self, now: Instant) -> Option<Instant> {
        let current = self.state.as_ref().and_then(TilingState::drag_gesture);
        let Some(id) = current else {
            self.gesture_watch = None;
            return None;
        };
        let held = self.state.as_ref().is_some_and(|state| state.drag.awaits_release());
        let due = match self.gesture_watch {
            Some((watched, due)) if watched == id => due,
            _ => now + GESTURE_TIMEOUT,
        };
        // A gesture the tap's down started gives the tap's own up one poll
        // period first: a quick click's up is usually just behind its down.
        let tap_started = self
            .state
            .as_ref()
            .and_then(|state| state.drag.gesture.as_ref())
            .is_some_and(|gesture| gesture.epoch.is_some());
        let grace = tap_started && now + GESTURE_TIMEOUT < due + RELEASE_POLL;
        let poll = match (&self.buttons, held) {
            (Some(buttons), true) => {
                if grace || buttons.held() {
                    Some(now + RELEASE_POLL)
                } else {
                    let _ = self.ingress.submit(Input::Drag(DragSignal::Released));
                    None
                }
            }
            _ => None,
        };
        self.gesture_watch = Some((id, due));
        if now >= due {
            // The lost signal is applied by the next turn; stop timing meanwhile.
            let _ = self.ingress.submit(Input::Drag(DragSignal::Lost(LostCause::Timeout)));
            self.gesture_watch = None;
            return None;
        }
        Some(poll.map_or(due, |poll| poll.min(due)))
    }

    /// Applies one input; `false` when the actor halted.
    fn apply(&mut self, input: Input, now: Instant) -> bool {
        if let (Input::Displays(layout), Some(state)) = (&input, &self.state)
            && state.displays_unchanged(layout)
        {
            return true;
        }
        let retime = matches!(input, Input::Displays(_));
        // A switch (intent or native activation) retries abandoned hides. A
        // focus refused because its workspace is inactive is no switch: it
        // sends nothing native (decided before the transition, with the
        // intent's own rule, so every other input keeps its order).
        let refused = match (&input, &self.state) {
            (Input::Intent(crate::intent::Intent::FocusWorkspace(name)), Some(state)) => {
                state.refuses_focus(name)
            }
            _ => false,
        };
        if matches!(input, Input::Intent(_) | Input::Activated(_))
            && !refused
            && let Some(visibility) = &self.visibility
        {
            visibility.rearm_abandoned();
        }
        self.observe_visibility(&input);
        if let Some((application, Observation::Shown)) = observed_visibility(&input) {
            self.shown_at.insert(application, now);
        }
        self.note_border_visibility(&input, now);
        self.log_input(&input);
        // Hiding the frontmost application makes the system activate another
        // one. When that one is being hidden by us too (its hide is in flight or
        // its hidden notice is still due), the activation is our own doing, not
        // the user's: acting on it would switch back and fight the switch.
        if let (Input::Activated(application), Some(visibility)) = (&input, &self.visibility)
            && visibility.hide_unsettled(*application)
        {
            return true;
        }
        let stop_ack = match &input {
            Input::StopParking(ack) => Some(ack.clone()),
            _ => None,
        };
        let Some(mut state) = self.state.take() else {
            if let Some(ack) = stop_ack {
                ack.answer(Vec::new());
            }
            return false;
        };
        // The runtime-owned hidden applications are an input of the pure
        // transition: their windows keep their layout slot.
        self.sync_owned_hidden(&mut state);
        // The same for the instant-fallback applications.
        // A rate or lag fallback whose cool-down passed ends here, before the
        // plan this input makes.
        if let Some(animation) = &self.animation {
            animation.expire_fallbacks(now);
            state.set_animation_fallback(animation.fallback_apps());
        }
        let lease = match &input {
            Input::Window(event) => match &event.kind {
                WindowEventKind::EnhancedUi { application, note } => Some((*application, *note)),
                _ => None,
            },
            _ => None,
        };
        let terminated = match &input {
            Input::Lifecycle {
                kind: LifecycleKind::Terminated,
                info,
            } => Some(info.application),
            _ => None,
        };
        // The button state is read only for a geometry observation, the one
        // input that can start or end a gesture by it.
        state.drag.button_held = self
            .buttons
            .as_ref()
            .filter(|_| observes_geometry(&input))
            .map(|buttons| buttons.held());
        let Ok((mut state, effects)) = catch_unwind(AssertUnwindSafe(|| transition(state, input)))
        else {
            self.fail_panicked();
            return false;
        };
        self.note_animation(&state, lease, terminated, now);
        if let Some(animation) = &self.animation {
            self.diag.animation_fallback(&state, &animation.take_fallback_events());
        }
        self.diag.observe(&state);
        self.diag.effects(&state, &effects);
        let outbox = state.take_tab_outbox();
        self.note_tab_outbox(&state, outbox, now);
        for (application, sign) in state.take_revived() {
            self.diag.revived(&state, application, sign);
        }
        // Parking first: only the unmanaged mark can park here (the ledger
        // facts of this turn are not known before its visibility plan), so the
        // dialog's transition parks at once and a plain switch never does. Its
        // writes are queued before this input's effects (overview decision 6).
        state.set_ledger_facts(BTreeMap::new());
        let (park_fx, park_changes) = state.park_step();
        // The transition may be the one that read an application visible again
        // (its shown observation): it stops being ours now, not at the next
        // input, so the border of a window nothing else will touch (a floating
        // one) is not left waiting for an unrelated input.
        self.sync_owned_hidden(&mut state);
        self.state = Some(state);
        // Borders first: an overlay of a window that left the visible workspace
        // is ordered out before this input's frame writes are queued.
        self.update_borders(now);
        self.dispatch(park_fx);
        self.dispatch(effects);
        self.note_parking(&park_changes, now);
        // The stop turn's restore writes are queued now: the runtime waits for
        // them before it seals (part 03).
        if let (Some(ack), Some(state)) = (stop_ack, &self.state) {
            ack.answer(state.restoring_windows());
        }
        if retime {
            self.retime(now);
        }
        true
    }

    /// Logs an input before the transition consumes it; a focus read answer
    /// with how long the read took.
    fn log_input(&self, input: &Input) {
        let Some(state) = &self.state else { return };
        self.diag.input(state, input);
        if let Input::Completion {
            result: CompletionResult::Focus(application, outcome),
            ..
        } = input
        {
            self.diag.focus_answer(state, *application, *outcome, self.clock.now());
        }
    }

    /// Copies the runtime-owned hidden applications into the pure state.
    ///
    /// Our unhide is done once the ledger releases the record, yet the
    /// application still reads hidden until its shown observation: it stays
    /// ours until then. Anything that reads visible is dropped.
    fn sync_owned_hidden(&mut self, state: &mut TilingState) {
        let Some(visibility) = &self.visibility else { return };
        self.released_hidden
            .retain(|application| state.apps.get(application).is_some_and(|app| app.hidden));
        let mut owned = visibility.hidden_apps();
        owned.extend(self.released_hidden.iter().copied());
        self.released_hidden.clone_from(&owned);
        state.set_owned_hidden(owned);
    }

    /// Tells the animation control what this turn changed for it: a
    /// terminated application is forgotten, and an application whose
    /// `AXEnhancedUserInterface` lease cannot be kept moves without animation
    /// (it turns the attribute back on in two consecutive batches, or it could
    /// not be turned off).
    fn note_animation(
        &self,
        state: &TilingState,
        lease: Option<(ApplicationId, stache_macos::windows::EnhancedUiNote)>,
        terminated: Option<ApplicationId>,
        now: Instant,
    ) {
        use stache_macos::windows::EnhancedUiNote;

        use crate::animation::FallbackReason;
        let Some(animation) = &self.animation else { return };
        if let Some(application) = terminated {
            animation.forget_application(application);
        }
        let Some((application, note)) = lease else { return };
        let Some(lease_stats) = state.enhanced_ui(application) else {
            return;
        };
        match note {
            EnhancedUiNote::ReEnabled { .. } if lease_stats.cannot_keep_up() => {
                animation.enter_fallback(application, FallbackReason::ReEnablesEnhancedUi, now);
            }
            EnhancedUiNote::SetFailed(_) if lease_stats.set_failed() => {
                animation.enter_fallback(application, FallbackReason::EnhancedUiStuck, now);
            }
            _ => {}
        }
    }

    /// Feeds the ledger what the actor just learned about an application's
    /// visibility, before the pure transition consumes the input.
    fn observe_visibility(&self, input: &Input) {
        let Some(visibility) = &self.visibility else { return };
        if let Some((application, observation)) = observed_visibility(input) {
            visibility.observe(application, observation);
        }
    }

    /// Tells the borders what the actor just learned about an application's
    /// visibility: an external hide orders its overlays out in this turn, a
    /// shown observation opens the show rule for its windows.
    fn note_border_visibility(&mut self, input: &Input, now: Instant) {
        let Some(side) = &mut self.border_side else { return };
        match observed_visibility(input) {
            Some((application, Observation::Hidden)) => side.application_hidden(application),
            Some((application, Observation::Shown)) => side.application_shown(now, application),
            _ => {}
        }
    }

    /// Diffs the new state into the native borders (before its effects go out).
    fn update_borders(&mut self, now: Instant) {
        if let (Some(side), Some(state)) = (&mut self.border_side, &self.state) {
            side.update(now, state);
        }
    }

    /// Drains the Space event mailbox into the border gate.
    fn poll_border_spaces(&mut self, now: Instant) {
        if let Some(side) = &mut self.border_side {
            side.poll_spaces(now);
        }
    }

    /// Shows the borders whose display frame passed; returns when the next one
    /// is due.
    fn tick_borders(&mut self, now: Instant) -> Option<Instant> {
        self.border_side.as_mut().and_then(|side| side.tick(now))
    }

    /// Plans hides and unhides from the visibility requirement and queues them,
    /// with this turn's held-back focus effects, in one ordered batch (see
    /// [`order_batch`]). Requirement-driven only: one request per application
    /// per turn, so a hide and an unhide of the same application never share a
    /// transition. Returns when the actor must wake to resolve a lost
    /// notification, and this turn's plan (for the parking step).
    fn reconcile_visibility(&mut self, now: Instant) -> (Option<Instant>, Vec<Planned>) {
        let focus = std::mem::take(&mut self.deferred_focus);
        let (Some(visibility), Some(state)) = (self.visibility.clone(), &self.state) else {
            self.dispatch_all(focus);
            return (None, Vec::new());
        };
        let stamp = state.stamp();
        let enabled = stamp.is_some() && state.frames.enabled;
        let requirement = visibility_requirement(state);
        let live = |application| state.apps.contains_key(&application);
        let planned = visibility.plan(&requirement, &live, enabled, now);
        let Some(stamp) = stamp else {
            self.dispatch_all(focus);
            return (visibility.next_deadline(now), planned);
        };
        self.diag.planned(state, &planned);
        self.diag.kept_last(state, requirement.kept_last);
        visibility.name_apps(
            planned
                .iter()
                .map(|request| match request {
                    Planned::Hide(application)
                    | Planned::Unhide(application)
                    | Planned::Activate(application) => *application,
                })
                .chain(focus.iter().filter_map(|effect| match effect {
                    Effect::Focus { window, .. } => Some(window.application()),
                    _ => None,
                }))
                .map(|application| (application, diag::label(state, application))),
            &live,
        );
        let host = |application| requirement.app(application).is_some_and(|app| app.host);
        let early: Vec<ApplicationId> = planned
            .iter()
            .filter_map(|request| match request {
                Planned::Hide(application) if state.active_application != Some(*application) => {
                    Some(*application)
                }
                _ => None,
            })
            .collect();
        let last = crate::workspaces::last_of_early_hides(state, &early);
        let batch = order_batch(planned.clone(), focus, state.active_application, last, &host);
        let mut kept_fallbacks = false;
        for item in batch {
            match item {
                Outgoing::Hides(applications) => {
                    let effect = Effect::HideApps {
                        stamp,
                        applications: applications.clone(),
                        defer_fallback: true,
                    };
                    match self.runner.submit(effect) {
                        Ok(()) => kept_fallbacks = true,
                        Err(error) => {
                            for application in applications {
                                visibility.cancel_planned(Planned::Hide(application));
                            }
                            self.note_runner_error(error);
                        }
                    }
                }
                Outgoing::Show(request) => {
                    let effect = match request {
                        Planned::Unhide(application) => Effect::UnhideApp { stamp, application },
                        Planned::Activate(application) => {
                            Effect::ActivateApp { stamp, application }
                        }
                        Planned::Hide(_) => continue,
                    };
                    match self.runner.submit(effect) {
                        Ok(()) => kept_fallbacks |= matches!(request, Planned::Unhide(_)),
                        Err(error) => {
                            visibility.cancel_planned(request);
                            self.note_runner_error(error);
                        }
                    }
                }
                Outgoing::Transition(effect) => self.dispatch_one(effect),
            }
        }
        // The fallbacks of refused hides and unhides go last, after every
        // other send.
        if kept_fallbacks || self.fallback_owed {
            let submitted = self.runner.submit(Effect::HideFallback { stamp });
            self.fallback_owed = submitted.is_err();
            if let Err(error) = submitted {
                self.note_runner_error(error);
            }
        }
        (visibility.next_deadline(now), planned)
    }

    /// The parking step after this turn's visibility plan: the ledger facts
    /// (including the hides just planned) are copied in, so trigger (c) never
    /// sees a plain switch, and the writes are queued. `true` when something
    /// changed, and when the earliest activation grace ends.
    fn park_after_plan(&mut self, planned: &[Planned], now: Instant) -> (bool, Option<Instant>) {
        self.shown_at
            .retain(|_, since| now.saturating_duration_since(*since) < ACTIVATION_GRACE);
        let grace_due = self.shown_at.values().map(|since| *since + ACTIVATION_GRACE).min();
        let Some(mut state) = self.state.take() else {
            return (false, grace_due);
        };
        if let Some(visibility) = &self.visibility {
            let apps: Vec<ApplicationId> =
                state.visibility_requirement().apps.iter().map(|app| app.application).collect();
            let mut facts = visibility.facts(apps, planned, now);
            for (application, fact) in &mut facts {
                fact.fresh_show = self.shown_at.contains_key(application);
            }
            state.set_ledger_facts(facts);
        }
        let (fx, changes) = state.park_step();
        self.state = Some(state);
        let moved = !fx.is_empty() || changes != crate::parking::ParkChanges::default();
        if moved {
            self.update_borders(now);
        }
        self.dispatch(fx);
        self.note_parking(&changes, now);
        (moved, grace_due)
    }

    /// Logs a parking step, times each parked application for status, logs
    /// newly failed writes and tells the visibility control which unhides
    /// must wait for a restore.
    fn note_parking(&mut self, changes: &crate::parking::ParkChanges, now: Instant) {
        let Some(state) = &self.state else { return };
        self.diag.parking(state, changes);
        let book = state.parking();
        let parked: BTreeSet<ApplicationId> =
            book.records.keys().map(WindowInstance::application).collect();
        self.park_since.retain(|application, _| parked.contains(application));
        for application in parked {
            self.park_since.entry(application).or_insert(now);
        }
        let failed: Vec<(WindowInstance, String)> = book
            .records
            .iter()
            .filter_map(|(token, record)| Some((*token, record.failed.clone()?)))
            .chain(
                book.restores
                    .iter()
                    .filter_map(|(token, restore)| Some((*token, restore.failed.clone()?))),
            )
            .collect();
        self.park_failed_logged.retain(|token| failed.iter().any(|(t, _)| t == token));
        for (token, reason) in failed {
            if self.park_failed_logged.insert(token) {
                self.diag.park_failed(state, token, &reason);
            }
        }
        if let Some(visibility) = &self.visibility {
            visibility.set_restoring(state.restoring_apps());
        }
    }

    /// Settles the restores whose acknowledgement is older than
    /// [`RESTORE_ECHO_SETTLE`]: their echoes have passed. Returns when the
    /// next one is due and whether one settled.
    fn settle_restores(&mut self, now: Instant) -> (Option<Instant>, bool) {
        let Some(state) = self.state.as_mut() else {
            self.restore_acked.clear();
            return (None, false);
        };
        let acked: BTreeSet<WindowInstance> = state
            .parking()
            .restores
            .iter()
            .filter(|(_, restore)| !restore.unacknowledged() && restore.failed.is_none())
            .map(|(token, _)| *token)
            .collect();
        self.restore_acked.retain(|token, _| acked.contains(token));
        let (mut next, mut settled) = (None::<Instant>, false);
        for token in acked {
            let due = *self.restore_acked.entry(token).or_insert(now) + RESTORE_ECHO_SETTLE;
            if now >= due {
                state.restore_settled(token);
                self.restore_acked.remove(&token);
                settled = true;
            } else {
                next = Some(next.map_or(due, |other| other.min(due)));
            }
        }
        (next, settled)
    }

    /// A refused visibility submission: a closed runner is a disconnect.
    fn note_runner_error(&self, error: RunnerError) {
        if error == RunnerError::Closed {
            let _ = self.ingress.submit(Input::Fault(HealthFault::Disconnected));
        }
    }

    /// Queues a transition's effects. A `Focus`, and a focus read of its
    /// application queued after it, is held back for the turn's visibility
    /// batch (see [`Self::reconcile_visibility`]).
    fn dispatch(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            let held = match &effect {
                Effect::Focus { .. } => true,
                Effect::ReadFocus { application, .. } => self.deferred_focus.iter().any(
                    |held| matches!(held, Effect::Focus { window, .. } if window.application() == *application),
                ),
                _ => false,
            };
            if held {
                self.deferred_focus.push(effect);
            } else {
                self.dispatch_one(effect);
            }
        }
    }

    fn dispatch_all(&self, effects: Vec<Effect>) {
        for effect in effects {
            self.dispatch_one(effect);
        }
    }

    fn dispatch_one(&self, effect: Effect) {
        if let Effect::CancelFrame { window } = effect {
            if let Some(frames) = &self.frames {
                frames.cancel(window);
            }
            return;
        }
        let Some(stamp) = effect_stamp(&effect) else { return };
        if let (Effect::Focus { .. }, Some(visibility)) = (&effect, &self.visibility) {
            visibility.note_focus_dispatched();
        }
        let frame = match (&effect, &self.frames) {
            (Effect::WriteFrame { window, plan_sequence, .. }, Some(frames)) => {
                frames.note_dispatched(*window, *plan_sequence);
                Some((Arc::clone(frames), *window, *plan_sequence))
            }
            _ => None,
        };
        if let Effect::ReadFocus { application, .. } = &effect {
            self.diag.focus_read_sent(*application, self.clock.now());
        }
        if let Err(error) = self.runner.submit(effect.clone()) {
            if let (Effect::Focus { .. }, Some(visibility)) = (&effect, &self.visibility) {
                visibility.finish_focus();
            }
            if let Some((frames, window, plan)) = frame {
                frames.note_not_queued(window, plan);
            }
            if error == RunnerError::Full {
                // Reservation failure is a visible failure, never success.
                let _ = self.ingress.submit(Input::Completion {
                    stamp,
                    result: CompletionResult::Rejected(effect),
                });
            } else {
                let _ = self.ingress.submit(Input::Fault(HealthFault::Disconnected));
            }
        }
    }

    fn retime(&mut self, now: Instant) {
        let Some(state) = &self.state else { return };
        let rates: BTreeMap<DisplayId, Option<f64>> =
            state.screens.iter().map(|screen| (screen.id, screen.refresh_hz)).collect();
        let same = rates.len() == self.rates.len()
            && rates.iter().all(|(id, hz)| {
                self.rates.get(id).is_some_and(|old| match (old, hz) {
                    (Some(a), Some(b)) => (a - b).abs() <= RETIME_EPSILON,
                    (a, b) => a == b,
                })
            });
        if same {
            return;
        }
        let periods: BTreeMap<DisplayId, Duration> =
            rates.iter().map(|(id, hz)| (*id, flush_period(*hz))).collect();
        // A border waits one frame of the slowest display (the safe side).
        if let (Some(side), Some(period)) = (&mut self.border_side, periods.values().max()) {
            side.set_frame_period(*period);
        }
        self.rates = rates;
        self.ingress.with(|pipeline| {
            pipeline.geometry_mut().retime(periods, |token| state.display_of(token), now);
        });
    }

    fn publish_if_changed(&mut self, processed: usize) {
        let admission = self.ingress.stats();
        if processed == 0 && admission == self.last_admission {
            return;
        }
        let Some(state) = &self.state else { return };
        let mut snapshot = state.snapshot();
        snapshot.admission = admission.clone();
        if let Some(visibility) = &self.visibility {
            snapshot.hidden_apps = visibility.owned();
        }
        let now = self.clock.now();
        for entry in &mut snapshot.parking {
            entry.since = self
                .park_since
                .get(&entry.application)
                .map(|since| now.saturating_duration_since(*since));
        }
        if let Some(animation) = &self.animation {
            let now = self.clock.now();
            snapshot.animation_fallbacks = animation
                .fallback_entries()
                .into_iter()
                .map(|entry| {
                    (
                        entry,
                        entry.until.map(|until| until.saturating_duration_since(now)),
                    )
                })
                .collect();
        }
        self.last_admission = admission;
        self.cell.publish(snapshot);
        // After the swap, so every key the published state names already
        // resolves against the runtime snapshot.
        if let Some(published) = &mut self.published {
            published.observe(&self.cell.load());
        }
    }

    /// After a panic the state is gone: keep the last safe snapshot, mark health
    /// failed and require a restart. Nothing is forwarded to the published
    /// state: its last value stands until the registry ends the generation.
    fn fail_panicked(&mut self) {
        let mut snapshot = (*self.cell.load()).clone();
        snapshot.health = Health::Failed(HealthFault::Panicked);
        snapshot.phase = Phase::Incomplete;
        snapshot.actions_allowed = false;
        self.cell.publish(snapshot);
        self.halted = true;
        self.ingress.close();
    }
}

/// What an input says about an application's visibility, if anything.
const fn observed_visibility(input: &Input) -> Option<(ApplicationId, Observation)> {
    match input {
        Input::Lifecycle { kind, info } => match kind {
            LifecycleKind::Hidden => Some((info.application, Observation::Hidden)),
            LifecycleKind::Unhidden => Some((info.application, Observation::Shown)),
            LifecycleKind::Terminated => Some((info.application, Observation::Gone)),
            LifecycleKind::Launched
            | LifecycleKind::TerminatedUnresolved
            | LifecycleKind::SpaceChanged => None,
        },
        Input::Window(event) => match &event.kind {
            WindowEventKind::Application { application, change } => match change {
                ApplicationChange::Hidden => Some((*application, Observation::Hidden)),
                ApplicationChange::Shown => Some((*application, Observation::Shown)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// Starts the actor thread. It exits on cancellation, when the engine halts, or
/// when the mailbox closes.
///
/// # Errors
///
/// The thread could not be spawned.
pub fn spawn_actor(mut engine: Engine, cancel: &CancellationToken) -> io::Result<JoinHandle<()>> {
    let ingress = Arc::clone(&engine.ingress);
    let guard_ingress = Arc::clone(&ingress);
    let cancel = cancel.clone();
    std::thread::Builder::new().name(ACTOR_THREAD_NAME.to_owned()).spawn(move || {
        // Cancellation sets the flag under the mailbox lock the waiter checks
        // before sleeping, so a cancel between check and sleep is not lost.
        let _listener = cancel.on_cancel(Arc::new(move || guard_ingress.shutdown()));
        loop {
            let turn = engine.turn();
            if turn.halted {
                break;
            }
            if ingress.wait(turn.next_deadline) == Wake::Shutdown {
                break;
            }
        }
        ingress.close();
    })
}
