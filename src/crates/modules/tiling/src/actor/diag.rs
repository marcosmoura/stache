//! Concise structured logging for the actor, through the host logger the module
//! was given.
//!
//! Everything here is bounded: phase, fault, failed-application, no-frame and
//! intent lines are written once per change, never per event; high-frequency
//! detail (frame outcomes, lifecycle) stays at debug. The actor is the only
//! caller, so no locking is needed.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use stache_macos::applications::LifecycleKind;
use stache_macos::windows::{FocusOutcome, IssuedKind, WindowActionOutcome, WindowInstance};
use stache_macos::{ApplicationId, DisplayId};
use stache_sdk::ScopedLogger;

use crate::logclock::LogOrigin;
use crate::state::{CompletionResult, FocusNotice, Input, NoFrameReason, Phase, TilingState};
use crate::visibility::Planned;

/// What the actor last reported, so only changes are logged.
#[derive(Default)]
pub struct Diag {
    logger: Option<ScopedLogger>,
    origin: LogOrigin,
    phase: Option<Phase>,
    faults: Vec<String>,
    /// Failed applications: the reason and the label, kept so an application
    /// that terminates while failed is still named.
    failed: BTreeMap<ApplicationId, Failed>,
    truncated: BTreeSet<ApplicationId>,
    no_frame: BTreeMap<DisplayId, NoFrameReason>,
    intent_sequence: u64,
    /// The application last reported kept on screen.
    kept_last: std::cell::Cell<Option<ApplicationId>>,
    /// When each application's focus read was last queued, so its answer
    /// names how long it took. One entry per application.
    focus_sent: std::cell::RefCell<BTreeMap<ApplicationId, Instant>>,
}

/// A failed application as last reported.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Failed {
    reason: String,
    /// Kept so an application that terminates while failed is still named.
    name: String,
    /// The failure was logged as a warning (not a transient one the timed
    /// retries were still handling), so its recovery is worth an info line.
    warned: bool,
}

/// A display held back only until the host's topology catches up.
const fn waits_for_host(reason: NoFrameReason) -> bool {
    matches!(
        reason,
        NoFrameReason::HostTopologyAbsent | NoFrameReason::StaleHostPresence
    )
}

/// `Name (bundle.id)` of a known application.
pub fn label(state: &TilingState, application: ApplicationId) -> String {
    state.apps.get(&application).map_or_else(
        || format!("{application:?}"),
        |record| format!("{} ({})", record.info.name, record.info.bundle_id),
    )
}

impl Diag {
    /// A reporter writing through `logger` (silent without one).
    #[must_use]
    pub fn new(logger: Option<ScopedLogger>, origin: LogOrigin) -> Self {
        Self {
            logger,
            origin,
            ..Self::default()
        }
    }

    /// Logs the inputs worth a line before the transition consumes them.
    pub fn input(&self, state: &TilingState, input: &Input) {
        let Some(logger) = &self.logger else { return };
        match input {
            Input::Completion {
                result: CompletionResult::Frame { window, outcome, .. },
                ..
            } => {
                let applied = matches!(outcome, WindowActionOutcome::Issued {
                    kind: IssuedKind::Applied,
                    ..
                });
                if !applied {
                    logger.debug(format!(
                        "{} tiling: frame write for {} not applied: {outcome:?}",
                        self.origin.stamp(),
                        label(state, window.application())
                    ));
                }
            }
            Input::Lifecycle {
                kind: LifecycleKind::SpaceChanged,
                ..
            } => {
                logger.debug(format!("{} tiling: active Space changed", self.origin.stamp()));
            }
            Input::Lifecycle { kind, info } => {
                // Only a launch carries a description; the other events name the
                // application the registry already knows.
                let who = if info.name.is_empty() && info.bundle_id.is_empty() {
                    label(state, info.application)
                } else {
                    format!("{} ({})", info.name, info.bundle_id)
                };
                logger.debug(format!(
                    "{} tiling: application {kind:?}: {who}",
                    self.origin.stamp()
                ));
            }
            Input::Window(event) => match &event.kind {
                stache_macos::windows::WindowEventKind::EnhancedUi { application, note } => {
                    self.enhanced_ui(state, *application, *note);
                }
                stache_macos::windows::WindowEventKind::EnumerationReport {
                    application,
                    report,
                } => Self::listing_report(state, logger, *application, report),
                stache_macos::windows::WindowEventKind::Window {
                    window,
                    change: stache_macos::windows::WindowChange::Focused,
                } => self.focus_notice(state, logger, *window),
                _ => {}
            },
            Input::Activated(application) => {
                logger.debug(format!(
                    "{} tiling: activated {}",
                    self.origin.stamp(),
                    label(state, *application)
                ));
            }
            Input::Displays(layout) => {
                logger.debug(format!("tiling: display layout {layout:?}"));
            }
            _ => {}
        }
    }

    /// Notes that a focus read of `application` was queued at `at`.
    pub fn focus_read_sent(&self, application: ApplicationId, at: Instant) {
        if self.logger.is_some() {
            self.focus_sent.borrow_mut().insert(application, at);
        }
    }

    /// Logs one focus read answer (debug): the application, the outcome and
    /// how long the read took since it was queued.
    pub fn focus_answer(
        &self,
        state: &TilingState,
        application: ApplicationId,
        outcome: FocusOutcome,
        now: Instant,
    ) {
        let Some(logger) = &self.logger else { return };
        let what = match outcome {
            FocusOutcome::Resolved(window) if state.windows.contains_key(&window) => {
                format!("resolved window {window:?}")
            }
            FocusOutcome::Resolved(window) => format!("resolved untracked window {window:?}"),
            FocusOutcome::Unmanaged => "unmanaged".to_owned(),
            FocusOutcome::Unresolved => "unresolved".to_owned(),
            FocusOutcome::Failed(error) => format!("failed: {error:?}"),
            other => format!("failed: {other:?}"),
        };
        let took = self.focus_sent.borrow_mut().remove(&application).map_or_else(
            || "unknown time".to_owned(),
            |sent| {
                format!(
                    "{:.1} ms",
                    now.saturating_duration_since(sent).as_secs_f64() * 1000.0
                )
            },
        );
        logger.debug(format!(
            "{} tiling: focus read {}: {what} in {took}",
            self.origin.stamp(),
            label(state, application)
        ));
    }

    /// Logs a window focus notice (debug) and what it does: followed, not
    /// followed (an application in the background), read for adoption, or
    /// ignored.
    fn focus_notice(
        &self,
        state: &TilingState,
        logger: &ScopedLogger,
        window: stache_macos::windows::WindowInstance,
    ) {
        let what = match state.focus_notice(window) {
            FocusNotice::Followed => "followed",
            FocusNotice::Background => "background, not followed",
            FocusNotice::Adopting if state.follows_focus_of(window.application()) => {
                "unknown window, read to adopt"
            }
            FocusNotice::Adopting => "unknown window, read to adopt (background)",
            FocusNotice::Ignored => "ignored",
        };
        logger.debug(format!(
            "{} tiling: focus notice {} {window:?}: {what}",
            self.origin.stamp(),
            label(state, window.application())
        ));
    }

    /// Logs displays that stopped or resumed producing frames.
    fn no_frame_changes(&mut self, state: &TilingState, logger: &ScopedLogger) {
        if self.no_frame != state.frames.no_frame {
            let name = |display: DisplayId| {
                state
                    .screens
                    .iter()
                    .find(|screen| screen.id == display)
                    .and_then(|screen| screen.name.clone())
                    .unwrap_or_else(|| format!("screen-{}", display.raw()))
            };
            for (display, reason) in &state.frames.no_frame {
                if self.no_frame.get(display) != Some(reason) {
                    let line = format!("tiling: no frames on {}: {reason:?}", name(*display));
                    // Waiting for the host's topology after a display change
                    // is routine and usually lasts a moment.
                    if waits_for_host(*reason) {
                        logger.debug(line);
                    } else {
                        logger.warn(line);
                    }
                }
            }
            for (display, reason) in &self.no_frame {
                if !state.frames.no_frame.contains_key(display)
                    && state.screens.iter().any(|screen| screen.id == *display)
                {
                    let line = format!("tiling: frames on {} resumed", name(*display));
                    if waits_for_host(*reason) {
                        logger.debug(line);
                    } else {
                        logger.info(line);
                    }
                }
            }
            self.no_frame.clone_from(&state.frames.no_frame);
        }
    }

    /// Logs one lease transition. Failures, re-enables and `VoiceOver` skips are
    /// warnings; plain leases and restores are debug. The shard emits these
    /// only on a transition, never per frame.
    fn enhanced_ui(
        &self,
        state: &TilingState,
        application: ApplicationId,
        note: stache_macos::windows::EnhancedUiNote,
    ) {
        use stache_macos::windows::EnhancedUiNote;
        let Some(logger) = &self.logger else { return };
        let line = format!(
            "{} tiling: enhanced ui of {}: {note:?}",
            self.origin.stamp(),
            label(state, application)
        );
        if matches!(note, EnhancedUiNote::Leased | EnhancedUiNote::Restored) {
            logger.debug(line);
        } else {
            logger.warn(line);
        }
    }

    /// Logs every frame write a transition planned (debug): which window, from
    /// which observed frame to which target, so a needless rewrite is visible.
    pub fn effects(&self, state: &TilingState, effects: &[crate::state::Effect]) {
        let Some(logger) = &self.logger else { return };
        for effect in effects {
            if let crate::state::Effect::WriteFrame {
                window,
                from,
                target,
                components,
                animate,
                plan_sequence,
                ..
            } = effect
            {
                logger.debug(format!(
                    "{} tiling: write {} from {from:?} to {target:?} ({components:?}, \
                     animate {animate}, plan {plan_sequence})",
                    self.origin.stamp(),
                    label(state, window.application())
                ));
            }
        }
    }

    /// Logs (info) each application that entered or left the animation instant
    /// fallback: name, bundle id, kind and reason.
    pub fn animation_fallback(
        &self,
        state: &TilingState,
        events: &[crate::animation::FallbackEvent],
    ) {
        use crate::animation::FallbackEvent;
        let Some(logger) = &self.logger else { return };
        for event in events {
            let line = match event {
                FallbackEvent::Entered(entry) => format!(
                    "animation: {} moves without animation for {}s ({}): {}",
                    label(state, entry.application),
                    entry.kind.as_str(),
                    if entry.until.is_some() {
                        "until a cool-down passes"
                    } else {
                        "for this run"
                    },
                    entry.reason,
                ),
                FallbackEvent::Left(entry) => format!(
                    "animation: {} animates {}s again (its cool-down passed): {}",
                    label(state, entry.application),
                    entry.kind.as_str(),
                    entry.reason,
                ),
            };
            logger.info(format!("{} tiling: {line}", self.origin.stamp()));
        }
    }

    /// Logs a tab group handover (debug): the window that now represents the
    /// group took the slot of the one it replaced.
    pub fn handover(
        &self,
        state: &TilingState,
        old: stache_macos::windows::WindowInstance,
        new: stache_macos::windows::WindowInstance,
    ) {
        let Some(logger) = &self.logger else { return };
        logger.debug(format!(
            "tiling: tab group of {} handed over {old:?} -> {new:?}",
            label(state, new.application())
        ));
    }

    /// Logs a slot event (debug): a suspension, a return or the release of the
    /// tile of a suspended window.
    pub fn slot_note(&self, state: &TilingState, note: crate::state::TabNote) {
        use crate::state::TabNote;
        let Some(logger) = &self.logger else { return };
        let (what, window) = match note {
            TabNote::Suspended(window) => ("window suspended (alive, unlisted)".to_owned(), window),
            TabNote::Returned(window, held) => (
                format!("suspended window listed again, took the slot of {held:?}"),
                window,
            ),
            TabNote::Resumed(window) => ("suspended window listed again".to_owned(), window),
            TabNote::SingleHandover(suspended, new) => (
                format!("new tabbed window took the slot of suspended {suspended:?}"),
                new,
            ),
            TabNote::Released(window) => (
                "slot released: no window took the suspended one's place".to_owned(),
                window,
            ),
        };
        // The fullscreen flag the return read: a native fullscreen exit lists
        // the window again before macOS clears it.
        // The frame it reads and its planned tile tell whether a missing write
        // was skipped because it already sits on its tile.
        let fullscreen = state.windows.get(&window).map_or_else(String::new, |held| {
            format!(
                " (reads fullscreen={}, frame={:?}, tile={:?}, focused={})",
                held.observed.fullscreen,
                held.observed.frame,
                state.frames.desired.get(&window),
                state.focus.window == Some(window),
            )
        });
        logger.debug(format!(
            "tiling: {} {what}{fullscreen}: {window:?}",
            label(state, window.application())
        ));
    }

    /// Logs the report of a listing that was not clean (debug): per listed
    /// element its id, outcome, match by id and registration error, then the
    /// tracked and suspended windows as `serial#id`.
    fn listing_report(
        state: &TilingState,
        logger: &ScopedLogger,
        application: ApplicationId,
        report: &stache_macos::windows::ListingReport,
    ) {
        let id = |cg: Option<u32>| cg.map_or_else(|| "?".to_owned(), |cg| cg.to_string());
        let listed: Vec<String> = report
            .listed
            .iter()
            .map(|element| {
                let claim =
                    element.claim.map_or_else(String::new, |claim| format!(" claim={claim:?}"));
                let error = element
                    .register_error
                    .map_or_else(String::new, |error| format!(" register={error:?}"));
                format!(
                    "#{} {:?}{claim}{error}",
                    id(element.cg_window_id),
                    element.outcome
                )
            })
            .collect();
        let windows = |held: &[(u64, Option<u32>)]| {
            held.iter()
                .map(|(serial, cg)| format!("{serial}#{}", id(*cg)))
                .collect::<Vec<_>>()
        };
        logger.debug(format!(
            "tiling: listing {}: listed [{}]; tracked [{}]; suspended [{}]",
            label(state, application),
            listed.join(", "),
            windows(&report.tracked).join(", "),
            windows(&report.suspended).join(", "),
        ));
    }

    /// Logs a settle listing that has to be repeated (debug): a window of the
    /// application was still in transition, or the retries ran out.
    pub fn settle_retry(
        &self,
        state: &TilingState,
        application: ApplicationId,
        attempt: u8,
        expired: bool,
    ) {
        let Some(logger) = &self.logger else { return };
        let what = if expired { "gave up" } else { "retry" };
        logger.debug(format!(
            "tiling: tab settle {what} for {} (attempt {attempt})",
            label(state, application)
        ));
    }

    /// Logs what changed after a transition: phase, global faults, failed or
    /// truncated applications, displays without frames and the latest intent.
    pub fn observe(&mut self, state: &TilingState) {
        let Some(logger) = self.logger.clone() else { return };
        let phase = state.phase();
        if self.phase != Some(phase) {
            let line = format!(
                "tiling: phase {} ({} apps, {} windows)",
                phase.as_str(),
                state.apps.len(),
                state.windows.len()
            );
            // Reconciling and Complete alternate with every routine refresh;
            // only the first completion and the real trouble are worth `info`.
            let routine = matches!(
                (self.phase, phase),
                (Some(Phase::Reconciling), Phase::Complete)
                    | (Some(Phase::Complete), Phase::Reconciling)
            );
            if routine {
                logger.debug(line);
            } else {
                logger.info(line);
            }
            self.phase = Some(phase);
        }
        let faults = state.fault_reasons();
        if faults != self.faults {
            if faults.is_empty() {
                logger.info("tiling: global faults cleared");
            } else {
                logger.warn(format!("tiling: frame writes held back: {}", faults.join("; ")));
            }
            self.faults = faults;
        }
        let mut failed: BTreeMap<ApplicationId, Failed> = BTreeMap::new();
        for application in &state.startup.failed {
            let reason = state
                .startup
                .failure_reasons
                .get(application)
                .cloned()
                .unwrap_or_else(|| "tracking failed".to_owned());
            let name = label(state, *application);
            let warned = match self.failed.get(application) {
                Some(kept) if kept.reason == reason => kept.warned,
                _ => {
                    let retries = state.startup.retries.get(application).copied().unwrap_or(0);
                    let line = format!(
                        "tiling: {name} excluded, only its own windows wait: {reason} (retries \
                         {retries})"
                    );
                    // A transient failure is retried on a timer (a launching
                    // application usually answers within a moment); running
                    // out of those retries is its own warning.
                    if state.startup.transient.contains(application) {
                        logger.debug(format!("{line}; retrying"));
                        false
                    } else {
                        logger.warn(line);
                        true
                    }
                }
            };
            failed.insert(*application, Failed { reason, name, warned });
        }
        for (application, kept) in &self.failed {
            if failed.contains_key(application) {
                continue;
            }
            let line = if state.apps.contains_key(application) {
                format!("tiling: {} recovered", kept.name)
            } else {
                format!("tiling: {} terminated while excluded", kept.name)
            };
            if kept.warned {
                logger.info(line);
            } else {
                logger.debug(line);
            }
        }
        self.failed = failed;
        for application in state.startup.truncated.difference(&self.truncated) {
            logger.warn(format!(
                "tiling: {} enumeration truncated, only its own windows wait",
                label(state, *application)
            ));
        }
        self.truncated.clone_from(&state.startup.truncated);
        self.no_frame_changes(state, &logger);
        if let Some(record) = state.last_intent()
            && record.sequence != self.intent_sequence
        {
            self.intent_sequence = record.sequence;
            logger.info(format!(
                "tiling: intent {:?} -> {:?}",
                record.intent, record.outcome
            ));
        }
    }

    /// Logs a transient track failure whose retry is scheduled (debug).
    pub fn track_retry_armed(
        &self,
        state: &TilingState,
        application: ApplicationId,
        attempt: u8,
        delay: std::time::Duration,
    ) {
        let Some(logger) = &self.logger else { return };
        logger.debug(format!(
            "{} tiling: track of {} failed, retry {attempt} in {delay:?}",
            self.origin.stamp(),
            label(state, application)
        ));
    }

    /// Logs that the time-based track retries ran out (warn): the application
    /// is left to the activation, relaunch and sign-of-life retries.
    pub fn track_gave_up(&self, state: &TilingState, application: ApplicationId, retries: u8) {
        let Some(logger) = &self.logger else { return };
        logger.warn(format!(
            "tiling: {} still not trackable after {retries} timed retries; waiting for a sign of \
             life (activation, launch, hide or unhide, an accessibility notification or a display \
             change)",
            label(state, application)
        ));
    }

    /// Logs a failed application retried because it showed a sign of life
    /// (debug).
    pub fn revived(
        &self,
        state: &TilingState,
        application: ApplicationId,
        sign: crate::state::LifeSign,
    ) {
        let Some(logger) = &self.logger else { return };
        logger.debug(format!(
            "{} tiling: {} showed a sign of life ({sign}); retrying its track",
            self.origin.stamp(),
            label(state, application)
        ));
    }

    /// Logs once when an empty desktop cannot be shown (see
    /// `VisibilityRequirement::kept_last`).
    pub fn kept_last(&self, state: &TilingState, kept: Option<ApplicationId>) {
        if self.kept_last.replace(kept) == kept {
            return;
        }
        let (Some(logger), Some(application)) = (&self.logger, kept) else {
            return;
        };
        logger.info(format!(
            "{} tiling: cannot show an empty desktop: {} is the last visible application \
             (Finder is hidden because it has windows on a hidden workspace and no running \
             application without windows can host); it stays, retried at the next switch",
            self.origin.stamp(),
            label(state, application)
        ));
    }

    /// Logs one parking step (debug): `park <app>: <n> windows (<trigger>)`
    /// and `restore <app>: <n> windows (<cause>)`, one line per application.
    pub fn parking(&self, state: &TilingState, changes: &crate::parking::ParkChanges) {
        let Some(logger) = &self.logger else { return };
        let mut parks: BTreeMap<ApplicationId, usize> = BTreeMap::new();
        for token in &changes.parked {
            *parks.entry(token.application()).or_default() += 1;
        }
        for (application, count) in parks {
            let trigger = state
                .parking()
                .triggers
                .get(&application)
                .map_or("forced", |trigger| trigger.as_str());
            logger.debug(format!(
                "{} tiling: park {}: {count} windows ({trigger})",
                self.origin.stamp(),
                label(state, application)
            ));
        }
        let mut restores: BTreeMap<(ApplicationId, &'static str), usize> = BTreeMap::new();
        for (token, cause) in &changes.released {
            let cause = match cause {
                crate::state::ReleaseCause::Hidden => "hidden again",
                crate::state::ReleaseCause::Revealed => "workspace revealed",
                crate::state::ReleaseCause::Ineligible => "window ineligible",
                crate::state::ReleaseCause::Stopped => "tiling stops",
            };
            *restores.entry((token.application(), cause)).or_default() += 1;
        }
        for ((application, cause), count) in restores {
            logger.debug(format!(
                "{} tiling: restore {}: {count} windows ({cause})",
                self.origin.stamp(),
                label(state, application)
            ));
        }
    }

    /// Logs a park or restore write that failed after its retry (debug).
    pub fn park_failed(&self, state: &TilingState, window: WindowInstance, reason: &str) {
        let Some(logger) = &self.logger else { return };
        logger.debug(format!(
            "{} tiling: park failed {}: {window:?} ({reason})",
            self.origin.stamp(),
            label(state, window.application())
        ));
    }

    /// Logs the visibility requests just planned, with why.
    pub fn planned(&self, state: &TilingState, planned: &[Planned]) {
        let Some(logger) = &self.logger else { return };
        for request in planned {
            let (verb, application) = match request {
                Planned::Hide(application) => ("hide", *application),
                Planned::Unhide(application) => ("unhide", *application),
                Planned::Activate(application) => ("desktop host", *application),
            };
            logger.info(format!(
                "{} tiling: {verb} {}",
                self.origin.stamp(),
                label(state, application)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use stache_macos::windows::{EnumerationAbort, WindowEventKind};
    use stache_sdk::{LogRecord, Logger, ModuleId, Operation};

    use super::*;
    use crate::test_support::{Feed, app, info, ready, step};

    #[derive(Default)]
    struct Lines(Mutex<Vec<String>>);

    impl Logger for Lines {
        fn log(&self, record: LogRecord) {
            self.0
                .lock()
                .expect("lines")
                .push(format!("{} {}", record.level, record.message));
        }
    }

    fn diag() -> (Diag, Arc<Lines>) {
        let lines = Arc::new(Lines::default());
        let logger = ScopedLogger::new(
            Arc::clone(&lines) as Arc<dyn Logger>,
            ModuleId::new("tiling"),
            Operation::Start,
        );
        (Diag::new(Some(logger), LogOrigin::default()), lines)
    }

    fn excluded(feed: &mut Feed, state: TilingState) -> TilingState {
        step(
            state,
            feed.input(WindowEventKind::EnumerationAborted {
                application: app(1),
                reason: EnumerationAbort::Cancelled,
            }),
        )
        .0
    }

    #[test]
    fn a_failed_application_that_terminates_is_named_and_not_called_recovered() {
        let mut feed = Feed::new(1);
        let a = info(1, "com.a", "A");
        let state = ready("", std::slice::from_ref(&a), &mut feed);
        let state = excluded(&mut feed, state);
        let (mut diag, lines) = diag();
        diag.observe(&state);
        let (state, _) = step(state, Input::Lifecycle {
            kind: LifecycleKind::Terminated,
            info: a,
        });
        diag.observe(&state);
        let lines = lines.0.lock().expect("lines").clone();
        assert!(
            lines
                .iter()
                .any(|line| line == "info tiling: A (com.a) terminated while excluded")
        );
        assert!(!lines.iter().any(|line| line.contains("recovered")), "{lines:?}");
    }

    #[test]
    fn a_focus_notice_names_whether_it_was_followed_or_background() {
        use stache_macos::windows::WindowChange;
        let mut feed = Feed::new(1);
        let apps = [info(1, "com.a", "A"), info(2, "com.b", "B")];
        let mut state = ready("", &apps, &mut feed);
        let a = feed.token(1, 1);
        let b = feed.token(2, 1);
        for (token, title, cg) in [(a, "a", 1), (b, "b", 2)] {
            state = step(state, feed.created(token, title, cg)).0;
        }
        state = step(state, Input::Activated(app(1))).0;
        let (diag, lines) = diag();
        let fresh = feed.token(2, 2);
        for token in [a, b, fresh] {
            let input = feed.change(token, WindowChange::Focused);
            diag.input(&state, &input);
            state = step(state, input).0;
        }
        let lines = lines.0.lock().expect("lines").clone();
        let expected = [
            format!("tiling: focus notice A (com.a) {a:?}: followed"),
            format!("tiling: focus notice B (com.b) {b:?}: background, not followed"),
            format!(
                "tiling: focus notice B (com.b) {fresh:?}: unknown window, read to adopt \
                 (background)"
            ),
        ];
        for line in expected {
            let found =
                lines.iter().any(|held| held.starts_with("debug ") && held.ends_with(&line));
            assert!(found, "{line} in {lines:?}");
        }
    }

    #[test]
    fn each_focus_read_answer_names_the_application_the_outcome_and_the_time() {
        use std::time::Duration;
        let mut feed = Feed::new(1);
        let state = ready("", &[info(1, "com.a", "A")], &mut feed);
        let (diag, lines) = diag();
        let sent = Instant::now();
        diag.focus_read_sent(app(1), sent);
        diag.focus_answer(
            &state,
            app(1),
            FocusOutcome::Unresolved,
            sent + Duration::from_millis(512),
        );
        diag.focus_answer(
            &state,
            app(1),
            FocusOutcome::Failed(stache_macos::ax::AxError::ApiDisabled),
            sent,
        );
        let lines = lines.0.lock().expect("lines").clone();
        let expected = [
            "tiling: focus read A (com.a): unresolved in 512.0 ms",
            "tiling: focus read A (com.a): failed: ApiDisabled in unknown time",
        ];
        for line in expected {
            let found = lines.iter().any(|held| held.starts_with("debug ") && held.ends_with(line));
            assert!(found, "{line} in {lines:?}");
        }
    }

    #[test]
    fn a_failed_application_listed_again_is_recovered() {
        let mut feed = Feed::new(1);
        let state = ready("", &[info(1, "com.a", "A")], &mut feed);
        let state = excluded(&mut feed, state);
        let (mut diag, lines) = diag();
        diag.observe(&state);
        let (state, _) = step(state, feed.complete(app(1)));
        diag.observe(&state);
        let lines = lines.0.lock().expect("lines").clone();
        assert!(
            lines.iter().any(|line| line == "info tiling: A (com.a) recovered"),
            "{lines:?}"
        );
    }

    #[test]
    fn a_display_waiting_for_the_host_is_debug_and_its_resume_is_logged() {
        use crate::geometry::GeometryError;
        let mut feed = Feed::new(1);
        let mut state = ready("", &[info(1, "com.a", "A")], &mut feed);
        let display = state.screens[0].id;
        let (mut diag, lines) = diag();
        diag.observe(&state);
        state.frames.no_frame.insert(display, NoFrameReason::HostTopologyAbsent);
        diag.observe(&state);
        state.frames.no_frame.clear();
        diag.observe(&state);
        state
            .frames
            .no_frame
            .insert(display, NoFrameReason::Geometry(GeometryError::NoUsableArea));
        diag.observe(&state);
        state.frames.no_frame.clear();
        diag.observe(&state);
        let lines = lines.0.lock().expect("lines").clone();
        let name = state.screens[0]
            .name
            .clone()
            .unwrap_or_else(|| format!("screen-{}", display.raw()));
        let expected = [
            format!("debug tiling: no frames on {name}: HostTopologyAbsent"),
            format!("debug tiling: frames on {name} resumed"),
            format!("warn tiling: no frames on {name}: Geometry(NoUsableArea)"),
            format!("info tiling: frames on {name} resumed"),
        ];
        let frames: Vec<&String> = lines.iter().filter(|line| line.contains("frames on")).collect();
        assert_eq!(frames, expected.iter().collect::<Vec<_>>(), "{lines:?}");
    }

    #[test]
    fn a_transient_failure_retried_on_the_timer_is_debug_until_the_retries_run_out() {
        let mut feed = Feed::new(1);
        let state = ready("", &[info(1, "com.a", "A")], &mut feed);
        let (state, _) = step(
            state,
            feed.input(WindowEventKind::EnumerationAborted {
                application: app(1),
                reason: EnumerationAbort::DeadlineExceeded,
            }),
        );
        let (mut diag, lines) = diag();
        diag.observe(&state);
        let (state, _) = step(state, feed.complete(app(1)));
        diag.observe(&state);
        let lines = lines.0.lock().expect("lines").clone();
        assert!(
            lines.iter().any(|line| line.starts_with("debug tiling: A (com.a) excluded")
                && line.ends_with("; retrying")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line == "debug tiling: A (com.a) recovered"),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|line| line.starts_with("warn")), "{lines:?}");
    }
}
