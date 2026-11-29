//! Runtime-owned application visibility: the ledger, the hide/unhide/focus
//! executors and the restore at stop.
//!
//! This is Tiling's own bookkeeping, distinct from the macOS adapter in
//! `stache_macos::applications::visibility` that sends the native hide.
//!
//! # What is owned
//!
//! The [`Ledger`] records only **runtime-caused visible-to-hidden transitions of
//! one exact application instance** (an [`ApplicationId`]). An application that
//! was already hidden, or that someone else hides, never becomes owned. A
//! shown application is never re-hidden against the user's wish: an external
//! show relinquishes ownership and suppresses a new hide until the application
//! is needed again.
//!
//! # States
//!
//! ```text
//! (none) --plan hide--> PendingIssued --report Sent------+--hidden seen--> Confirmed
//!                          |   |        report Possible-> PendingPossible --hidden seen--> Confirmed
//!                          |   +--report Confirmed (AXHidden readback)-----> Confirmed
//!                          +--report NotSent--> (none)         (never owned)
//! Pending*  --shown seen while a hide may have landed--> Ambiguous (kept, never unhidden)
//! Confirmed --external show / our unhide observed------> (none)    (released)
//! any       --terminal gone / replaced instance---------> (none)    (cleared)
//! ```
//!
//! `PendingIssued` is a hide whose native request was sent and not yet seen;
//! `PendingPossible` is a hide whose result was lost, so it may have hidden the
//! application. A hide that proved it sent nothing is never recorded as owned.
//! `Ambiguous` means a show was observed while a hide of ours may have landed:
//! the ledger cannot tell our hide from an external one, so it keeps the record
//! and a diagnostic and never unhides it on its own (explicit recovery needs
//! approval).
//!
//! # Writers
//!
//! The actor is the only caller of [`VisibilityControl::plan`] and
//! [`VisibilityControl::observe`]. The effect worker reports an outcome into an
//! inbox ([`VisibilityControl`] folds it in order before the actor next reads
//! the ledger) and wakes the actor with a completion; no report is applied under
//! a registry or module lock. After the seal and the drain, the module's stop
//! path is the only other writer ([`VisibilityControl::restore`]).
//!
//! # Seal
//!
//! [`VisibilityControl::seal`] marks the control sealed and cancels every armed
//! one-shot authorization (public hide or unhide, the `AXHidden` fallback and
//! activation). Cancelling is the atomic check at the native send: a request
//! that has not committed its send can never issue afterwards, and one that did
//! is accounted as possibly applied. Restoration uses its own authorizations,
//! created after the drain, so a late old hide cannot race it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use stache_macos::applications::{ActivationAuthorization, ActivationOutcome};
use stache_macos::windows::{
    ApplicationIssuance, HiddenOperation, HiddenOutcome, HiddenRequest, NotIssuedReason,
    RuntimeEpoch, WindowActionOutcome, WindowInstance,
};
use stache_macos::{
    ApplicationControl, ApplicationId, ApplicationObservation, VisibilityAuthorization,
    VisibilityOutcome,
};
use stache_sdk::CancellationToken;

use crate::actor::{AppDirectory, DRAIN_QUANTUM, DrainOutcome, FRAME_PLAN_DEADLINE, FrameControl};
use crate::backend::WindowBackend;
use crate::state::AppInfo;
use crate::workspaces::VisibilityRequirement;

/// How long after arming a request the native side may still send it.
pub const VISIBILITY_DEADLINE: Duration = Duration::from_secs(2);
/// Failed normal unhides after which the actor stops retrying one application.
/// Restoration at stop still tries.
pub const MAX_UNHIDE_FAILURES: u8 = 3;
/// How long an entry may disagree with the observed visibility (or wait for
/// the confirmation of its own unhide) before the ledger acts on the observed
/// state instead of waiting for a notification that may never come. Measured on
/// the actor clock, so it passes on an idle desktop too: the actor wakes for it
/// (see [`Ledger::next_deadline`]).
pub const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(1);
/// Hides re-sent for an application observed visible although the ledger holds
/// it hidden. Reset when a hidden observation arrives or the app is needed.
pub const MAX_HIDE_ATTEMPTS: u8 = 3;

/// The reason an abandoned hide keeps (see `Ledger::abandon`).
pub const ABANDONED_REASON: &str = "hide abandoned: still visible after every retry";
/// Diagnostics and focus reports kept.
pub const LOG_CAPACITY: usize = 32;

/// How long a restore keeps re-reading `AXHidden` after an accepted
/// `AXHidden(false)` write whose immediate readback did not confirm. The
/// target application applies the write asynchronously, so the first read can
/// still say `true`. One shared deadline for every pending application.
pub const RESTORE_SETTLE: Duration = Duration::from_millis(250);

/// Pause between two settle polls.
pub const RESTORE_SETTLE_POLL: Duration = Duration::from_millis(25);

// ---------------------------------------------------------------------------
// Native application actions
// ---------------------------------------------------------------------------

/// The exact-instance application actions Tiling uses: hide, unhide and
/// activation. It wraps one [`ApplicationObservation`]; there is no second
/// activation path.
pub struct ApplicationActions {
    observation: ApplicationObservation,
}

impl ApplicationActions {
    /// Wraps an installed observation.
    #[must_use]
    pub const fn new(observation: ApplicationObservation) -> Self { Self { observation } }

    /// An armed one-shot hide/unhide authorization for `application`.
    #[must_use]
    pub fn visibility_authorization(
        &self,
        application: ApplicationId,
        deadline: Instant,
    ) -> VisibilityAuthorization {
        VisibilityAuthorization::with_deadline(application, self.observation.accepted(), deadline)
    }

    /// An armed one-shot activation authorization for `application`.
    #[must_use]
    pub fn activation_authorization(
        &self,
        application: ApplicationId,
        deadline: Instant,
    ) -> ActivationAuthorization {
        ActivationAuthorization::with_deadline(application, self.observation.accepted(), deadline)
    }

    /// Hides exactly the instance `authorization` names.
    #[must_use]
    pub fn hide(&self, authorization: &VisibilityAuthorization) -> VisibilityOutcome {
        self.observation.hide_exact(
            authorization.accepted(),
            authorization.application(),
            authorization,
        )
    }

    /// Unhides exactly the instance `authorization` names.
    #[must_use]
    pub fn unhide(&self, authorization: &VisibilityAuthorization) -> VisibilityOutcome {
        self.observation.unhide_exact(
            authorization.accepted(),
            authorization.application(),
            authorization,
        )
    }

    /// Activates exactly the instance `authorization` names. The only
    /// activation path.
    #[must_use]
    pub fn activate(&self, authorization: &ActivationAuthorization) -> ActivationOutcome {
        self.observation.activate_exact(
            authorization.accepted(),
            authorization.application(),
            authorization,
        )
    }
}

impl ApplicationActions {
    /// Installs the lifecycle observers (launch, terminate, hide, unhide) of
    /// this run's observation.
    ///
    /// # Errors
    ///
    /// Why the native observers could not be installed.
    pub fn watch_lifecycle(
        &self,
        cancel: &CancellationToken,
        sink: impl Fn(stache_macos::LifecycleEvent) + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.observation
            .watch_lifecycle(cancel, sink)
            .map_err(|error| error.to_string())
    }

    /// Installs the workspace activation watch of this run's observation.
    ///
    /// # Errors
    ///
    /// Why the watch could not be installed.
    pub fn watch_frontmost(
        &self,
        cancel: &CancellationToken,
        listener: Arc<dyn stache_macos::FrontmostListener>,
    ) -> Result<stache_macos::FrontmostWatch, String> {
        self.observation
            .watch_frontmost_observed(cancel, listener)
            .map_err(|error| error.to_string())
    }

    /// Every live running application with metadata, as exact instances of the
    /// observation this run owns. Empty when the query fails.
    #[must_use]
    pub fn running_details(&self) -> Vec<stache_macos::FrontmostApplication> {
        self.observation.running_details().unwrap_or_default()
    }
}

/// The production [`AppDirectory`] over the run's own application observation.
///
/// Every [`ApplicationId`] it returns is an instance of the same generation the
/// hide, unhide and activation authorizations accept.
pub struct ActionsDirectory {
    actions: std::sync::Arc<ApplicationActions>,
}

impl ActionsDirectory {
    /// A directory over the run's actions.
    #[must_use]
    pub const fn new(actions: std::sync::Arc<ApplicationActions>) -> Self { Self { actions } }

    /// Only regular applications can own tiled windows (legacy
    /// `get_running_apps`); agents and background helpers are never tracked.
    fn info(application: stache_macos::FrontmostApplication) -> Option<AppInfo> {
        if !application.regular {
            return None;
        }
        Some(AppInfo {
            application: application.id,
            pid: application.pid?,
            bundle_id: application.bundle_identifier.unwrap_or_default(),
            name: application.name.unwrap_or_default(),
        })
    }
}

impl AppDirectory for ActionsDirectory {
    fn running(&self) -> Vec<AppInfo> {
        self.actions.running_details().into_iter().filter_map(Self::info).collect()
    }

    fn describe(&self, application: ApplicationId) -> Option<AppInfo> {
        self.actions
            .running_details()
            .into_iter()
            .find(|candidate| candidate.id == application)
            .and_then(Self::info)
    }
}

/// Installs one [`ApplicationActions`] per module run.
pub trait ApplicationActionsSource: Send + Sync {
    /// Installs an application observation for one run.
    ///
    /// # Errors
    ///
    /// Why the observation could not be installed.
    fn open(&self, cancel: &CancellationToken) -> Result<ApplicationActions, String>;
}

/// The production source: one [`ApplicationControl`] per host.
pub struct ControlActionsSource {
    control: ApplicationControl,
}

impl ControlActionsSource {
    /// Wraps the host's application control.
    #[must_use]
    pub const fn new(control: ApplicationControl) -> Self { Self { control } }
}

impl ApplicationActionsSource for ControlActionsSource {
    fn open(&self, cancel: &CancellationToken) -> Result<ApplicationActions, String> {
        self.control
            .install(cancel, |_| {})
            .map(ApplicationActions::new)
            .map_err(|error| error.to_string())
    }
}

// ---------------------------------------------------------------------------
// The pure ledger
// ---------------------------------------------------------------------------

/// How the runtime holds a hidden application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// A hide was issued; hidden is not yet observed.
    PendingIssued,
    /// A hide may have been issued but its result was lost.
    PendingPossible,
    /// Hidden was observed (or read back) after our issuance.
    Confirmed,
    /// A show was observed while a hide of ours may have landed.
    Ambiguous,
}

/// One owned or possibly owned application, as published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedApp {
    /// The exact application instance.
    pub application: ApplicationId,
    /// The ownership state.
    pub ownership: Ownership,
    /// Why it is uncertain or why its last unhide failed.
    pub reason: Option<String>,
    /// Failed unhide attempts.
    pub unhide_failures: u8,
}

#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent in-flight and observation marks, not a state machine"
)]
struct Entry {
    ownership: Ownership,
    hide_inflight: bool,
    unhide_inflight: bool,
    unhide_sent: bool,
    /// An unhide of ours was sent or may have been (uncertain) and may still
    /// land, also after its confirmation wait ran out: its late shown notice
    /// is ours, not an external show. Held until the first shown or hidden
    /// observation, or a newer request.
    unhide_possible: bool,
    hidden_seen: bool,
    shown_seen: bool,
    unhide_failures: u8,
    /// When the entry began waiting on an observation, on the actor clock.
    wait_since: Option<Instant>,
    /// Hides re-sent because the application stayed visible.
    hide_attempts: u8,
    /// An abandoned hide re-armed by a workspace switch: re-send it now.
    rearmed: bool,
    /// Every hide re-send was spent and the last wait ran out.
    abandoned: bool,
    /// An unhide of a windowless Finder whose hidden state is not known to be
    /// ours: the runner reads `AXHidden` first and sends nothing when visible.
    probe: bool,
    /// Our hide was read back hidden (`AXHidden`). The system sends no
    /// hidden notification when the application already was hidden, so a
    /// visible observation is stale until a shown one arrives.
    read_hidden: bool,
    reason: Option<String>,
}

impl Entry {
    const fn new() -> Self {
        Self {
            ownership: Ownership::PendingIssued,
            hide_inflight: true,
            unhide_inflight: false,
            unhide_sent: false,
            unhide_possible: false,
            hidden_seen: false,
            shown_seen: false,
            unhide_failures: 0,
            wait_since: None,
            hide_attempts: 0,
            rearmed: false,
            abandoned: false,
            probe: false,
            read_hidden: false,
            reason: None,
        }
    }

    const fn ours_unhiding(&self) -> bool {
        self.unhide_inflight || self.unhide_sent || self.unhide_possible
    }

    /// Our hide landed: an earlier attempt's uncertainty or abandon no longer
    /// describes the application.
    fn landed(&mut self) {
        self.reason = None;
        self.abandoned = false;
        self.hide_attempts = 0;
        self.wait_since = None;
    }
}

/// What a hide attempt proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HideEvidence {
    /// Provably nothing was hidden by us.
    NotSent(String),
    /// A read-back after our own write shows the application hidden.
    Confirmed,
    /// The request was sent; hidden is not yet observed.
    Sent,
    /// The request may have been sent and its result is unknown.
    Possible(String),
}

/// What an unhide attempt proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnhideEvidence {
    /// A read-back shows the application visible.
    Shown,
    /// The request was sent; shown is not yet observed.
    Sent,
    /// The exact instance is gone or was replaced.
    Gone,
    /// The request may have been sent and its result is unknown (an uncertain
    /// write without a readback that decides): it may still land.
    Possible(String),
    /// The request failed.
    Failed(String),
}

/// A worker result waiting to be folded into the ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// A hide finished.
    Hide(ApplicationId, HideEvidence),
    /// An unhide finished.
    Unhide(ApplicationId, UnhideEvidence),
    /// A desktop host activation finished: whether it was sent.
    Activate(ApplicationId, bool),
}

/// What the actor observed about an application's visibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    /// The application was hidden (by anyone).
    Hidden,
    /// The application was shown (by anyone).
    Shown,
    /// The exact instance terminated.
    Gone,
}

/// What the ledger knows about one application, read-only, for the
/// forced-visible trigger (`workspaces::forced_trigger`). Ledger logic stays
/// here; the requirement only reads these flags.
// Independent facts about one record, not a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LedgerFact {
    /// A "shown outside Stache" suppression is held.
    pub suppressed: bool,
    /// The record is `Ambiguous`.
    pub ambiguous: bool,
    /// A hide is in flight or `PendingIssued`/`PendingPossible` (not abandoned).
    pub hide_pending: bool,
    /// The record waits for an observation ([`CONFIRMATION_TIMEOUT`]).
    pub confirming: bool,
    /// This turn's plan hides the application.
    pub hide_planned: bool,
    /// It read shown less than the activation grace ago: an activation may
    /// still follow (Cmd-Tab can report the unhide first), so (b) and (c)
    /// wait for it (option A). Set by the actor, which owns the clock.
    pub fresh_show: bool,
}

impl LedgerFact {
    /// Whether the ledger holds any hide work for the application.
    #[must_use]
    pub const fn hide_work(&self) -> bool {
        self.hide_pending || self.confirming || self.hide_planned
    }
}

/// A request the actor decided to make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Planned {
    /// Hide this exact application.
    Hide(ApplicationId),
    /// Unhide this exact application.
    Unhide(ApplicationId),
    /// Activate this exact application: the desktop host (not Finder).
    Activate(ApplicationId),
}

impl Planned {
    /// The order requests of one turn are sent in.
    const fn rank(&self) -> u8 {
        match self {
            Self::Unhide(_) => 0,
            Self::Activate(_) => 1,
            Self::Hide(_) => 2,
        }
    }
}

/// The optional host logger of a ledger (no `Debug` of its own).
#[derive(Default)]
struct LedgerLog(Option<stache_sdk::ScopedLogger>, crate::logclock::LogOrigin);

impl std::fmt::Debug for LedgerLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "LedgerLog(on)"
        } else {
            "LedgerLog(off)"
        })
    }
}

/// The ledger: pure, lock-free state. [`VisibilityControl`] guards it.
#[derive(Debug, Default)]
pub struct Ledger {
    entries: BTreeMap<ApplicationId, Entry>,
    suppressed: BTreeSet<ApplicationId>,
    released: u64,
    log: VecDeque<String>,
    logger: LedgerLog,
    /// Diagnostics noted and not yet written to the logger.
    unlogged: Vec<String>,
    /// Whether a windowless Finder's real hidden state was checked this run.
    host_probed: bool,
    /// The desktop host activated last, and since when the hides wait for it
    /// to become active (`None` once they stop waiting).
    host_activation: Option<(ApplicationId, Option<Instant>)>,
    /// The current host choice was observed active: its activation is
    /// satisfied and never sent again for this choice.
    host_seen_active: bool,
    /// Since when each application's unhide waits for its parked windows'
    /// restores to be acknowledged (bounded by [`FRAME_PLAN_DEADLINE`]).
    restore_waits: BTreeMap<ApplicationId, Instant>,
}

impl Ledger {
    /// Records a diagnostic. The line is logged by the control once its lock is
    /// released (see `BookGuard`), never from here.
    fn note(&mut self, message: String) {
        if self.logger.0.is_some() {
            self.unlogged.push(format!("tiling visibility: {message}"));
        }
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(message);
    }

    /// When the earliest waiting entry times out after `now`, so the actor
    /// wakes for it. A deadline already reached was acted on (or is inert) by
    /// the plan that ran at `now`, so it never asks for another wake.
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.entries
            .values()
            .filter(|entry| !entry.hide_inflight && !entry.unhide_inflight)
            .filter_map(|entry| entry.wait_since)
            .chain(self.host_activation.and_then(|(_, since)| since))
            .map(|since| since + CONFIRMATION_TIMEOUT)
            .chain(self.restore_waits.values().map(|since| *since + FRAME_PLAN_DEADLINE))
            .filter(|due| *due > now)
            .min()
    }

    /// Plans hides and unhides from a requirement at actor time `now`. With
    /// `enabled` false (no authority, or sealed) it only clears applications
    /// that are gone.
    #[allow(
        clippy::too_many_lines,
        reason = "one linear pass over the requirement's applications"
    )]
    pub fn plan(
        &mut self,
        requirement: &VisibilityRequirement,
        live: &dyn Fn(ApplicationId) -> bool,
        enabled: bool,
        now: Instant,
    ) -> Vec<Planned> {
        let gone: Vec<ApplicationId> =
            self.entries.keys().copied().filter(|application| !live(*application)).collect();
        for application in gone {
            self.observe(application, Observation::Gone);
        }
        self.suppressed.retain(|application| live(*application));
        if !enabled {
            return Vec::new();
        }
        let mut planned = Vec::new();
        self.restore_waits.retain(|application, _| {
            requirement.app(*application).is_some_and(|app| app.restore_pending)
        });
        let hold = self.plan_activation(requirement, now, &mut planned);
        for app in &requirement.apps {
            // Finder without a tracked window hosts the desktop: it is shown.
            let needed = !app.needed_by.is_empty() || app.host;
            if needed || app.rehide {
                self.suppressed.remove(&app.application);
            }
            // A record that proves wrong against the observed visibility is
            // resolved here, so no state can hold an application forever.
            if let Some(entry) = self.entries.get_mut(&app.application)
                && !entry.hide_inflight
                && !entry.unhide_inflight
            {
                if entry.unhide_sent {
                    if app.externally_hidden {
                        let since = *entry.wait_since.get_or_insert(now);
                        if now.saturating_duration_since(since) >= CONFIRMATION_TIMEOUT {
                            // The shown observation never came: allow another try.
                            // The unhide may still land late (`unhide_possible`).
                            entry.unhide_sent = false;
                            entry.wait_since = None;
                            entry.unhide_failures = entry.unhide_failures.saturating_add(1);
                            entry.reason = Some("unhide was not confirmed".to_owned());
                        }
                    } else {
                        // Our unhide is done (or was never needed): released.
                        self.entries.remove(&app.application);
                        self.released += 1;
                    }
                } else if entry.ownership == Ownership::Ambiguous && !app.externally_hidden {
                    // Visible: nothing is held hidden, so nothing is owned. The
                    // show may have been the user's, so do not fight it: no hide
                    // until the application is needed again.
                    self.entries.remove(&app.application);
                    self.suppressed.insert(app.application);
                    let message = format!(
                        "{:?}: ambiguous record dropped, the application is visible; not hidden \
                         again until needed",
                        app.application
                    );
                    self.note(message);
                }
            }
            match self.entries.get_mut(&app.application) {
                None => {
                    if app.hide_wanted
                        && !app.externally_hidden
                        && !(hold || self.suppressed.contains(&app.application))
                    {
                        self.entries.insert(app.application, Entry::new());
                        planned.push(Planned::Hide(app.application));
                    }
                }
                Some(entry) => {
                    if entry.hide_inflight || entry.unhide_inflight || entry.unhide_sent {
                        continue;
                    }
                    let owned = matches!(
                        entry.ownership,
                        Ownership::Confirmed
                            | Ownership::PendingIssued
                            | Ownership::PendingPossible
                    );
                    if needed {
                        entry.hide_attempts = 0;
                        entry.wait_since = None;
                        // A parked window's restore goes out while the
                        // application is still hidden: the unhide waits for
                        // its acknowledgement, at most `FRAME_PLAN_DEADLINE`.
                        if owned && app.restore_pending {
                            let since = *self.restore_waits.entry(app.application).or_insert(now);
                            if now.saturating_duration_since(since) < FRAME_PLAN_DEADLINE {
                                continue;
                            }
                        }
                        if owned && entry.unhide_failures < MAX_UNHIDE_FAILURES {
                            entry.unhide_inflight = true;
                            planned.push(Planned::Unhide(app.application));
                        }
                        continue;
                    }
                    // Not needed: a failed-unhide streak must not block the next switch.
                    entry.unhide_failures = 0;
                    if owned && app.hide_wanted && !app.externally_hidden && !entry.read_hidden {
                        // We hold it hidden, yet it is observed visible: the
                        // hide did not land or its notification was lost.
                        // Not while the desktop host is not active yet.
                        let since = *entry.wait_since.get_or_insert(now);
                        let due = !hold
                            && (entry.rearmed
                                || now.saturating_duration_since(since) >= CONFIRMATION_TIMEOUT);
                        if due
                            && entry.hide_attempts < MAX_HIDE_ATTEMPTS
                            && !self.suppressed.contains(&app.application)
                        {
                            entry.wait_since = None;
                            entry.hide_attempts += 1;
                            entry.rearmed = false;
                            entry.hide_inflight = true;
                            planned.push(Planned::Hide(app.application));
                        } else if due && entry.hide_attempts >= MAX_HIDE_ATTEMPTS {
                            self.abandon(app.application, requirement);
                        }
                    } else {
                        entry.wait_since = None;
                    }
                }
            }
        }
        self.plan_host(requirement, &mut planned);
        // The desktop host is shown (and made frontmost) before the hides.
        planned.sort_by_key(Planned::rank);
        planned
    }

    /// Activates a non-Finder desktop host once per choice; `true` while the
    /// hides must wait for it to become active (at most
    /// [`CONFIRMATION_TIMEOUT`], or until its activation is refused). Hiding
    /// the frontmost application while the host is not frontmost lets macOS
    /// activate (and show) another hidden application instead.
    fn plan_activation(
        &mut self,
        requirement: &VisibilityRequirement,
        now: Instant,
        planned: &mut Vec<Planned>,
    ) -> bool {
        let Some(host) = requirement.desktop_host else {
            self.host_activation = None;
            self.host_seen_active = false;
            return false;
        };
        if self.host_activation.is_none_or(|(application, _)| application != host) {
            self.host_seen_active = false;
        }
        if requirement.host_active {
            if !self.host_seen_active {
                self.host_activation = Some((host, None));
                self.host_seen_active = true;
            }
            return false;
        }
        match &mut self.host_activation {
            Some((application, since)) if *application == host => match *since {
                Some(started) if now.saturating_duration_since(started) < CONFIRMATION_TIMEOUT => {
                    true
                }
                Some(_) => {
                    *since = None;
                    self.note(format!("{host:?}: desktop host not active in time"));
                    false
                }
                None => false,
            },
            _ => {
                self.host_activation = Some((host, Some(now)));
                planned.push(Planned::Activate(host));
                true
            }
        }
    }

    /// A windowless Finder is shown whoever hid it (showing it shows nothing):
    /// checked once per run (an earlier run may have hidden it), and again when
    /// it is observed hidden and this turn hides something (a switch needs it).
    fn plan_host(&mut self, requirement: &VisibilityRequirement, planned: &mut Vec<Planned>) {
        let hides = planned.iter().any(|request| matches!(request, Planned::Hide(_)));
        for app in requirement.apps.iter().filter(|app| app.host) {
            // A windowless host other than Finder exists only when a switch
            // needs it, so it counts as a turn that hides something.
            let switch = hides || requirement.desktop_host == Some(app.application);
            if self.entries.contains_key(&app.application)
                || !(!self.host_probed || (app.externally_hidden && switch))
            {
                continue;
            }
            self.host_probed = true;
            let mut entry = Entry::new();
            entry.ownership = Ownership::Confirmed;
            entry.hide_inflight = false;
            entry.unhide_inflight = true;
            entry.probe = true;
            self.entries.insert(app.application, entry);
            planned.push(Planned::Unhide(app.application));
        }
        // Once startup has tried every application the once-per-run probe is
        // spent, whether or not Finder was windowless then.
        self.host_probed |= requirement.settled;
    }

    /// Marks `application`'s hide abandoned, logging it once.
    fn abandon(&mut self, application: ApplicationId, requirement: &VisibilityRequirement) {
        let reason = ABANDONED_REASON;
        let Some(entry) = self.entries.get_mut(&application) else {
            return;
        };
        if entry.abandoned {
            return;
        }
        entry.abandoned = true;
        entry.reason = Some(reason.to_owned());
        let why = match (requirement.finder_held, requirement.desktop_host) {
            (true, None) => {
                "macOS keeps the last visible regular application, Finder is hidden because it \
                 has windows on a hidden workspace, and no windowless application was available \
                 as host either"
            }
            (true, Some(_)) => {
                "macOS keeps the last visible regular application, Finder is hidden because it \
                 has windows on a hidden workspace, and the windowless desktop host did not take \
                 over"
            }
            _ => "macOS keeps the last visible regular application",
        };
        let message =
            format!("{application:?}: {reason} ({why}); retried at the next workspace switch");
        self.note(message);
    }

    /// Any intent or activation gives every abandoned hide another bounded
    /// round, sent at the next plan: another application may be visible by now.
    /// Only a really abandoned record we hold is re-armed, never one still in
    /// its last wait or an ambiguous one.
    pub fn rearm_abandoned(&mut self) {
        // A host refused or timed out before it was ever active is activated
        // again; one seen active is not (the user may be in another app).
        if !self.host_seen_active && self.host_activation.is_some_and(|(_, since)| since.is_none())
        {
            self.host_activation = None;
        }
        for entry in self.entries.values_mut() {
            let owned = matches!(
                entry.ownership,
                Ownership::Confirmed | Ownership::PendingIssued | Ownership::PendingPossible
            );
            if entry.abandoned && owned && !entry.hide_inflight {
                entry.abandoned = false;
                entry.hide_attempts = 0;
                entry.rearmed = true;
                entry.reason = None;
            }
        }
    }

    /// An effect that never ran: forget its in-flight mark.
    pub fn cancel_planned(&mut self, planned: Planned) {
        match planned {
            Planned::Hide(application) => {
                if self.entries.get(&application).is_some_and(|entry| entry.hide_inflight) {
                    self.entries.remove(&application);
                }
            }
            Planned::Unhide(application) => {
                if let Some(entry) = self.entries.get_mut(&application) {
                    entry.unhide_inflight = false;
                }
            }
            Planned::Activate(application) => self.apply(Report::Activate(application, false)),
        }
    }

    /// Marks an unhide in flight when `application` is an owned hidden one that
    /// no operation is already working on, and whose unhide was not already
    /// sent (the turn's planned unhide runs right before its focus). `true`
    /// when the caller may unhide.
    pub fn begin_unhide(&mut self, application: ApplicationId) -> bool {
        let Some(entry) = self.entries.get_mut(&application) else {
            return false;
        };
        let owned = matches!(
            entry.ownership,
            Ownership::Confirmed | Ownership::PendingIssued | Ownership::PendingPossible
        );
        if !owned || entry.hide_inflight || entry.unhide_inflight || entry.unhide_sent {
            return false;
        }
        entry.unhide_inflight = true;
        true
    }

    /// Whether our hide of `application` has not settled: it is in flight, or
    /// sent with no hidden notice seen yet (and we are not unhiding it). An
    /// activation of such an application is a side effect of our own hide.
    #[must_use]
    pub fn hide_unsettled(&self, application: ApplicationId) -> bool {
        self.entries.get(&application).is_some_and(|entry| {
            !entry.ours_unhiding()
                && (entry.hide_inflight
                    || matches!(
                        entry.ownership,
                        Ownership::PendingIssued | Ownership::PendingPossible
                    ))
        })
    }

    /// Folds one worker result.
    pub fn apply(&mut self, report: Report) {
        match report {
            Report::Hide(application, evidence) => self.apply_hide(application, evidence),
            Report::Unhide(application, evidence) => self.apply_unhide(application, evidence),
            Report::Activate(application, sent) => {
                if let Some((host, since)) = &mut self.host_activation
                    && *host == application
                    && !sent
                    && since.is_some()
                {
                    // Refused: the hides go out now and the abandon path decides.
                    *since = None;
                    self.note(format!("{application:?}: desktop host activation not sent"));
                }
            }
        }
    }

    fn apply_hide(&mut self, application: ApplicationId, evidence: HideEvidence) {
        let Some(entry) = self.entries.get_mut(&application) else {
            return;
        };
        entry.hide_inflight = false;
        // A newer request replaces an earlier possible unhide (while in
        // flight, its own mark attributes a show).
        entry.unhide_possible = false;
        let (hidden_seen, shown_seen) = (entry.hidden_seen, entry.shown_seen);
        entry.hidden_seen = false;
        entry.shown_seen = false;
        match evidence {
            HideEvidence::NotSent(reason) => {
                self.entries.remove(&application);
                self.note(format!("{application:?}: hide not sent ({reason}); never owned"));
            }
            HideEvidence::Confirmed => {
                entry.ownership = Ownership::Confirmed;
                entry.read_hidden = !shown_seen;
                entry.landed();
            }
            HideEvidence::Sent | HideEvidence::Possible(_) => {
                let reason = match &evidence {
                    HideEvidence::Possible(reason) => Some(reason.clone()),
                    _ => None,
                };
                if shown_seen {
                    entry.ownership = Ownership::Ambiguous;
                    entry.reason = Some("shown while a hide of ours may have landed".to_owned());
                    let message = format!(
                        "{application:?}: ambiguous, cannot tell our hide from an external show"
                    );
                    self.note(message);
                } else if hidden_seen {
                    entry.ownership = Ownership::Confirmed;
                    entry.landed();
                } else if let Some(reason) = reason {
                    entry.ownership = Ownership::PendingPossible;
                    entry.reason = Some(reason);
                } else {
                    entry.ownership = Ownership::PendingIssued;
                }
            }
        }
    }

    fn apply_unhide(&mut self, application: ApplicationId, evidence: UnhideEvidence) {
        let Some(entry) = self.entries.get_mut(&application) else {
            return;
        };
        entry.unhide_inflight = false;
        // This newer request replaces an earlier possible unhide.
        entry.unhide_possible = false;
        match evidence {
            UnhideEvidence::Shown | UnhideEvidence::Gone => {
                self.entries.remove(&application);
                self.released += 1;
            }
            UnhideEvidence::Sent => {
                entry.unhide_sent = true;
                entry.unhide_possible = true;
            }
            UnhideEvidence::Possible(reason) => {
                // Like a possible hide: waited on as sent, with its reason, and
                // its late shown notice stays ours.
                entry.unhide_sent = true;
                entry.unhide_possible = true;
                entry.reason = Some(reason);
            }
            UnhideEvidence::Failed(reason) => {
                entry.unhide_failures = entry.unhide_failures.saturating_add(1);
                entry.reason = Some(reason);
            }
        }
    }

    /// Folds one observation of an application's visibility.
    pub fn observe(&mut self, application: ApplicationId, observation: Observation) {
        match observation {
            Observation::Gone => {
                if self.entries.remove(&application).is_some() {
                    self.released += 1;
                }
                self.suppressed.remove(&application);
            }
            Observation::Hidden => {
                if let Some(entry) = self.entries.get_mut(&application) {
                    // Hidden after all: an uncertain unhide no longer explains
                    // a later show.
                    entry.unhide_possible = false;
                    if entry.hide_inflight {
                        entry.hidden_seen = true;
                    } else if matches!(
                        entry.ownership,
                        Ownership::PendingIssued | Ownership::PendingPossible
                    ) {
                        entry.ownership = Ownership::Confirmed;
                        entry.reason = None;
                    }
                    if entry.abandoned {
                        // The hide landed after all: no stale abandon reason.
                        entry.abandoned = false;
                        entry.reason = None;
                    }
                    entry.hide_attempts = 0;
                    entry.wait_since = None;
                }
            }
            Observation::Shown => self.observe_shown(application),
        }
    }

    fn observe_shown(&mut self, application: ApplicationId) {
        let Some(entry) = self.entries.get_mut(&application) else {
            return;
        };
        if entry.hide_inflight {
            entry.shown_seen = true;
            return;
        }
        let ours = entry.ours_unhiding();
        // Late only once its confirmation wait ended (`unhide_sent` cleared);
        // a shown notice within the wait is the plain confirmation.
        if entry.unhide_possible && !entry.unhide_sent {
            self.note(format!(
                "{application:?}: shown by our uncertain unhide landing late; released"
            ));
        }
        let Some(entry) = self.entries.get_mut(&application) else {
            return;
        };
        match entry.ownership {
            Ownership::Confirmed => {
                self.entries.remove(&application);
                self.released += 1;
                if !ours {
                    // The user showed it: do not hide it again until needed.
                    self.suppressed.insert(application);
                    self.note(format!(
                        "{application:?}: shown outside Stache; not hidden again until needed"
                    ));
                }
            }
            Ownership::PendingIssued | Ownership::PendingPossible => {
                if ours {
                    self.entries.remove(&application);
                    self.released += 1;
                } else {
                    entry.ownership = Ownership::Ambiguous;
                    entry.reason = Some("shown while a hide of ours may have landed".to_owned());
                    let message = format!(
                        "{application:?}: ambiguous, cannot tell our hide from an external show"
                    );
                    self.note(message);
                }
            }
            Ownership::Ambiguous => {}
        }
    }

    /// The applications a restore must try to unhide.
    #[must_use]
    pub fn restore_candidates(&self) -> Vec<ApplicationId> {
        self.entries
            .iter()
            .filter(|(_, entry)| {
                matches!(
                    entry.ownership,
                    Ownership::Confirmed | Ownership::PendingIssued | Ownership::PendingPossible
                ) && !entry.unhide_inflight
            })
            .map(|(application, _)| *application)
            .collect()
    }

    /// Folds the result of a restoration unhide.
    pub fn restored(&mut self, application: ApplicationId, evidence: UnhideEvidence) {
        match evidence {
            UnhideEvidence::Shown | UnhideEvidence::Sent | UnhideEvidence::Gone => {
                if self.entries.remove(&application).is_some() {
                    self.released += 1;
                }
            }
            // A restore holds an uncertain unhide to its readback: still owed.
            UnhideEvidence::Possible(reason) | UnhideEvidence::Failed(reason) => {
                if let Some(entry) = self.entries.get_mut(&application) {
                    entry.unhide_failures = entry.unhide_failures.saturating_add(1);
                    entry.reason = Some(reason);
                }
            }
        }
    }

    /// Every record, ordered by application.
    #[must_use]
    pub fn owned(&self) -> Vec<OwnedApp> {
        self.entries
            .iter()
            .map(|(application, entry)| OwnedApp {
                application: *application,
                ownership: entry.ownership,
                reason: entry.reason.clone(),
                unhide_failures: entry.unhide_failures,
            })
            .collect()
    }

    /// The ownership of one application, if recorded.
    #[must_use]
    pub fn ownership(&self, application: ApplicationId) -> Option<Ownership> {
        self.entries.get(&application).map(|entry| entry.ownership)
    }

    /// Test seed: records `application` as already settled in `ownership`.
    #[cfg(test)]
    pub fn seed(&mut self, application: ApplicationId, ownership: Ownership) {
        let mut entry = Entry::new();
        entry.hide_inflight = false;
        entry.ownership = ownership;
        if ownership == Ownership::Ambiguous {
            entry.reason = Some("seeded".to_owned());
        }
        self.entries.insert(application, entry);
    }

    /// Test view of the noted diagnostics, oldest first.
    #[cfg(test)]
    #[must_use]
    pub fn diagnostics(&self) -> Vec<String> { self.log.iter().cloned().collect() }

    /// The read-only facts forced-visible parking needs about `application`
    /// (see [`LedgerFact`]). `planned` is this turn's plan: a hide in it is
    /// hide work, so a plain workspace switch is never forced visible.
    #[must_use]
    pub fn fact(
        &self,
        application: ApplicationId,
        planned: &[Planned],
        now: Instant,
    ) -> LedgerFact {
        let entry = self.entries.get(&application).filter(|entry| !entry.abandoned);
        LedgerFact {
            suppressed: self.suppressed.contains(&application),
            ambiguous: self
                .entries
                .get(&application)
                .is_some_and(|entry| entry.ownership == Ownership::Ambiguous),
            hide_pending: entry.is_some_and(|entry| {
                entry.hide_inflight
                    || matches!(
                        entry.ownership,
                        Ownership::PendingIssued | Ownership::PendingPossible
                    )
            }),
            confirming: entry.is_some_and(|entry| {
                !entry.unhide_sent
                    && entry.wait_since.is_some_and(|since| {
                        now.saturating_duration_since(since) < CONFIRMATION_TIMEOUT
                    })
            }),
            hide_planned: planned.contains(&Planned::Hide(application)),
            fresh_show: false,
        }
    }

    /// Test seed: an owned record whose hide re-sends were all spent.
    #[cfg(test)]
    pub fn seed_abandoned(&mut self, application: ApplicationId) {
        self.seed(application, Ownership::Confirmed);
        if let Some(entry) = self.entries.get_mut(&application) {
            entry.abandoned = true;
            entry.hide_attempts = MAX_HIDE_ATTEMPTS;
        }
    }

    /// Whether `application` is suppressed after an external show.
    #[must_use]
    pub fn is_suppressed(&self, application: ApplicationId) -> bool {
        self.suppressed.contains(&application)
    }

    /// Records released so far.
    #[must_use]
    pub const fn released(&self) -> u64 { self.released }
}

// ---------------------------------------------------------------------------
// The shared control
// ---------------------------------------------------------------------------

enum Armed {
    Visibility(VisibilityAuthorization),
    Activation(ActivationAuthorization),
    Hidden(ApplicationIssuance),
}

impl Armed {
    fn cancel(&self) {
        match self {
            Self::Visibility(authorization) => {
                let _ = authorization.cancel();
            }
            Self::Activation(authorization) => {
                let _ = authorization.cancel();
            }
            Self::Hidden(issuance) => {
                let _ = issuance.cancel();
            }
        }
    }
}

#[derive(Default)]
struct Book {
    ledger: Ledger,
    inbox: VecDeque<Report>,
    sealed: bool,
    outstanding: usize,
    armed: BTreeMap<u64, Armed>,
    next_armed: u64,
    focus: VecDeque<FocusReport>,
    /// Refused public hides and unhides whose `AXHidden` fallback runs later
    /// in the turn's batch, after its other sends (see
    /// [`VisibilityControl::execute_public_hides`] and
    /// [`VisibilityControl::execute_unhide`]).
    deferred_fallbacks: Vec<Deferred>,
    /// Display names of the applications the actor planned for, used only by
    /// the timing lines (see [`VisibilityControl::name_apps`]).
    names: BTreeMap<ApplicationId, String>,
    /// Applications with a parked window's restore owed or unacknowledged,
    /// set by the actor each turn: a focus unhide waits for those writes.
    restoring: BTreeSet<ApplicationId>,
}

/// A refused public request whose `AXHidden` fallback was deferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deferred {
    Hide(ApplicationId),
    Unhide(ApplicationId),
}

/// One deferred fallback that finished (see
/// [`VisibilityControl::execute_deferred_fallbacks`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackDone {
    /// A hide, with whether it may have reached the application.
    Hide(ApplicationId, bool),
    /// An unhide.
    Unhide(ApplicationId),
}

/// What one send's `AXHidden` fallback did, for its timing line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackTiming {
    /// No fallback was needed.
    None,
    /// Deferred until after the batch's other sends.
    Deferred,
    /// Not written: the application already complied, as observed.
    Skipped(&'static str),
    /// Written (with its readback), with its result and duration.
    Ran(String, Duration),
}

/// One timing line of a visibility send (without the `tiling visibility:`
/// prefix): the application, the operation, the public call's outcome and
/// duration (`None` for a deferred fallback run on its own), and the fallback.
#[must_use]
pub fn timing_line(
    name: &str,
    operation: &str,
    public: Option<(&str, Duration)>,
    fallback: &FallbackTiming,
) -> String {
    let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
    let public = public.map_or_else(String::new, |(outcome, took)| {
        format!(" public {outcome} in {:.1} ms;", ms(took))
    });
    let fallback = match fallback {
        FallbackTiming::None => "no fallback".to_owned(),
        FallbackTiming::Deferred => "fallback deferred".to_owned(),
        FallbackTiming::Skipped(why) => format!("fallback skipped, {why}"),
        FallbackTiming::Ran(outcome, took) => {
            format!("fallback AXHidden {outcome} in {:.1} ms", ms(*took))
        }
    };
    format!("timing {name} {operation}:{public} {fallback}")
}

impl Book {
    fn fold(&mut self) {
        while let Some(report) = self.inbox.pop_front() {
            self.ledger.apply(report);
        }
    }
}

struct Shared {
    book: Mutex<Book>,
    idle: Condvar,
}

/// The locked [`Book`]. Dropping it releases the lock first and only then
/// writes the diagnostics the ledger noted meanwhile, so the logger is never
/// called with the `book` mutex held.
struct BookGuard<'a> {
    guard: Option<MutexGuard<'a, Book>>,
}

impl std::ops::Deref for BookGuard<'_> {
    type Target = Book;

    fn deref(&self) -> &Book { self.guard.as_ref().expect("held until drop") }
}

impl std::ops::DerefMut for BookGuard<'_> {
    fn deref_mut(&mut self) -> &mut Book { self.guard.as_mut().expect("held until drop") }
}

impl Drop for BookGuard<'_> {
    fn drop(&mut self) {
        let Some(mut guard) = self.guard.take() else { return };
        let lines = std::mem::take(&mut guard.ledger.unlogged);
        let origin = guard.ledger.logger.1;
        let logger = if lines.is_empty() {
            None
        } else {
            guard.ledger.logger.0.clone()
        };
        drop(guard);
        if let Some(logger) = logger {
            for line in lines {
                logger.debug(format!("{} {line}", origin.stamp()));
            }
        }
    }
}

/// The native capabilities one execution needs.
pub struct Exec<'a> {
    /// Hide, unhide and activation. `None` when the observation could not be
    /// installed: nothing is hidden and focus cannot activate.
    pub actions: Option<&'a ApplicationActions>,
    /// The window backend (`AXHidden` fallback and raise).
    pub backend: &'a dyn WindowBackend,
    /// The backend epoch.
    pub epoch: RuntimeEpoch,
    /// Cancels waits.
    pub cancel: &'a CancellationToken,
}

/// The result of one unhide before any settle.
#[derive(Debug)]
enum UnhideAttempt {
    Done(UnhideEvidence),
    /// A restore's accepted `AXHidden` write was not confirmed by the first
    /// readback; the string is the owed reason.
    Unsettled(String),
    /// The public unhide was refused and its `AXHidden` fallback deferred.
    Deferred,
}

/// Where a refused public unhide's `AXHidden` fallback runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnhideMode {
    /// At stop: inline, held to its readback.
    Restore,
    /// Inline: a focus's own unhide, right before its activation.
    Inline,
    /// Deferred after the batch's other sends.
    Defer,
}

/// One step of a focus request, in the order it ran.
#[derive(Clone, Debug, PartialEq)]
pub enum FocusStep {
    /// The owned-hidden application was unhidden first.
    Unhide(UnhideEvidence),
    /// The only activation path.
    Activate(ActivationOutcome),
    /// `AXRaise` through the backend issuance gate.
    Raise(WindowActionOutcome),
    /// The unhide waited for a parked window's restore: `true` when it was
    /// acknowledged, `false` when [`FRAME_PLAN_DEADLINE`] expired first.
    RestoreWait(bool),
    /// A step did not run.
    Skipped(&'static str),
}

/// The typed outcome of one focus request. Enqueueing is never success.
#[derive(Clone, Debug, PartialEq)]
pub struct FocusReport {
    /// The window asked for.
    pub window: WindowInstance,
    /// What ran, in order.
    pub steps: Vec<FocusStep>,
}

/// What a restore found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreOutcome {
    /// Applications restored or cleared this attempt.
    pub cleared: usize,
    /// Records still owed (failed or uncertain unhide).
    pub remaining: Vec<OwnedApp>,
    /// Ambiguous records: reported and retained, never unhidden.
    pub ambiguous: Vec<OwnedApp>,
    /// Why the restore could not run to the end.
    pub blocked: Option<String>,
}

impl RestoreOutcome {
    /// Nothing is owed any more.
    #[must_use]
    pub const fn is_complete(&self) -> bool { self.blocked.is_none() && self.remaining.is_empty() }
}

/// The ledger plus the seal, the in-flight accounting and the executors.
pub struct VisibilityControl {
    shared: Arc<Shared>,
}

impl Default for VisibilityControl {
    fn default() -> Self { Self::new() }
}

impl VisibilityControl {
    /// An empty, unsealed control.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                book: Mutex::new(Book::default()),
                idle: Condvar::new(),
            }),
        }
    }

    fn book(&self) -> BookGuard<'_> {
        BookGuard {
            guard: Some(self.shared.book.lock().unwrap_or_else(PoisonError::into_inner)),
        }
    }

    /// Reports hide and unhide results and ledger decisions through `logger`.
    pub fn set_logger(
        &self,
        logger: Option<stache_sdk::ScopedLogger>,
        origin: crate::logclock::LogOrigin,
    ) {
        self.book().ledger.logger = LedgerLog(logger, origin);
    }

    /// Records the display names the timing lines use, and forgets those of
    /// applications that are no longer `live`. Does nothing without a logger.
    pub fn name_apps(
        &self,
        names: impl IntoIterator<Item = (ApplicationId, String)>,
        live: &dyn Fn(ApplicationId) -> bool,
    ) {
        let mut book = self.book();
        if book.ledger.logger.0.is_none() {
            return;
        }
        book.names.retain(|application, _| live(*application));
        book.names.extend(names);
    }

    /// Logs one send's timing line (debug), never under the `book` lock.
    fn log_timing(
        &self,
        application: ApplicationId,
        operation: &str,
        public: Option<(&dyn std::fmt::Debug, Duration)>,
        fallback: &FallbackTiming,
    ) {
        let (logger, origin, name) = {
            let book = self.book();
            let Some(logger) = book.ledger.logger.0.clone() else {
                return;
            };
            (
                logger,
                book.ledger.logger.1,
                book.names.get(&application).cloned(),
            )
        };
        let name = name.unwrap_or_else(|| format!("{application:?}"));
        let outcome = public.map(|(outcome, took)| (format!("{outcome:?}"), took));
        let public = outcome.as_ref().map(|(outcome, took)| (outcome.as_str(), *took));
        logger.debug(format!(
            "{} tiling visibility: {}",
            origin.stamp(),
            timing_line(&name, operation, public, fallback)
        ));
    }

    /// Seals: no new normal hide or unhide, and every armed one-shot
    /// authorization is cancelled at once (one atomic per request, never
    /// waiting on a native send). Idempotent.
    pub fn seal(&self) {
        let mut book = self.book();
        book.sealed = true;
        for armed in book.armed.values() {
            armed.cancel();
        }
        drop(book);
        self.shared.idle.notify_all();
    }

    /// Whether the control is sealed.
    #[must_use]
    pub fn is_sealed(&self) -> bool { self.book().sealed }

    // ---- actor side --------------------------------------------------

    /// Plans the hides and unhides the requirement asks for and marks each in
    /// flight. `enabled` is the actor's frame/action authority; a sealed
    /// control plans nothing.
    pub fn plan(
        &self,
        requirement: &VisibilityRequirement,
        live: &dyn Fn(ApplicationId) -> bool,
        enabled: bool,
        now: Instant,
    ) -> Vec<Planned> {
        let mut book = self.book();
        book.fold();
        let enabled = enabled && !book.sealed;
        let planned = book.ledger.plan(requirement, live, enabled, now);
        book.outstanding += planned.len();
        planned
    }

    /// See [`Ledger::rearm_abandoned`].
    pub fn rearm_abandoned(&self) { self.book().ledger.rearm_abandoned(); }

    /// Whether our hide of `application` has not settled: see
    /// [`Ledger::hide_unsettled`].
    #[must_use]
    pub fn hide_unsettled(&self, application: ApplicationId) -> bool {
        let mut book = self.book();
        book.fold();
        book.ledger.hide_unsettled(application)
    }

    /// When the actor must wake to resolve a lost notification: see
    /// [`Ledger::next_deadline`].
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.book().ledger.next_deadline(now)
    }

    /// A planned effect never reached the worker.
    pub fn cancel_planned(&self, planned: Planned) {
        let mut book = self.book();
        book.ledger.cancel_planned(planned);
        book.outstanding = book.outstanding.saturating_sub(1);
        drop(book);
        self.shared.idle.notify_all();
    }

    /// Folds one observation of an application's visibility.
    pub fn observe(&self, application: ApplicationId, observation: Observation) {
        let mut book = self.book();
        book.fold();
        book.ledger.observe(application, observation);
    }

    /// The ledger facts of `applications` for forced-visible parking, after
    /// this turn's `planned` requests (see [`Ledger::fact`]).
    #[must_use]
    pub fn facts(
        &self,
        applications: impl IntoIterator<Item = ApplicationId>,
        planned: &[Planned],
        now: Instant,
    ) -> BTreeMap<ApplicationId, LedgerFact> {
        let mut book = self.book();
        book.fold();
        let facts = applications
            .into_iter()
            .map(|application| (application, book.ledger.fact(application, planned, now)))
            .collect();
        drop(book);
        facts
    }

    /// Replaces the applications whose parked windows' restores are owed or
    /// unacknowledged (see [`Self::execute_focus`]).
    pub fn set_restoring(&self, restoring: BTreeSet<ApplicationId>) {
        self.book().restoring = restoring;
    }

    /// A focus effect was queued: the drain waits for it.
    pub fn note_focus_dispatched(&self) { self.book().outstanding += 1; }

    /// A focus effect finished or was discarded.
    pub fn finish_focus(&self) {
        let mut book = self.book();
        book.outstanding = book.outstanding.saturating_sub(1);
        drop(book);
        self.shared.idle.notify_all();
    }

    /// Every record, after folding pending reports.
    #[must_use]
    pub fn owned(&self) -> Vec<OwnedApp> {
        let mut book = self.book();
        book.fold();
        book.ledger.owned()
    }

    /// The applications Stache holds hidden or is unhiding: every record whose
    /// hide is ours (`Confirmed`, `PendingIssued`, `PendingPossible`). An
    /// `Ambiguous` record is not claimed.
    #[must_use]
    pub fn hidden_apps(&self) -> std::collections::BTreeSet<ApplicationId> {
        self.owned()
            .into_iter()
            .filter(|app| app.ownership != Ownership::Ambiguous)
            .map(|app| app.application)
            .collect()
    }

    /// Test seed: see [`Ledger::seed`].
    #[cfg(test)]
    pub fn seed(&self, application: ApplicationId, ownership: Ownership) {
        self.book().ledger.seed(application, ownership);
    }

    /// The records that are `Ambiguous`.
    #[must_use]
    pub fn ambiguous(&self) -> Vec<OwnedApp> {
        self.owned()
            .into_iter()
            .filter(|app| app.ownership == Ownership::Ambiguous)
            .collect()
    }

    /// The ownership of one application.
    #[must_use]
    pub fn ownership(&self, application: ApplicationId) -> Option<Ownership> {
        let mut book = self.book();
        book.fold();
        book.ledger.ownership(application)
    }

    /// Ledger diagnostics, oldest first.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<String> { self.book().ledger.log.iter().cloned().collect() }

    /// The latest focus reports, oldest first.
    #[must_use]
    pub fn focus_reports(&self) -> Vec<FocusReport> { self.book().focus.iter().cloned().collect() }

    /// Requests queued or running.
    #[must_use]
    pub fn outstanding(&self) -> usize { self.book().outstanding }

    /// Waits until nothing is outstanding, `timeout` elapses or `cancel` fires.
    #[must_use]
    pub fn drain(&self, timeout: Duration, cancel: &CancellationToken) -> DrainOutcome {
        let deadline = Instant::now().checked_add(timeout);
        let shared = Arc::clone(&self.shared);
        let _wake = cancel.on_cancel(Arc::new(move || {
            let _held = shared.book.lock().unwrap_or_else(PoisonError::into_inner);
            shared.idle.notify_all();
        }));
        let mut book = self.shared.book.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if book.outstanding == 0 {
                return DrainOutcome::Drained;
            }
            if cancel.is_cancelled() {
                return DrainOutcome::Cancelled { outstanding: book.outstanding };
            }
            let remaining =
                deadline.map_or(DRAIN_QUANTUM, |d| d.saturating_duration_since(Instant::now()));
            if remaining.is_zero() {
                return DrainOutcome::TimedOut { outstanding: book.outstanding };
            }
            book = self
                .shared
                .idle
                .wait_timeout(book, remaining)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    // ---- worker side -------------------------------------------------

    fn arm(&self, armed: Armed) -> Option<u64> {
        let mut book = self.book();
        if book.sealed {
            return None;
        }
        book.next_armed += 1;
        let id = book.next_armed;
        book.armed.insert(id, armed);
        drop(book);
        Some(id)
    }

    fn disarm(&self, id: u64) { self.book().armed.remove(&id); }

    fn report(&self, report: Report) {
        // Log before taking the lock the logger must never be called under.
        let (logger, origin) = {
            let book = self.book();
            (book.ledger.logger.0.clone(), book.ledger.logger.1)
        };
        if let Some(logger) = logger {
            let (level_warn, text) = match &report {
                Report::Hide(app, HideEvidence::NotSent(why)) => {
                    (true, format!("hide of {app:?} not sent: {why}"))
                }
                Report::Hide(app, HideEvidence::Possible(why)) => {
                    (true, format!("hide of {app:?} uncertain: {why}"))
                }
                Report::Hide(app, evidence) => (false, format!("hide of {app:?}: {evidence:?}")),
                Report::Unhide(app, UnhideEvidence::Failed(why)) => {
                    (true, format!("unhide of {app:?} failed: {why}"))
                }
                Report::Unhide(app, UnhideEvidence::Possible(why)) => {
                    (false, format!("unhide of {app:?} uncertain: {why}"))
                }
                Report::Unhide(app, evidence) => {
                    (false, format!("unhide of {app:?}: {evidence:?}"))
                }
                Report::Activate(app, false) => {
                    (true, format!("desktop host activation of {app:?} not sent"))
                }
                Report::Activate(app, true) => {
                    (false, format!("desktop host activation of {app:?} sent"))
                }
            };
            if level_warn {
                logger.warn(format!("tiling visibility: {text}"));
            } else {
                logger.debug(format!("{} tiling visibility: {text}", origin.stamp()));
            }
        }
        let mut book = self.book();
        book.inbox.push_back(report);
        book.outstanding = book.outstanding.saturating_sub(1);
        drop(book);
        self.shared.idle.notify_all();
    }

    /// Reads `AXHidden` (no issuance: a read sends nothing). Anything other
    /// than a plain reading is `Unsupported`, which never confirms.
    fn ax_read_hidden(
        exec: &Exec<'_>,
        application: ApplicationId,
        deadline: Instant,
    ) -> stache_macos::ax::AxReading<bool> {
        match exec.backend.application_hidden(
            HiddenRequest {
                epoch: exec.epoch,
                application,
                operation: HiddenOperation::Read,
                issuance: None,
            },
            exec.cancel,
            Some(deadline),
        ) {
            HiddenOutcome::Read(reading) => reading,
            _ => stache_macos::ax::AxReading::Unsupported,
        }
    }

    fn ax_write(
        &self,
        exec: &Exec<'_>,
        application: ApplicationId,
        hidden: bool,
        restoring: bool,
    ) -> HiddenOutcome {
        let deadline = Instant::now() + VISIBILITY_DEADLINE;
        let issuance = ApplicationIssuance::new(application, deadline);
        let id = if restoring {
            None
        } else {
            match self.arm(Armed::Hidden(issuance.clone())) {
                Some(id) => Some(id),
                None => return HiddenOutcome::NotIssued(NotIssuedReason::Sealed),
            }
        };
        let outcome = exec.backend.application_hidden(
            HiddenRequest {
                epoch: exec.epoch,
                application,
                operation: HiddenOperation::Set(hidden),
                issuance: Some(issuance),
            },
            exec.cancel,
            Some(deadline),
        );
        if let Some(id) = id {
            self.disarm(id);
        }
        outcome
    }

    /// Runs one planned hide: public hide first, `AXHidden` only on a refusal.
    /// Returns whether a hide may have reached the application (`false` is
    /// proof that nothing was sent).
    #[allow(
        clippy::must_use_candidate,
        reason = "the planned hide's result is also reported"
    )]
    pub fn execute_hide(&self, exec: &Exec<'_>, application: ApplicationId) -> bool {
        self.execute_hides(exec, &[application])[0]
    }

    /// Runs the planned hides of one turn together: every public hide is sent
    /// back to back first, then the `AXHidden` fallbacks (each with its
    /// readback) of the refused ones. Returns, per application in order,
    /// whether a hide may have reached it (`false` is proof nothing was sent).
    #[allow(
        clippy::must_use_candidate,
        reason = "the planned hides' results are also reported"
    )]
    pub fn execute_hides(&self, exec: &Exec<'_>, applications: &[ApplicationId]) -> Vec<bool> {
        let mut refused = Vec::new();
        let mut sent = vec![false; applications.len()];
        for (index, application) in applications.iter().copied().enumerate() {
            match self.hide_public(exec, application) {
                Some(evidence) => sent[index] = self.finish_hide(application, evidence),
                None => refused.push(index),
            }
        }
        for index in refused {
            let application = applications[index];
            let evidence = self.run_hide_fallback(exec, application);
            sent[index] = self.finish_hide(application, evidence);
        }
        sent
    }

    /// Sends the public hide of every application back to back and returns,
    /// per application in order, whether a hide may have reached it, or `None`
    /// when it was refused: its `AXHidden` fallback (with its readback) is
    /// kept for [`Self::execute_deferred_fallbacks`], so the shows of the same
    /// turn are not held up by it.
    #[allow(
        clippy::must_use_candidate,
        reason = "the planned hides' results are also reported"
    )]
    pub fn execute_public_hides(
        &self,
        exec: &Exec<'_>,
        applications: &[ApplicationId],
    ) -> Vec<Option<bool>> {
        applications
            .iter()
            .map(|&application| {
                let evidence = self.hide_public(exec, application);
                if evidence.is_none() {
                    self.book().deferred_fallbacks.push(Deferred::Hide(application));
                }
                evidence.map(|evidence| self.finish_hide(application, evidence))
            })
            .collect()
    }

    /// Runs the `AXHidden` fallbacks kept by [`Self::execute_public_hides`]
    /// and [`Self::execute_unhide`], oldest first. A fallback whose
    /// application was already observed hidden (or shown) is not written.
    /// Returns each finished request.
    #[allow(
        clippy::must_use_candidate,
        reason = "the planned requests' results are also reported"
    )]
    pub fn execute_deferred_fallbacks(&self, exec: &Exec<'_>) -> Vec<FallbackDone> {
        let deferred = std::mem::take(&mut self.book().deferred_fallbacks);
        deferred
            .into_iter()
            .map(|request| match request {
                Deferred::Hide(application) => {
                    let evidence = self.run_hide_fallback(exec, application);
                    FallbackDone::Hide(application, self.finish_hide(application, evidence))
                }
                Deferred::Unhide(application) => {
                    self.run_unhide_fallback(exec, application);
                    FallbackDone::Unhide(application)
                }
            })
            .collect()
    }

    /// The kept fallbacks will never run (the effects thread was cancelled or
    /// stopped): each refused hide is reported not sent and each refused
    /// unhide failed. Returns the hides.
    #[allow(
        clippy::must_use_candidate,
        reason = "the planned requests' results are also reported"
    )]
    pub fn abandon_deferred_fallbacks(&self) -> Vec<ApplicationId> {
        let deferred = std::mem::take(&mut self.book().deferred_fallbacks);
        let mut hides = Vec::new();
        for request in deferred {
            match request {
                Deferred::Hide(application) => {
                    let evidence =
                        HideEvidence::NotSent("hide refused; AXHidden fallback not run".to_owned());
                    self.finish_hide(application, evidence);
                    hides.push(application);
                }
                Deferred::Unhide(application) => {
                    let evidence = UnhideEvidence::Failed(
                        "unhide refused; AXHidden fallback not run".to_owned(),
                    );
                    self.report(Report::Unhide(application, evidence));
                }
            }
        }
        hides
    }

    /// A refused hide's `AXHidden` fallback, unless the hidden notification of
    /// our in-flight hide was already observed: then the application complied
    /// with the public hide after all and nothing is written.
    fn run_hide_fallback(&self, exec: &Exec<'_>, application: ApplicationId) -> HideEvidence {
        let complied = {
            let mut book = self.book();
            book.fold();
            book.ledger
                .entries
                .get(&application)
                .is_some_and(|entry| entry.hide_inflight && entry.hidden_seen && !entry.shown_seen)
        };
        if complied {
            self.log_timing(
                application,
                "hide fallback",
                None,
                &FallbackTiming::Skipped("already observed hidden"),
            );
            return HideEvidence::Confirmed;
        }
        let started = Instant::now();
        let evidence = self.hide_fallback(exec, application);
        self.log_timing(
            application,
            "hide fallback",
            None,
            &FallbackTiming::Ran(format!("{evidence:?}"), started.elapsed()),
        );
        evidence
    }

    /// A refused unhide's deferred `AXHidden` fallback, unless our unhide is
    /// no longer pending: its shown notification was observed (the record was
    /// released), the instance is gone, or a newer record replaced it. Then
    /// nothing is written.
    fn run_unhide_fallback(&self, exec: &Exec<'_>, application: ApplicationId) {
        let pending = {
            let mut book = self.book();
            book.fold();
            book.ledger.entries.get(&application).map(|entry| entry.unhide_inflight)
        };
        match pending {
            Some(true) => {}
            None => {
                // Released by its shown observation (or gone): nothing to fold.
                self.log_timing(
                    application,
                    "unhide fallback",
                    None,
                    &FallbackTiming::Skipped("already observed shown"),
                );
                self.report(Report::Unhide(application, UnhideEvidence::Shown));
                return;
            }
            Some(false) => {
                // A newer record (a later hide) owns the entry now: the
                // unhide's result must not be folded into it.
                self.log_timing(
                    application,
                    "unhide fallback",
                    None,
                    &FallbackTiming::Skipped("already observed shown; a newer request is pending"),
                );
                let mut book = self.book();
                book.outstanding = book.outstanding.saturating_sub(1);
                drop(book);
                self.shared.idle.notify_all();
                return;
            }
        }
        let started = Instant::now();
        let evidence = match self.unhide_fallback(exec, application, false) {
            UnhideAttempt::Done(evidence) => evidence,
            UnhideAttempt::Unsettled(reason) => UnhideEvidence::Failed(reason),
            UnhideAttempt::Deferred => unreachable!("a fallback is never deferred again"),
        };
        self.log_timing(
            application,
            "unhide fallback",
            None,
            &FallbackTiming::Ran(format!("{evidence:?}"), started.elapsed()),
        );
        self.report(Report::Unhide(application, evidence));
    }

    fn finish_hide(&self, application: ApplicationId, evidence: HideEvidence) -> bool {
        let sent = !matches!(evidence, HideEvidence::NotSent(_));
        self.report(Report::Hide(application, evidence));
        sent
    }

    /// The public hide. `None`: refused, the `AXHidden` fallback decides.
    fn hide_public(&self, exec: &Exec<'_>, application: ApplicationId) -> Option<HideEvidence> {
        let Some(actions) = exec.actions else {
            return Some(HideEvidence::NotSent(
                "application control unavailable".to_owned(),
            ));
        };
        let authorization =
            actions.visibility_authorization(application, Instant::now() + VISIBILITY_DEADLINE);
        let Some(id) = self.arm(Armed::Visibility(authorization.clone())) else {
            return Some(HideEvidence::NotSent("sealed".to_owned()));
        };
        let started = Instant::now();
        let public = actions.hide(&authorization);
        let took = started.elapsed();
        self.disarm(id);
        let fallback = if public == VisibilityOutcome::Refused {
            FallbackTiming::Deferred
        } else {
            FallbackTiming::None
        };
        self.log_timing(application, "hide", Some((&public, took)), &fallback);
        Some(match public {
            VisibilityOutcome::Requested => HideEvidence::Sent,
            VisibilityOutcome::Refused => return None,
            VisibilityOutcome::Uncertain(error) => {
                HideEvidence::Possible(format!("hide not acknowledged: {error}"))
            }
            other => HideEvidence::NotSent(format!("{other:?}")),
        })
    }

    /// The `AXHidden` fallback of a refused public hide, with its readback.
    /// The readback decides: a write that timed out (`CannotComplete`) while
    /// the application complied still reads hidden.
    fn hide_fallback(&self, exec: &Exec<'_>, application: ApplicationId) -> HideEvidence {
        match self.ax_write(exec, application, true, false) {
            HiddenOutcome::Written {
                observed: stache_macos::ax::AxReading::Value(true),
                ..
            } => HideEvidence::Confirmed,
            HiddenOutcome::Written { status: Ok(()), observed, .. } => {
                if observed == stache_macos::ax::AxReading::Value(true) {
                    HideEvidence::Confirmed
                } else {
                    HideEvidence::Sent
                }
            }
            HiddenOutcome::Written { kind, status, .. } => {
                use stache_macos::windows::IssuedKind;
                if kind == IssuedKind::Uncertain {
                    HideEvidence::Possible(format!("AXHidden fallback uncertain: {status:?}"))
                } else {
                    HideEvidence::NotSent(format!("hide refused; AXHidden {status:?}"))
                }
            }
            HiddenOutcome::Unobserved => {
                HideEvidence::Possible("AXHidden fallback not acknowledged".to_owned())
            }
            other => HideEvidence::NotSent(format!("hide refused; fallback {other:?}")),
        }
    }

    /// Runs one planned desktop host activation through the only activation
    /// path.
    pub fn execute_activate(&self, exec: &Exec<'_>, application: ApplicationId) {
        let sent = exec.actions.is_some_and(|actions| {
            let authorization =
                actions.activation_authorization(application, Instant::now() + VISIBILITY_DEADLINE);
            let Some(id) = self.arm(Armed::Activation(authorization.clone())) else {
                return false;
            };
            let started = Instant::now();
            let activation = actions.activate(&authorization);
            let took = started.elapsed();
            self.disarm(id);
            self.log_timing(
                application,
                "activate",
                Some((&activation, took)),
                &FallbackTiming::None,
            );
            matches!(
                activation,
                ActivationOutcome::Requested | ActivationOutcome::Uncertain(_)
            )
        });
        self.report(Report::Activate(application, sent));
    }

    /// Runs one planned unhide. A refused public unhide's `AXHidden` fallback
    /// is deferred to [`Self::execute_deferred_fallbacks`], so a slow
    /// application never holds up the batch's later sends. Returns whether the
    /// unhide finished (was reported); `false` while its fallback is deferred.
    #[allow(
        clippy::must_use_candidate,
        reason = "the planned unhide's result is also reported"
    )]
    pub fn execute_unhide(&self, exec: &Exec<'_>, application: ApplicationId) -> bool {
        let probe = self.book().ledger.entries.get(&application).is_some_and(|entry| entry.probe);
        if probe
            && Self::ax_read_hidden(exec, application, Instant::now() + VISIBILITY_DEADLINE)
                == stache_macos::ax::AxReading::Value(false)
        {
            self.book().ledger.note(format!("{application:?}: desktop host already shown"));
            self.report(Report::Unhide(application, UnhideEvidence::Shown));
            return true;
        }
        let evidence = match self.unhide_attempt(exec, application, UnhideMode::Defer) {
            UnhideAttempt::Done(evidence) => evidence,
            UnhideAttempt::Unsettled(reason) => UnhideEvidence::Failed(reason),
            UnhideAttempt::Deferred => return false,
        };
        self.report(Report::Unhide(application, evidence));
        true
    }

    /// An unhide whose fallback (if any) runs inline: a focus's own unhide,
    /// which its activation follows.
    fn unhide_evidence(&self, exec: &Exec<'_>, application: ApplicationId) -> UnhideEvidence {
        match self.unhide_attempt(exec, application, UnhideMode::Inline) {
            UnhideAttempt::Done(evidence) => evidence,
            UnhideAttempt::Unsettled(reason) => UnhideEvidence::Failed(reason),
            UnhideAttempt::Deferred => unreachable!("an inline unhide is never deferred"),
        }
    }

    /// One unhide. Only a restore can end `Unsettled`: an accepted `AXHidden`
    /// write whose immediate readback did not confirm (the caller may re-read).
    ///
    /// The public `-[NSRunningApplication unhide]` can answer `NO` during a
    /// stop. The documentation only says it returns `NO` when the request is
    /// not delivered (for example the application is not running or is
    /// terminating) and names no other cause, so none is asserted here: the
    /// `AXHidden` fallback is the designed path and its effect is observed.
    fn unhide_attempt(
        &self,
        exec: &Exec<'_>,
        application: ApplicationId,
        mode: UnhideMode,
    ) -> UnhideAttempt {
        let restoring = mode == UnhideMode::Restore;
        let Some(actions) = exec.actions else {
            return UnhideAttempt::Done(UnhideEvidence::Failed(
                "application control unavailable".to_owned(),
            ));
        };
        let authorization =
            actions.visibility_authorization(application, Instant::now() + VISIBILITY_DEADLINE);
        let id = if restoring {
            None
        } else {
            match self.arm(Armed::Visibility(authorization.clone())) {
                Some(id) => Some(id),
                None => {
                    return UnhideAttempt::Done(UnhideEvidence::Failed("sealed".to_owned()));
                }
            }
        };
        let started = Instant::now();
        let public = actions.unhide(&authorization);
        let took = started.elapsed();
        if let Some(id) = id {
            self.disarm(id);
        }
        let operation = if restoring {
            "restore unhide"
        } else {
            "unhide"
        };
        if public == VisibilityOutcome::Refused {
            if mode == UnhideMode::Defer {
                self.book().deferred_fallbacks.push(Deferred::Unhide(application));
                self.log_timing(
                    application,
                    operation,
                    Some((&public, took)),
                    &FallbackTiming::Deferred,
                );
                return UnhideAttempt::Deferred;
            }
            let fallback_started = Instant::now();
            let attempt = self.unhide_fallback(exec, application, restoring);
            self.log_timing(
                application,
                operation,
                Some((&public, took)),
                &FallbackTiming::Ran(format!("{attempt:?}"), fallback_started.elapsed()),
            );
            return attempt;
        }
        self.log_timing(
            application,
            operation,
            Some((&public, took)),
            &FallbackTiming::None,
        );
        let evidence = match public {
            // `Requested` means the native unhide call returned true. The public
            // path has no confirming channel, so it counts as cleared (also in
            // a restore): requiring a readback here would quarantine every stop.
            // Only the AXHidden fallback has a readback, and a restore holds it
            // to that readback.
            VisibilityOutcome::Requested => UnhideEvidence::Sent,
            VisibilityOutcome::Stale => UnhideEvidence::Gone,
            VisibilityOutcome::Uncertain(error) => {
                UnhideEvidence::Possible(format!("unhide not acknowledged: {error}"))
            }
            other => UnhideEvidence::Failed(format!("{other:?}")),
        };
        UnhideAttempt::Done(evidence)
    }

    /// The `AXHidden(false)` fallback of a refused public unhide, with its
    /// readback. A restore holds it to that readback (`Unsettled` otherwise).
    /// The readback decides: a write that timed out (`CannotComplete`) while
    /// the application complied still reads shown.
    fn unhide_fallback(
        &self,
        exec: &Exec<'_>,
        application: ApplicationId,
        restoring: bool,
    ) -> UnhideAttempt {
        let evidence = match self.ax_write(exec, application, false, restoring) {
            HiddenOutcome::Written {
                observed: stache_macos::ax::AxReading::Value(false),
                ..
            } => UnhideEvidence::Shown,
            HiddenOutcome::Written { status: Ok(()), observed, .. } => {
                if observed == stache_macos::ax::AxReading::Value(false) {
                    UnhideEvidence::Shown
                } else if restoring {
                    // An accepted write without a confirming readback proves
                    // nothing: the record stays owed (spec 06: an uncertain
                    // unhide remains pending).
                    return UnhideAttempt::Unsettled(format!(
                        "AXHidden write accepted but not confirmed by readback ({observed:?})"
                    ));
                } else {
                    UnhideEvidence::Sent
                }
            }
            // An uncertain write may still land; only a readback that says
            // hidden proves it did not (yet).
            HiddenOutcome::Written {
                kind: stache_macos::windows::IssuedKind::Uncertain,
                status,
                observed,
            } if observed != stache_macos::ax::AxReading::Value(true) => UnhideEvidence::Possible(
                format!("AXHidden fallback uncertain: {status:?}, readback {observed:?}"),
            ),
            HiddenOutcome::Unobserved => {
                UnhideEvidence::Possible("AXHidden fallback not acknowledged".to_owned())
            }
            other => UnhideEvidence::Failed(format!("unhide refused; fallback {other:?}")),
        };
        UnhideAttempt::Done(evidence)
    }

    /// Runs one focus request: unhide an owned-hidden application first, then
    /// the only activation path, then `AXRaise` through the issuance gate.
    pub fn execute_focus(
        &self,
        exec: &Exec<'_>,
        frames: &FrameControl,
        generation: u64,
        window: WindowInstance,
    ) {
        let mut steps = Vec::new();
        let application = window.application();
        'run: {
            let Some(actions) = exec.actions else {
                steps.push(FocusStep::Skipped("application control unavailable"));
                break 'run;
            };
            if self.is_sealed() {
                steps.push(FocusStep::Skipped("sealed"));
                break 'run;
            }
            // A restore of a parked window lands while the application is
            // still hidden: the unhide waits for its write, at most
            // `FRAME_PLAN_DEADLINE` (the write is queued before this focus).
            if self.book().restoring.contains(&application) {
                let waited = frames.wait_idle(application, FRAME_PLAN_DEADLINE, exec.cancel);
                steps.push(FocusStep::RestoreWait(waited));
            }
            let claimed = {
                let mut book = self.book();
                book.fold();
                let claimed = book.ledger.begin_unhide(application);
                if claimed {
                    book.outstanding += 1;
                }
                claimed
            };
            if claimed {
                let evidence = self.unhide_evidence(exec, application);
                steps.push(FocusStep::Unhide(evidence.clone()));
                self.report(Report::Unhide(application, evidence));
            }
            let authorization =
                actions.activation_authorization(application, Instant::now() + VISIBILITY_DEADLINE);
            let Some(id) = self.arm(Armed::Activation(authorization.clone())) else {
                steps.push(FocusStep::Skipped("sealed"));
                break 'run;
            };
            let started = Instant::now();
            let activation = actions.activate(&authorization);
            let took = started.elapsed();
            self.disarm(id);
            self.log_timing(
                application,
                "activate",
                Some((&activation, took)),
                &FallbackTiming::None,
            );
            let sent = matches!(
                activation,
                ActivationOutcome::Requested | ActivationOutcome::Uncertain(_)
            );
            steps.push(FocusStep::Activate(activation));
            if sent {
                steps.push(FocusStep::Raise(frames.raise(
                    exec.backend,
                    exec.cancel,
                    window,
                    generation,
                )));
            } else {
                steps.push(FocusStep::Skipped("activation was not sent"));
            }
        }
        let mut book = self.book();
        book.ledger.note(format!("focus {window:?}: {steps:?}"));
        if book.focus.len() == LOG_CAPACITY {
            book.focus.pop_front();
        }
        book.focus.push_back(FocusReport { window, steps });
    }

    // ---- stop side ---------------------------------------------------

    /// Restores what the runtime hid: seals, waits for the in-flight requests,
    /// folds their results, then unhides every still-owned or possibly owned
    /// exact instance with restoration-only authorizations.
    ///
    /// A replaced or terminated instance clears without touching its
    /// replacement. A failed or uncertain unhide stays in the ledger and in
    /// [`RestoreOutcome::remaining`]; a later call retries exactly those.
    /// Ambiguous records are reported and retained, never unhidden.
    #[must_use]
    pub fn restore(&self, exec: &Exec<'_>, hop: Duration) -> RestoreOutcome {
        let started = Instant::now();
        self.seal();
        match self.drain(hop, &CancellationToken::new()) {
            DrainOutcome::Drained => {}
            other => {
                let mut outcome = self.restore_outcome(0);
                outcome.blocked = Some(format!("visibility requests did not drain: {other:?}"));
                return outcome;
            }
        }
        let candidates = {
            let mut book = self.book();
            book.fold();
            book.ledger.restore_candidates()
        };
        let mut cleared = 0;
        let mut unsettled = Vec::new();
        for application in candidates {
            match self.unhide_attempt(exec, application, UnhideMode::Restore) {
                UnhideAttempt::Done(evidence) => {
                    if !matches!(evidence, UnhideEvidence::Failed(_) | UnhideEvidence::Possible(_))
                    {
                        cleared += 1;
                    }
                    self.book().ledger.restored(application, evidence);
                }
                UnhideAttempt::Unsettled(reason) => unsettled.push((application, reason)),
                UnhideAttempt::Deferred => unreachable!("a restore unhide is never deferred"),
            }
        }
        // The accepted writes are applied asynchronously by their targets, so
        // the immediate readback can lag. Re-read every pending application
        // together until one shared deadline: the total is bounded however
        // many applications are pending.
        let settle_end = (Instant::now() + RESTORE_SETTLE).min(started + hop);
        while !unsettled.is_empty() {
            if Instant::now() >= settle_end || exec.cancel.is_cancelled() {
                break;
            }
            std::thread::sleep(RESTORE_SETTLE_POLL);
            let pending = std::mem::take(&mut unsettled);
            for (application, reason) in pending {
                if Instant::now() < settle_end
                    && !exec.cancel.is_cancelled()
                    && Self::ax_read_hidden(exec, application, settle_end)
                        == stache_macos::ax::AxReading::Value(false)
                {
                    cleared += 1;
                    self.book().ledger.restored(application, UnhideEvidence::Shown);
                } else {
                    unsettled.push((application, reason));
                }
            }
        }
        for (application, reason) in unsettled {
            self.book().ledger.restored(application, UnhideEvidence::Failed(reason));
        }
        self.restore_outcome(cleared)
    }

    fn restore_outcome(&self, cleared: usize) -> RestoreOutcome {
        let owned = self.owned();
        let (ambiguous, remaining) =
            owned.into_iter().partition(|app| app.ownership == Ownership::Ambiguous);
        RestoreOutcome {
            cleared,
            remaining,
            ambiguous,
            blocked: None,
        }
    }
}
