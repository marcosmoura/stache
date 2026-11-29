//! Visibility runtime tests: the engine, runner, ledger, application backend
//! and window backend together. Fakes only: nothing is hidden, activated or
//! raised for real.

use stache_macos::applications::{ActivationOutcome, LifecycleKind};
use stache_macos::windows::{IssuedKind, NativeStatus};
use stache_macos::{FakeAppKey, FakeSend, VisibilityOperation};

use super::*;
use crate::intent::{FocusTarget, Intent};
use crate::state::AppInfo;
use crate::visibility::{ApplicationActionsSource, FocusStep, Ownership, VisibilityControl};
use crate::visibility_tests::{FixtureSource, Native};

struct V {
    rig: Rig,
    native: Arc<Native>,
    ids: Vec<ApplicationId>,
    keys: Vec<FakeAppKey>,
    vis: Arc<VisibilityControl>,
}

fn config() -> Arc<crate::config::TilingConfig> {
    Arc::new(
        serde_json::from_value(serde_json::json!({"workspaces": [{"name": "a"}, {"name": "b"}]}))
            .expect("config"),
    )
}

fn v() -> V { v_with(&["com.a", "com.b", "com.apple.finder"]) }

/// The rig over `bundles`, whose last one is Finder.
fn v_with(bundles: &[&'static str]) -> V {
    let native = Arc::new(Native::new(Duration::from_millis(500)));
    // A windowless Finder hosts the desktop, so an empty workspace is
    // reachable (not inactive).
    let finder = bundles.len() - 1;
    let source = FixtureSource::new(&native, bundles);
    let actions = source.open(&CancellationToken::new()).expect("open");
    let (ids, keys) = (source.ids(), source.keys());
    let mut rig = Rig::new("", Vec::new(), 64, 64);
    *rig.directory.apps.lock().expect("apps") = ids
        .iter()
        .enumerate()
        .map(|(n, id)| AppInfo {
            application: *id,
            pid: 100 + i32::try_from(n).unwrap_or_default(),
            bundle_id: if n == finder {
                "com.apple.finder".to_owned()
            } else {
                format!("com.fixture.{n}")
            },
            name: format!("Fixture {n}"),
        })
        .collect();
    let vis = Arc::new(VisibilityControl::new());
    let env = EffectEnv {
        backend: Arc::clone(&rig.backend) as Arc<dyn WindowBackend>,
        directory: Arc::clone(&rig.directory) as Arc<dyn crate::actor::AppDirectory>,
        ingress: Arc::clone(&rig.ingress),
        cancel: CancellationToken::new(),
        frames: Arc::clone(&rig.frames),
        visibility: Arc::clone(&vis),
        actions: Some(Arc::new(actions)),
        animation: Arc::clone(&rig.animation),
        borders: None,
    };
    let mut engine = Engine::new(
        TilingState::new(""),
        Arc::clone(&rig.ingress),
        Arc::clone(&rig.cell),
        Arc::new(InlineRunner::new(env)),
        Arc::clone(&rig.sink),
        Arc::clone(&rig.clock) as Arc<dyn crate::actor::Clock>,
    );
    engine.set_frame_control(Arc::clone(&rig.frames));
    engine.set_visibility_control(Arc::clone(&vis));
    rig.engine = engine;
    // Finder reads visible at startup: nothing is sent to it.
    rig.backend.script_hidden(stache_macos::windows::HiddenOutcome::Read(
        stache_macos::ax::AxReading::Value(false),
    ));
    rig.start();
    for id in &ids {
        rig.complete(*id);
    }
    rig.ingress
        .submit(Input::Config { revision: 1, config: config() })
        .expect("config");
    rig.pump();
    V { rig, native, ids, keys, vis }
}

impl V {
    fn window(&mut self, n: usize, serial: u64) -> WindowInstance {
        let token = WindowInstance::for_testing(
            self.rig.feed.adapter,
            self.rig.feed.epoch,
            self.ids[n],
            serial,
        );
        self.rig.created(token, "w", u32::try_from(n as u64 * 10 + serial).unwrap_or(1));
        self.rig.pump();
        token
    }

    fn authorize(&mut self) {
        self.rig.gate.publish(self.rig.feed.stamp.registry, 1);
        self.rig.ingress.submit(Input::FrameWrites(true)).expect("authorize");
        self.rig.pump();
    }

    fn intent(&mut self, intent: Intent) {
        self.rig.ingress.submit(Input::Intent(intent)).expect("intent");
        self.rig.pump();
    }

    fn lifecycle(&mut self, n: usize, kind: LifecycleKind) {
        let info = AppInfo {
            application: self.ids[n],
            pid: 100 + i32::try_from(n).unwrap_or_default(),
            bundle_id: format!("com.fixture.{n}"),
            name: format!("Fixture {n}"),
        };
        self.rig.ingress.submit(Input::Lifecycle { kind, info }).expect("lifecycle");
        self.rig.pump();
    }

    fn requests(&self) -> Vec<(FakeAppKey, VisibilityOperation)> {
        self.native.backend.visibility_requests()
    }

    fn owned(&self, n: usize) -> Option<Ownership> { self.vis.ownership(self.ids[n]) }

    /// The system reports application `n` frontmost.
    fn activated(&mut self, n: usize) {
        self.rig.ingress.submit(Input::Activated(self.ids[n])).expect("activated");
        self.rig.pump();
    }

    /// The hides, unhides and activations sent since `mark`, in send order.
    fn sends_since(&self, mark: usize) -> Vec<FakeSend> {
        self.native.backend.sends()[mark..].to_vec()
    }
}

fn hide(key: FakeAppKey) -> FakeSend { FakeSend::Visibility(key, VisibilityOperation::Hide) }

fn unhide(key: FakeAppKey) -> FakeSend { FakeSend::Visibility(key, VisibilityOperation::Unhide) }

/// A switch whose old workspace holds an application that is not frontmost
/// hides it before anything of the new workspace is shown.
#[test]
fn a_switch_hides_the_old_workspace_before_any_unhide() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    let _b1 = v.window(1, 1);
    // Finder is frontmost, so B is not.
    v.activated(2);
    let mark = v.native.backend.sends().len();
    v.intent(Intent::FocusWorkspace("a".into()));
    let sends = v.sends_since(mark);
    let hide_b = sends.iter().position(|s| *s == hide(v.keys[1])).expect("B hidden");
    let unhide_a = sends.iter().position(|s| *s == unhide(v.keys[0])).expect("A shown");
    assert!(hide_b < unhide_a, "{sends:?}");
    assert_eq!(sends[0], hide(v.keys[1]), "the hide goes first: {sends:?}");
}

/// A switch away from the frontmost application: the target is shown and
/// activated first, then the old frontmost application is hidden (so macOS
/// never picks another application to activate), then the other unhides.
#[test]
fn a_switch_hides_the_old_frontmost_app_after_the_activation_then_the_other_unhides() {
    let mut v = v_with(&["com.a", "com.b", "com.c", "com.apple.finder"]);
    let _a1 = v.window(0, 1);
    let _c1 = v.window(2, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    v.lifecycle(2, LifecycleKind::Hidden);
    let _b1 = v.window(1, 1);
    v.activated(1);
    let mark = v.native.backend.sends().len();
    v.intent(Intent::FocusWorkspace("a".into()));
    let sends = v.sends_since(mark);
    let FakeSend::Activate(target) = sends[1] else {
        panic!("the activation goes second: {sends:?}");
    };
    let other = if target == v.keys[0] {
        v.keys[2]
    } else {
        v.keys[0]
    };
    assert_eq!(sends, vec![
        unhide(target),
        FakeSend::Activate(target),
        hide(v.keys[1]),
        unhide(other),
    ]);
}

/// macOS refuses to hide the last visible regular application. Here a
/// windowless application is frontmost and Finder and A read hidden, so B and C
/// (the old workspace) are all that shows anything: B's hide still goes first,
/// and C's hide waits until A is shown.
#[test]
fn a_switch_hides_the_last_visible_app_only_after_the_new_workspace_is_shown() {
    let mut v = v_with(&["com.a", "com.b", "com.c", "com.x", "com.apple.finder"]);
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    let _b1 = v.window(1, 1);
    let _c1 = v.window(2, 1);
    // Someone else hid Finder; the windowless X is frontmost.
    let finder = AppInfo {
        application: v.ids[4],
        pid: 104,
        bundle_id: "com.apple.finder".to_owned(),
        name: "Fixture 4".to_owned(),
    };
    v.rig
        .ingress
        .submit(Input::Lifecycle {
            kind: LifecycleKind::Hidden,
            info: finder,
        })
        .expect("lifecycle");
    v.rig.pump();
    v.activated(3);
    let mark = v.native.backend.sends().len();
    v.intent(Intent::FocusWorkspace("a".into()));
    let sends = v.sends_since(mark);
    let at = |send: FakeSend| sends.iter().position(|s| *s == send);
    let hide_b = at(hide(v.keys[1])).expect("B hidden");
    let hide_c = at(hide(v.keys[2])).expect("C hidden");
    let unhide_a = at(unhide(v.keys[0])).expect("A shown");
    assert_eq!(hide_b, 0, "a hide that is not the last goes first: {sends:?}");
    assert!(
        unhide_a < hide_c,
        "the last visible app goes after a show: {sends:?}"
    );
    for send in [hide(v.keys[1]), hide(v.keys[2]), unhide(v.keys[0])] {
        let count = sends.iter().filter(|s| **s == send).count();
        assert_eq!(count, 1, "one request per application: {sends:?}");
    }
}

/// A refused public hide's `AXHidden` fallback runs after the shows of its
/// switch: the unhide and the activation are already sent while it is held.
#[test]
fn a_refused_hides_fallback_does_not_delay_the_unhides() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    let _b1 = v.window(1, 1);
    v.activated(2);
    let mark = v.native.backend.sends().len();
    v.native.backend.refuse_visibility();
    // Every public request is refused: A's unhide and then B's hide take the
    // `AXHidden` fallback, and both land.
    for hidden in [false, true] {
        v.rig.backend.script_hidden(stache_macos::windows::HiddenOutcome::Written {
            kind: IssuedKind::Applied,
            status: Ok(()),
            observed: stache_macos::ax::AxReading::Value(hidden),
        });
    }
    let held = v.rig.backend.hold_hidden_of(v.ids[1]);
    let watcher = std::thread::spawn({
        let held = Arc::clone(&held);
        let native = Arc::clone(&v.native);
        move || {
            let entered = held.wait_entered(1, Duration::from_secs(10));
            let sent = native.backend.sends();
            held.release();
            (entered, sent)
        }
    });
    v.intent(Intent::FocusWorkspace("a".into()));
    let (entered, sent) = watcher.join().expect("watcher");
    v.native.backend.allow_visibility();
    assert!(entered, "B's fallback ran");
    let sent = &sent[mark..];
    assert_eq!(sent[0], hide(v.keys[1]), "{sent:?}");
    assert!(
        sent.contains(&unhide(v.keys[0])) && sent.contains(&FakeSend::Activate(v.keys[0])),
        "the shows went out before the fallback: {sent:?}"
    );
}

/// A refused public unhide's `AXHidden` fallback is deferred like a hide's:
/// while it is held (a slow application), the switch's activation is already
/// sent, and once it reads back shown the record is released.
#[test]
fn a_refused_unhides_fallback_does_not_delay_the_activation() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    let _b1 = v.window(1, 1);
    v.activated(2);
    let mark = v.native.backend.sends().len();
    v.native.backend.refuse_visibility();
    // B's deferred hide fallback runs first, then A's unhide fallback.
    for hidden in [true, false] {
        v.rig.backend.script_hidden(stache_macos::windows::HiddenOutcome::Written {
            kind: IssuedKind::Applied,
            status: Ok(()),
            observed: stache_macos::ax::AxReading::Value(hidden),
        });
    }
    let held = v.rig.backend.hold_hidden_of(v.ids[0]);
    let watcher = std::thread::spawn({
        let held = Arc::clone(&held);
        let native = Arc::clone(&v.native);
        move || {
            let entered = held.wait_entered(1, Duration::from_secs(10));
            let sent = native.backend.sends();
            held.release();
            (entered, sent)
        }
    });
    v.intent(Intent::FocusWorkspace("a".into()));
    let (entered, sent) = watcher.join().expect("watcher");
    v.native.backend.allow_visibility();
    assert!(entered, "A's unhide fallback ran");
    let sent = &sent[mark..];
    assert!(
        sent.contains(&hide(v.keys[1]))
            && sent.contains(&unhide(v.keys[0]))
            && sent.contains(&FakeSend::Activate(v.keys[0])),
        "every public send went out before A's fallback: {sent:?}"
    );
    v.rig.pump();
    assert_eq!(v.owned(0), None, "the fallback read back shown: released");
}

#[test]
fn only_requirement_driven_hides_and_unhides_with_no_oscillation() {
    let mut v = v();
    let a1 = v.window(0, 1);
    v.authorize();
    assert!(v.requests().is_empty(), "A is on the visible workspace");
    assert!(v.rig.snap().window(a1).is_some());

    v.intent(Intent::FocusWorkspace("b".into()));
    assert_eq!(v.requests(), vec![(v.keys[0], VisibilityOperation::Hide)]);
    assert_eq!(
        v.owned(0),
        Some(Ownership::PendingIssued),
        "Requested is not a confirmation"
    );
    assert_eq!(v.rig.snap().hidden_apps.len(), 1);
    v.lifecycle(0, LifecycleKind::Hidden);
    assert_eq!(v.owned(0), Some(Ownership::Confirmed));
    assert_eq!(v.rig.snap().hidden_apps[0].ownership, Ownership::Confirmed);

    let _b1 = v.window(1, 1);
    v.intent(Intent::FocusWorkspace("a".into()));
    // The old workspace's application is hidden before the new one is shown.
    assert_eq!(v.requests(), vec![
        (v.keys[0], VisibilityOperation::Hide),
        (v.keys[1], VisibilityOperation::Hide),
        (v.keys[0], VisibilityOperation::Unhide),
    ]);
    // Nothing happens again without a requirement change.
    v.rig.pump();
    v.lifecycle(0, LifecycleKind::Unhidden);
    assert_eq!(v.owned(0), None, "our unhide was observed: released");
    assert_eq!(v.requests().len(), 3);
}

#[test]
fn an_application_shared_by_two_workspaces_is_never_hidden_and_the_conflict_is_published() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    assert_eq!(v.requests().len(), 1, "A is hidden while only a hides it");
    v.lifecycle(0, LifecycleKind::Hidden);
    let _a2 = v.window(0, 2);
    assert_eq!(
        v.requests().last(),
        Some(&(v.keys[0], VisibilityOperation::Unhide))
    );
    let snap = v.rig.snap();
    assert!(
        snap.visibility.conflicts.iter().any(|c| c.application == v.ids[0]),
        "{:?}",
        snap.visibility
    );
}

#[test]
fn a_prehidden_application_is_never_hidden_owned_or_unhidden() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.lifecycle(0, LifecycleKind::Hidden);
    v.intent(Intent::FocusWorkspace("b".into()));
    v.intent(Intent::FocusWorkspace("a".into()));
    assert!(v.requests().is_empty(), "{:?}", v.requests());
    assert_eq!(v.owned(0), None);
    assert!(v.rig.snap().hidden_apps.is_empty());
}

#[test]
fn an_external_show_relinquishes_and_the_user_is_not_fought() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    v.lifecycle(0, LifecycleKind::Unhidden);
    assert_eq!(v.owned(0), None);
    v.rig.pump();
    assert_eq!(v.requests().len(), 1, "no second hide against the user's show");
}

#[test]
fn no_hide_is_issued_after_the_seal() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.vis.seal();
    v.intent(Intent::FocusWorkspace("b".into()));
    assert!(v.requests().is_empty());
    assert!(v.rig.snap().hidden_apps.is_empty());
}

#[test]
fn a_terminated_instance_clears_its_record() {
    let mut v = v();
    let _a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    assert_eq!(v.owned(0), Some(Ownership::Confirmed));
    v.lifecycle(0, LifecycleKind::Terminated);
    assert_eq!(v.owned(0), None);
}

fn raised() -> WindowActionOutcome {
    WindowActionOutcome::Issued {
        kind: IssuedKind::Applied,
        native: NativeStatus::Action(Ok(())),
        observed: None,
    }
}

#[test]
fn focus_unhides_an_owned_application_first_then_activates_then_raises() {
    let mut v = v();
    let a1 = v.window(0, 1);
    v.authorize();
    v.intent(Intent::FocusWorkspace("b".into()));
    v.lifecycle(0, LifecycleKind::Hidden);
    v.rig.backend.script_action(raised());
    v.intent(Intent::FocusWindow(FocusTarget::Window(a1)));
    let report = v.vis.focus_reports().pop().expect("a focus ran");
    assert_eq!(report.window, a1);
    // The turn's planned unhide goes right before the focus, which then only
    // activates and raises: one unhide, never repeated.
    assert_eq!(
        report.steps[0],
        FocusStep::Activate(ActivationOutcome::Requested),
        "{report:?}"
    );
    assert!(matches!(report.steps[1], FocusStep::Raise(_)));
    assert_eq!(
        v.native.backend.sends(),
        vec![
            FakeSend::Visibility(v.keys[0], VisibilityOperation::Hide),
            FakeSend::Visibility(v.keys[0], VisibilityOperation::Unhide),
            FakeSend::Activate(v.keys[0]),
        ],
        "unhide, then activate; one unhide only"
    );
    assert_eq!(v.native.backend.exact_activation_requests(), vec![v.keys[0]]);
    assert!(
        v.rig
            .calls()
            .iter()
            .any(|c| matches!(c, FakeBackendCall::Action(w) if *w == a1)),
        "the raise went through the backend gate"
    );
}

#[test]
fn a_focus_never_claims_native_success_from_the_enqueue() {
    let mut v = v();
    let a1 = v.window(0, 1);
    v.authorize();
    v.native.backend.refuse_exact_activation();
    let before = v.rig.backend.action_count();
    v.intent(Intent::FocusWindow(FocusTarget::Window(a1)));
    let report = v.vis.focus_reports().pop().expect("a focus ran");
    assert_eq!(report.steps[0], FocusStep::Activate(ActivationOutcome::Refused));
    assert!(matches!(report.steps[1], FocusStep::Skipped(_)));
    assert_eq!(
        v.rig.backend.action_count(),
        before,
        "a refused activation never raises"
    );
}
