//! Virtual-workspace tests: per-display workspaces, assignment, intents,
//! the visibility requirement and structural reload. Pure transitions only.

use std::sync::Arc;

use stache_macos::applications::LifecycleKind;
use stache_macos::ax::{AxPoint, AxReading, AxSize, FrameRead, WriteStatus};
use stache_macos::windows::{
    IssuedKind, NativeStatus, SnapshotOrigin, SnapshotOutcome, WindowActionOutcome, WindowChange,
    WindowEventKind, WindowInstance,
};
use stache_macos::{DisplayId, DisplayLayout};

use super::*;
use crate::config::{LayoutType, TilingConfig};
use crate::geometry::Rect;
use crate::intent::{
    Cycle, FocusDirection, FocusTarget, Intent, IntentNoOp, IntentOutcome, IntentRejection,
    ResizeDimension, ScreenTarget, SwapDirection,
};
use crate::presets::{PresetNoOp, center_frame};
use crate::test_support::{Feed, app, display, info, ready, snapshot, step};
use crate::workspaces::{
    ConflictKind, ReloadError, prepare_reload, prepare_reload_from_snapshot, visibility_requirement,
};

fn two_displays() -> DisplayLayout {
    DisplayLayout::new(vec![
        display(1, true, Some(60.0), 0.0),
        display(2, false, Some(60.0), 1920.0),
    ])
}

fn cfg(value: serde_json::Value) -> Arc<TilingConfig> {
    Arc::new(serde_json::from_value(value).expect("config"))
}

/// A started, enumerated state with `config` and (optionally) two displays.
struct World {
    state: TilingState,
    feed: Feed,
    revision: u64,
}

impl World {
    fn new(config: Option<serde_json::Value>, two: bool) -> Self {
        let mut feed = Feed::new(1);
        let apps = [
            info(1, "com.editor", "Editor"),
            info(2, "com.browser", "Browser"),
            info(3, "com.term", "Terminal"),
            // A windowless Finder hosts the desktop: empty workspaces are
            // reachable (not inactive).
            info(9, "com.apple.finder", "Finder"),
        ];
        let state = ready("com.stache.app", &apps, &mut feed);
        let mut world = Self { state, feed, revision: 0 };
        if two {
            world.send(Input::Displays(Arc::new(two_displays())));
        }
        if let Some(value) = config {
            world.reload(value);
        }
        world
    }

    fn send(&mut self, input: Input) -> Vec<Effect> {
        let state = std::mem::replace(&mut self.state, TilingState::new(""));
        let (next, effects) = step(state, input);
        self.state = next;
        effects
    }

    fn reload(&mut self, value: serde_json::Value) -> Vec<Effect> {
        self.revision += 1;
        self.send(Input::Config {
            revision: self.revision,
            config: cfg(value),
        })
    }

    fn enable(&mut self) -> Vec<Effect> { self.send(Input::FrameWrites(true)) }

    /// Adds a window of application `n` with a frame at `x` (display 2 starts at 1920).
    fn add(&mut self, n: u64, serial: u64, title: &str, x: f64) -> WindowInstance {
        self.add_with(n, serial, title, x, SnapshotOrigin::Created)
    }

    fn add_with(
        &mut self,
        n: u64,
        serial: u64,
        title: &str,
        x: f64,
        origin: SnapshotOrigin,
    ) -> WindowInstance {
        let token = self.feed.token(n, serial);
        let mut snap = snapshot(token, title, u32::try_from(n * 100 + serial).unwrap_or(1));
        snap.frame = frame_read(x + 10.0, 10.0, 800.0, 600.0);
        let input = self.feed.input(WindowEventKind::Snapshot { snapshot: snap, origin });
        self.send(input);
        token
    }

    fn focus(&mut self, token: WindowInstance) {
        let input = self.feed.change(token, WindowChange::Focused);
        self.send(input);
    }

    fn intent(&mut self, intent: Intent) -> Vec<Effect> { self.send(Input::Intent(intent)) }

    fn outcome(&self) -> IntentOutcome {
        self.state.last_intent().expect("an intent ran").outcome.clone()
    }

    fn ws(&self, name: &str) -> &WorkspaceState {
        self.state
            .workspaces
            .iter()
            .find(|w| w.name == name)
            .unwrap_or_else(|| panic!("workspace {name}"))
    }

    fn order(&self, name: &str) -> Vec<WindowInstance> { self.ws(name).order.clone() }

    fn requirement(&self) -> crate::workspaces::VisibilityRequirement {
        visibility_requirement(&self.state)
    }

    /// The current usable area of display `id`.
    fn area(&mut self, id: u32) -> Rect {
        frames::display_area(&mut self.state, DisplayId::new(id)).expect("area").0
    }

    /// A snapshot completion that changes `token`'s title.
    fn retitle(&mut self, token: WindowInstance, title: &str) {
        let stamp = self.feed.stamp;
        let mut snap = snapshot(token, title, 1);
        snap.frame = frame_read(10.0, 10.0, 800.0, 600.0);
        self.send(Input::Completion {
            stamp,
            result: CompletionResult::Snapshot(token, SnapshotOutcome::Snapshot(Box::new(snap))),
        });
    }

    fn ack(&mut self, window: WindowInstance, plan: u64, target: Rect) -> Vec<Effect> {
        let stamp = self.feed.stamp;
        let revision = self.state.config_revision;
        self.send(Input::Completion {
            stamp,
            result: CompletionResult::Frame {
                window,
                plan_sequence: plan,
                revision,
                outcome: WindowActionOutcome::Issued {
                    kind: IssuedKind::Applied,
                    native: NativeStatus::Frame {
                        position: WriteStatus::Written,
                        size: WriteStatus::Written,
                    },
                    observed: Some(frame_read(target.x, target.y, target.width, target.height)),
                },
            },
        })
    }
}

const fn frame_read(x: f64, y: f64, w: f64, h: f64) -> FrameRead {
    FrameRead {
        position: AxReading::Value(AxPoint { x, y }),
        size: AxReading::Value(AxSize { width: w, height: h }),
    }
}

fn writes(effects: &[Effect]) -> Vec<(WindowInstance, u64, Rect)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::WriteFrame {
                window, plan_sequence, target, ..
            } => Some((*window, *plan_sequence, *target)),
            _ => None,
        })
        .collect()
}

fn focuses(effects: &[Effect]) -> Vec<WindowInstance> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Focus { window, .. } => Some(*window),
            _ => None,
        })
        .collect()
}

fn d(id: u32) -> DisplayId { DisplayId::new(id) }

// ================================================================ TI-06-01

#[test]
fn empty_config_gives_one_default_workspace_per_display() {
    for config in [None, Some(serde_json::json!({}))] {
        let world = World::new(config, true);
        let names: Vec<_> = world.state.workspaces.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["workspace-1", "workspace-2"]);
        assert_eq!(world.ws("workspace-1").screen, d(1));
        assert_eq!(world.ws("workspace-2").screen, d(2));
        assert!(world.state.workspaces.iter().all(|w| w.visible));
        assert_eq!(world.state.workspaces.iter().filter(|w| w.focused).count(), 1);
        assert!(
            world.ws("workspace-1").focused,
            "the main display holds the focus"
        );
    }
}

#[test]
fn configured_assignments_match_main_primary_secondary_and_display_name() {
    let world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "a", "screen": "main"},
            {"name": "b", "screen": "primary"},
            {"name": "c", "screen": "secondary"},
            {"name": "d", "screen": "Display 2"},
            {"name": "e", "screen": "no such display"},
        ]})),
        true,
    );
    assert_eq!(world.ws("a").screen, d(1));
    assert_eq!(world.ws("b").screen, d(1));
    assert_eq!(world.ws("c").screen, d(2));
    assert_eq!(world.ws("d").screen, d(2));
    // An unknown display falls back to main and is remembered as displaced.
    assert_eq!(world.ws("e").screen, d(1));
    assert!(world.ws("e").displaced && !world.ws("a").displaced);
    // One visible workspace per display, one focused workspace overall.
    for display in [d(1), d(2)] {
        let on: Vec<_> = world.state.workspaces.iter().filter(|w| w.screen == display).collect();
        assert_eq!(on.iter().filter(|w| w.visible).count(), 1);
    }
    assert_eq!(world.state.workspaces.iter().filter(|w| w.focused).count(), 1);
}

#[test]
fn a_missing_display_falls_back_to_main_and_the_workspace_returns() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "m", "screen": "main"},
            {"name": "s", "screen": "secondary"},
        ]})),
        true,
    );
    let on_secondary = world.add(1, 1, "w", 1920.0);
    assert_eq!(world.order("s"), vec![on_secondary]);

    world.send(Input::Displays(Arc::new(crate::test_support::one_display())));
    assert_eq!(world.ws("s").screen, d(1));
    assert!(world.ws("s").displaced);
    assert_eq!(world.order("s"), vec![on_secondary], "membership is stable");
    for ws in &world.state.workspaces {
        assert_eq!(
            world
                .state
                .workspaces
                .iter()
                .filter(|o| o.screen == ws.screen && o.visible)
                .count(),
            1
        );
    }

    world.send(Input::Displays(Arc::new(two_displays())));
    assert_eq!(world.ws("s").screen, d(2), "returns when the display returns");
    assert!(!world.ws("s").displaced);
    assert_eq!(world.order("s"), vec![on_secondary]);
}

#[test]
fn a_user_relocated_workspace_is_not_pulled_back_by_a_later_display_event() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "m", "screen": "main"},
            {"name": "s", "screen": "secondary"},
        ]})),
        true,
    );
    world.intent(Intent::FocusWorkspace("s".into()));
    world.intent(Intent::SendWorkspaceToScreen(ScreenTarget::Main));
    assert_eq!(world.outcome(), IntentOutcome::Applied);
    assert_eq!(world.ws("s").screen, d(1));
    assert!(world.ws("s").visible && world.ws("s").focused);
    assert!(
        !world.ws("m").visible,
        "the target display shows exactly one workspace"
    );
    // The vacated display keeps a visible workspace (a generated default).
    assert_eq!(
        world.state.workspaces.iter().filter(|w| w.screen == d(2) && w.visible).count(),
        1
    );
    world.send(Input::Displays(Arc::new(two_displays())));
    assert_eq!(world.ws("s").screen, d(1));
}

#[test]
fn no_displays_means_no_frame_effects_and_an_explicit_incomplete_topology() {
    // Never any display.
    let mut feed = Feed::new(1);
    let state = TilingState::new("");
    let (state, _) = step(state, Input::Start(feed.stamp));
    let (state, _) = step(state, Input::Applications {
        stamp: feed.stamp,
        apps: vec![info(1, "com.editor", "Editor")],
    });
    let (state, effects) = step(state, Input::FrameWrites(true));
    assert!(writes(&effects).is_empty() && !state.snapshot().no_screens);
    assert_ne!(state.phase(), Phase::Complete);
    let token = feed.token(1, 1);
    let (state, _) = step(state, feed.created(token, "w", 1));
    assert_eq!(
        state.windows[&token].desired.workspace, None,
        "no guessed display"
    );

    // Displays that go away: workspaces stay, nothing is written, never Complete.
    let mut world = World::new(None, false);
    world.add(1, 1, "w", 0.0);
    world.enable();
    world.send(Input::Displays(Arc::new(DisplayLayout::new(Vec::new()))));
    let snapshot = world.state.snapshot();
    assert!(snapshot.no_screens);
    assert_eq!(snapshot.phase, Phase::Incomplete);
    assert!(!snapshot.actions_allowed);
    let effects = world.send(Input::Relayout);
    assert!(writes(&effects).is_empty());
}

#[test]
fn focus_history_remembers_workspaces_and_each_workspaces_window() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "a"}, {"name": "b"}, {"name": "c"}]})),
        false,
    );
    world.enable();
    let w1 = world.add(1, 1, "one", 0.0);
    world.focus(w1);
    let a = world.ws("a").id;
    let effects = world.intent(Intent::FocusWorkspace("b".into()));
    assert_eq!(world.state.snapshot().workspace_history.last(), Some(&a));
    assert!(world.ws("b").visible && world.ws("b").focused && !world.ws("a").visible);
    assert!(
        focuses(&effects).is_empty(),
        "an empty workspace focuses nothing"
    );
    let w2 = world.add(2, 1, "two", 0.0);
    assert_eq!(
        world.order("b"),
        vec![w2],
        "new windows join the focused workspace"
    );
    world.focus(w2);
    let effects = world.intent(Intent::FocusWorkspace("a".into()));
    assert_eq!(
        world.state.focus.window,
        Some(w1),
        "a workspace remembers its focused window"
    );
    assert_eq!(focuses(&effects), vec![w1]);
    assert_eq!(
        world.state.snapshot().workspace_history.last(),
        Some(&world.ws("b").id)
    );
    // Switching to the current workspace changes nothing.
    world.intent(Intent::FocusWorkspace("a".into()));
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::Unchanged));
    world.intent(Intent::FocusWorkspace("missing".into()));
    assert_eq!(
        world.outcome(),
        IntentOutcome::Rejected(IntentRejection::UnknownWorkspace)
    );
    world.intent(Intent::CycleWorkspace(Cycle::Previous));
    assert!(world.ws("c").focused, "cycling wraps backwards");
    world.intent(Intent::CycleWorkspace(Cycle::Next));
    assert!(world.ws("a").focused);
}

#[test]
fn focus_without_authority_is_recorded_but_emits_no_effect() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "a"}, {"name": "b"}]})),
        false,
    );
    let w = world.add(1, 1, "w", 0.0);
    world.intent(Intent::FocusWorkspace("b".into()));
    let effects = world.intent(Intent::FocusWorkspace("a".into()));
    assert_eq!(world.state.focus.window, Some(w));
    assert!(focuses(&effects).is_empty());
    assert!(world.state.diagnostics.focus_unauthorized >= 1);
}

// ------------------------------------------------------------- assignment

#[test]
fn assignment_prefers_rules_then_the_windows_display_then_that_displays_default() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "main-a", "screen": "main"},
            {"name": "main-b", "screen": "main"},
            {"name": "side-a", "screen": "secondary"},
            {"name": "docs", "screen": "main", "rules": [{"title": "docs"}]},
        ]})),
        true,
    );
    // The focused workspace is on the main display.
    let on_side = world.add(2, 1, "plain", 1920.0);
    assert_eq!(
        world.order("side-a"),
        vec![on_side],
        "the window's own display wins"
    );
    let on_main = world.add(2, 2, "plain", 0.0);
    assert_eq!(world.order("main-a"), vec![on_main]);
    let rule = world.add(2, 3, "My docs", 1920.0);
    assert_eq!(world.order("docs"), vec![rule], "a rule outranks the display");
    // The visible workspace of the display, not the first one, when it is not focused.
    world.intent(Intent::FocusWorkspace("main-b".into()));
    let again = world.add(2, 4, "plain", 0.0);
    assert_eq!(world.order("main-b"), vec![again]);
}

#[test]
fn a_title_change_updates_metadata_and_never_moves_a_user_managed_window() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "home"}, {"name": "elsewhere"},
            {"name": "docs", "rules": [{"title": "docs"}]},
        ]})),
        false,
    );
    let w = world.add(1, 1, "plain", 0.0);
    assert_eq!(world.order("home"), vec![w]);
    world.focus(w);
    world.intent(Intent::SendWindowToWorkspace {
        window: None,
        workspace: "elsewhere".into(),
    });
    assert_eq!(world.order("elsewhere"), vec![w]);
    for title in ["docs", "more docs", "docs"] {
        world.retitle(w, title);
    }
    assert_eq!(world.state.windows[&w].observed.title, "docs");
    assert_eq!(
        world.order("elsewhere"),
        vec![w],
        "rules are creation/adoption assignment"
    );
    assert!(world.order("docs").is_empty());
}

#[test]
fn non_grid_inserts_after_the_focused_window_in_the_assigned_workspace() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "main"},
            {"name": "docs", "rules": [{"title": "docs"}]},
        ]})),
        false,
    );
    let (a, b) = (world.add(1, 1, "a", 0.0), world.add(1, 2, "b", 0.0));
    world.focus(a);
    let c = world.add(1, 3, "c", 0.0);
    assert_eq!(world.order("main"), vec![a, c, b]);
    // Another workspace's focus is no anchor: append there.
    let d1 = world.add(1, 4, "docs one", 0.0);
    let d2 = world.add(1, 5, "docs two", 0.0);
    assert_eq!(world.order("docs"), vec![d1, d2]);
}

fn grid_world(count: u64) -> (World, Vec<WindowInstance>) {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "g", "layout": "grid"}]})),
        false,
    );
    let tokens: Vec<_> = (1..=count).map(|n| world.add(1, n, "w", 0.0)).collect();
    world.enable();
    (world, tokens)
}

#[test]
fn grid_appends_overflow_promotes_in_order_and_focus_never_displaces_a_tile() {
    let (mut world, w) = grid_world(11);
    assert_eq!(world.order("g"), w, "Grid appends the eleventh window");
    for tile in &w[..10] {
        assert!(world.state.frames.desired.contains_key(tile));
    }
    assert!(!world.state.frames.desired.contains_key(&w[10]));
    // Focusing the overflow window displaces nobody.
    world.focus(w[10]);
    assert!(!world.state.frames.desired.contains_key(&w[10]));
    assert!(world.state.frames.desired.contains_key(&w[0]));
    // A tile leaving promotes the earliest extra.
    let destroyed = world.feed.change(w[3], WindowChange::Destroyed);
    world.send(destroyed);
    assert!(world.state.frames.desired.contains_key(&w[10]), "promoted");
    assert_eq!(world.state.frames.desired.len(), 10);
}

#[test]
fn an_explicit_swap_may_promote_in_a_grid_but_focus_cannot() {
    let (mut world, w) = grid_world(11);
    world.focus(w[9]);
    world.intent(Intent::SwapWindow(SwapDirection::Next));
    assert_eq!(world.outcome(), IntentOutcome::Applied);
    assert_eq!(world.order("g")[9], w[10]);
    assert_eq!(world.order("g")[10], w[9]);
    assert!(world.state.frames.desired.contains_key(&w[10]));
    assert!(!world.state.frames.desired.contains_key(&w[9]));
    assert_eq!(
        world.state.focus.window,
        Some(w[9]),
        "focus stays on the swapped window"
    );
}

#[test]
fn grid_overflow_never_gets_automatic_centering_or_a_preset() {
    let mut world = World::new(
        Some(serde_json::json!({
            "workspaces": [{"name": "g", "layout": "grid"}],
            "floating": {"presets": [{"name": "half", "width": "50%", "height": "50%"}]}
        })),
        false,
    );
    let tokens: Vec<_> = (1..=11).map(|n| world.add(1, n, "w", 0.0)).collect();
    let effects = world.enable();
    let overflow = tokens[10];
    assert!(writes(&effects).iter().all(|(token, _, _)| *token != overflow));
    assert!(
        world.state.frames.pinned.is_empty(),
        "no automatic centering for overflow"
    );
    world.focus(overflow);
    world.intent(Intent::Preset("half".into()));
    assert_eq!(
        world.outcome(),
        IntentOutcome::NoOp(IntentNoOp::Preset(PresetNoOp::NotFloatingLayout))
    );
    assert!(world.state.frames.pinned.is_empty());
    assert!(
        !world.state.windows[&overflow].desired.floating,
        "overflow is not user floating"
    );
}

// ------------------------------------------------------------ focus / swap

#[test]
fn the_intent_grammar_is_case_insensitive_for_focus_and_exact_for_swap() {
    assert_eq!(FocusDirection::parse("PREV"), Some(FocusDirection::Previous));
    assert_eq!(FocusDirection::parse("Previous"), Some(FocusDirection::Previous));
    assert_eq!(FocusDirection::parse("Up"), Some(FocusDirection::Up));
    assert_eq!(FocusDirection::parse("sideways"), None);
    for token in ["up", "down", "left", "right", "next", "previous"] {
        assert!(SwapDirection::parse(token).is_some());
    }
    for token in ["prev", "Up", "NEXT", "", "previous "] {
        assert_eq!(SwapDirection::parse(token), None, "{token}");
    }
    assert_eq!(ScreenTarget::parse("Primary"), ScreenTarget::Main);
    assert_eq!(ScreenTarget::parse("secondary"), ScreenTarget::Secondary);
}

fn row(world: &mut World) -> [WindowInstance; 3] {
    let a = world.add(1, 1, "a", 0.0);
    let b = world.add(1, 2, "b", 900.0);
    let c = world.add(1, 3, "c", 1000.0);
    // Insert-after-focus would reorder: focus the last so each appends.
    world.focus(a);
    world.focus(b);
    world.focus(c);
    [a, b, c]
}

#[test]
fn focus_by_direction_cycle_and_exact_token() {
    let mut world = World::new(None, false);
    world.enable();
    let [a, b, c] = row(&mut world);
    assert_eq!(world.order("workspace-1"), vec![a, b, c]);
    world.focus(a);
    let effects = world.intent(Intent::FocusWindow(FocusTarget::Direction(
        FocusDirection::Right,
    )));
    assert_eq!(world.state.focus.window, Some(b));
    assert_eq!(focuses(&effects), vec![b]);
    world.intent(Intent::FocusWindow(FocusTarget::Direction(FocusDirection::Left)));
    assert_eq!(world.state.focus.window, Some(a));
    world.intent(Intent::FocusWindow(FocusTarget::Direction(
        FocusDirection::Previous,
    )));
    assert_eq!(world.state.focus.window, Some(c), "previous wraps");
    world.intent(Intent::FocusWindow(FocusTarget::Direction(FocusDirection::Next)));
    assert_eq!(world.state.focus.window, Some(a), "next wraps");
    world.intent(Intent::FocusWindow(FocusTarget::Direction(FocusDirection::Up)));
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::NoCandidate));
    let effects = world.intent(Intent::FocusWindow(FocusTarget::Window(c)));
    assert_eq!((world.state.focus.window, focuses(&effects)), (Some(c), vec![c]));
    world.intent(Intent::FocusWindow(FocusTarget::Window(c)));
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::Unchanged));
    let stranger = world.feed.token(9, 9);
    world.intent(Intent::FocusWindow(FocusTarget::Window(stranger)));
    assert_eq!(
        world.outcome(),
        IntentOutcome::Rejected(IntentRejection::UnknownWindow)
    );
}

#[test]
fn focusing_a_window_on_a_hidden_workspace_shows_that_workspace() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "a"}, {"name": "b"}]})),
        false,
    );
    let w1 = world.add(1, 1, "one", 0.0);
    world.intent(Intent::FocusWorkspace("b".into()));
    let w2 = world.add(2, 1, "two", 0.0);
    world.intent(Intent::FocusWorkspace("a".into()));
    assert!(!world.ws("b").visible);
    world.intent(Intent::FocusWindow(FocusTarget::Window(w2)));
    assert!(world.ws("b").visible && world.ws("b").focused && !world.ws("a").visible);
    assert_eq!(world.state.focus.window, Some(w2));
    let _ = w1;
}

#[test]
fn swap_exchanges_order_in_all_six_directions_and_keeps_focus() {
    let mut world = World::new(None, false);
    let [a, b, c] = row(&mut world);
    world.focus(a);
    world.intent(Intent::SwapWindow(SwapDirection::Next));
    assert_eq!(world.order("workspace-1"), vec![b, a, c]);
    assert_eq!(world.state.focus.window, Some(a));
    world.intent(Intent::SwapWindow(SwapDirection::Previous));
    assert_eq!(world.order("workspace-1"), vec![a, b, c]);
    world.intent(Intent::SwapWindow(SwapDirection::Right));
    assert_eq!(world.order("workspace-1"), vec![b, a, c]);
    // Spatial swaps follow the observed frames: `b` sits to the right of `a`.
    world.focus(b);
    world.intent(Intent::SwapWindow(SwapDirection::Left));
    assert_eq!(world.order("workspace-1"), vec![a, b, c]);
    world.intent(Intent::SwapWindow(SwapDirection::Up));
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::NoCandidate));
    world.intent(Intent::SwapWindow(SwapDirection::Down));
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::NoCandidate));
}

/// Legacy (`find_window_in_direction`): a spatial swap or focus with no window
/// in that direction does nothing (never wraps, never picks the other side);
/// next/previous wrap. Same for every layout, two and three windows.
#[test]
fn swap_and_focus_by_direction_at_the_edges_follow_legacy() {
    for layout in ["dwindle", "grid", "master"] {
        for count in [2_usize, 3] {
            let mut world = World::new(
                Some(serde_json::json!({"workspaces": [{"name": "w", "layout": layout}]})),
                false,
            );
            let xs = [0.0, 900.0, 1800.0];
            let tokens: Vec<WindowInstance> =
                (0..count).map(|i| world.add(1, i as u64 + 1, "w", xs[i])).collect();
            for token in &tokens {
                world.focus(*token);
            }
            let order = world.order("w");
            assert_eq!(order, tokens, "{layout} {count}");
            let (first, last) = (tokens[0], tokens[count - 1]);
            let noop = IntentOutcome::NoOp(IntentNoOp::NoCandidate);
            // Leftmost: left does nothing, for swap and for focus.
            world.focus(first);
            world.intent(Intent::SwapWindow(SwapDirection::Left));
            assert_eq!(
                (world.outcome(), world.order("w")),
                (noop.clone(), order.clone())
            );
            world.intent(Intent::FocusWindow(FocusTarget::Direction(FocusDirection::Left)));
            assert_eq!(
                (world.outcome(), world.state.focus.window),
                (noop.clone(), Some(first))
            );
            // Rightmost: right does nothing.
            world.focus(last);
            world.intent(Intent::SwapWindow(SwapDirection::Right));
            assert_eq!(
                (world.outcome(), world.order("w")),
                (noop.clone(), order.clone())
            );
            world.intent(Intent::FocusWindow(FocusTarget::Direction(
                FocusDirection::Right,
            )));
            assert_eq!(
                (world.outcome(), world.state.focus.window),
                (noop.clone(), Some(last))
            );
            // Up and down: nothing above or below a row.
            for direction in [SwapDirection::Up, SwapDirection::Down] {
                world.intent(Intent::SwapWindow(direction));
                assert_eq!(
                    (world.outcome(), world.order("w")),
                    (noop.clone(), order.clone())
                );
            }
            // Focus cycling wraps both ways.
            world.focus(first);
            world.intent(Intent::FocusWindow(FocusTarget::Direction(
                FocusDirection::Previous,
            )));
            assert_eq!(world.state.focus.window, Some(last));
            world.intent(Intent::FocusWindow(FocusTarget::Direction(FocusDirection::Next)));
            assert_eq!(world.state.focus.window, Some(first));
            // Next and previous wrap, and swap with the wrapped window.
            world.focus(last);
            world.intent(Intent::SwapWindow(SwapDirection::Next));
            let mut wrapped = order.clone();
            wrapped.swap(0, count - 1);
            assert_eq!(world.order("w"), wrapped, "{layout} {count} next wraps");
            world.intent(Intent::SwapWindow(SwapDirection::Previous));
            assert_eq!(world.order("w"), order, "{layout} {count} previous wraps back");
            world.focus(first);
            world.intent(Intent::SwapWindow(SwapDirection::Previous));
            let mut wrapped = order;
            wrapped.swap(0, count - 1);
            assert_eq!(world.order("w"), wrapped, "{layout} {count} previous wraps");
        }
    }
}

/// A creation held back as unsettled is adopted by the next listing; the window
/// that took the focus meanwhile still gets it (its focus notification came
/// first and named an untracked window, then the listing adopted it).
#[test]
fn a_window_adopted_by_a_later_listing_takes_the_focus_it_was_given() {
    let mut world = World::new(None, false);
    world.enable();
    let a = world.add(1, 1, "a", 0.0);
    world.focus(a);
    world.send(Input::Activated(a.application()));
    // The focus notification names a window not tracked yet.
    let b = world.feed.token(1, 2);
    world.focus(b);
    assert_eq!(world.state.focus.window, Some(a), "never a guess");
    // The listing that follows adopts it.
    world.add_with(1, 2, "b", 900.0, SnapshotOrigin::Enumeration);
    assert_eq!(world.state.focus.window, Some(b));
}

/// With no notification at all, adopting a window of the frontmost application
/// asks for its real focused window (identity, bounded to one read per turn).
#[test]
fn adopting_a_window_of_the_frontmost_app_reads_its_focused_window() {
    let mut world = World::new(None, false);
    world.enable();
    let a = world.add(1, 1, "a", 0.0);
    world.focus(a);
    world.send(Input::Activated(a.application()));
    let token = world.feed.token(1, 2);
    let mut snap = snapshot(token, "b", 102);
    snap.frame = frame_read(910.0, 10.0, 800.0, 600.0);
    let input = world.feed.input(WindowEventKind::Snapshot {
        snapshot: snap,
        origin: SnapshotOrigin::Created,
    });
    let effects = world.send(input);
    let reads = effects.iter().filter(|e| matches!(e, Effect::ReadFocus { .. })).count();
    assert_eq!(reads, 1, "{effects:?}");
    assert_eq!(
        world.state.focus.window,
        Some(a),
        "the read decides, not a guess"
    );
}

// -------------------------------------------------------- floating / preset

fn presets() -> serde_json::Value {
    serde_json::json!([{"name": "Half", "width": "50%", "height": "50%", "center": true}])
}

#[test]
fn center_places_a_newly_floating_window_once_on_its_own_display() {
    let mut world = World::new(
        Some(
            serde_json::json!({"workspaces": [{"name": "f", "layout": "floating", "screen": "main"}]}),
        ),
        false,
    );
    world.enable();
    let usable = world.area(1);
    let observed = Rect::new(10.0, 10.0, 800.0, 600.0);
    let want = center_frame(&observed, &usable).expect("center");
    let before = world.feed.token(1, 1);
    let effects = world.add_effects(before);
    let [(window, plan, target)] = writes(&effects)[..] else {
        panic!("one centering write, got {:?}", writes(&effects));
    };
    assert_eq!((window, target), (before, want));
    // The window's acknowledgement spends the pin; nothing re-centers later.
    world.ack(window, plan, want);
    for effect_run in 0..3 {
        let input = world.feed.change(window, WindowChange::Focused);
        assert!(writes(&world.send(input)).is_empty(), "focus {effect_run}");
        world.retitle(window, "renamed");
    }
    assert!(world.state.frames.pinned.is_empty());
    let effects = world.reload(serde_json::json!({
        "workspaces": [{"name": "f", "layout": "floating", "screen": "main"}], "gaps": {"inner": 1}
    }));
    assert!(writes(&effects).is_empty(), "reload never re-centers");
}

impl World {
    /// Adds a created window and returns the effects of its creation turn.
    fn add_effects(&mut self, token: WindowInstance) -> Vec<Effect> {
        let mut snap = snapshot(token, "w", 101);
        snap.frame = frame_read(10.0, 10.0, 800.0, 600.0);
        let input = self.feed.input(WindowEventKind::Snapshot {
            snapshot: snap,
            origin: SnapshotOrigin::Created,
        });
        self.send(input)
    }
}

#[test]
fn default_position_keeps_the_application_frame_and_adoption_never_centers() {
    let mut world = World::new(
        Some(serde_json::json!({
            "workspaces": [{"name": "f", "layout": "floating"}],
            "floating": {"default_position": "default"}
        })),
        false,
    );
    world.enable();
    world.add(1, 1, "w", 0.0);
    assert!(world.state.frames.pinned.is_empty());

    let mut centered = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "f", "layout": "floating"}]})),
        false,
    );
    centered.enable();
    // An enumerated (pre-existing) window is adopted, not new.
    centered.add_with(1, 1, "w", 0.0, SnapshotOrigin::Enumeration);
    assert!(centered.state.frames.pinned.is_empty());
}

#[test]
fn toggling_floating_centers_once_per_toggle_and_tiled_windows_are_untouched() {
    let mut world = World::new(Some(serde_json::json!({})), false);
    world.enable();
    let w = world.add(1, 1, "w", 0.0);
    world.focus(w);
    assert!(
        world.state.frames.pinned.is_empty(),
        "tiled windows are not centered"
    );
    let usable = world.area(1);
    let want = center_frame(&Rect::new(10.0, 10.0, 800.0, 600.0), &usable).expect("center");
    let effects = world.intent(Intent::ToggleFloating);
    assert!(world.state.windows[&w].desired.floating);
    assert_eq!(writes(&effects).iter().map(|x| x.2).collect::<Vec<_>>(), vec![
        want
    ]);
    // Floating windows are never re-planned by layout.
    let (_, plan, target) = writes(&effects)[0];
    world.ack(w, plan, target);
    let effects = world.intent(Intent::Balance);
    assert!(writes(&effects).iter().all(|x| x.0 != w));
    // Un-floating and floating again is a new explicit event.
    world.intent(Intent::ToggleFloating);
    assert!(!world.state.windows[&w].desired.floating);
    assert!(!world.state.windows[&w].desired.positioned);
}

fn preset_world(layout: &str) -> World {
    World::new(
        Some(serde_json::json!({
            "workspaces": [{"name": "w", "layout": layout}],
            "floating": {"presets": presets(), "default_position": "center"}
        })),
        false,
    )
}

#[test]
fn an_explicit_preset_in_a_floating_workspace_outranks_default_centering() {
    let mut world = preset_world("floating");
    world.enable();
    let w = world.feed.token(1, 1);
    let effects = world.add_effects(w);
    let center = writes(&effects)[0].2;
    world.focus(w);
    let effects = world.intent(Intent::Preset("half".into()));
    assert_eq!(
        world.outcome(),
        IntentOutcome::Applied,
        "preset names are case-insensitive"
    );
    let target = writes(&effects).last().expect("preset write").2;
    assert_ne!(target, center);
    let usable = world.area(1);
    assert!((target.width - usable.width / 2.0).abs() < 1.0);
    assert!((target.height - usable.height / 2.0).abs() < 1.0);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::CancelFrame { window } if *window == w))
    );
    assert!(world.state.windows[&w].desired.positioned);
}

#[test]
fn a_preset_outside_a_floating_workspace_is_a_silent_admitted_no_op() {
    let mut world = preset_world("dwindle");
    world.enable();
    let w = world.add(1, 1, "w", 0.0);
    world.focus(w);
    let writes_before = world.state.diagnostics.frame_attempts;
    for floating_first in [false, true] {
        if floating_first {
            // An individually floating window in a tiled workspace is still a no-op.
            world.intent(Intent::ToggleFloating);
            assert!(world.state.windows[&w].desired.floating);
        }
        let effects = world.intent(Intent::Preset("half".into()));
        assert_eq!(
            world.outcome(),
            IntentOutcome::NoOp(IntentNoOp::Preset(PresetNoOp::NotFloatingLayout))
        );
        assert!(writes(&effects).is_empty(), "no Applied frame is invented");
        assert!(effects.iter().all(|e| !matches!(e, Effect::CancelFrame { .. })));
    }
    // The toggle's own centering is the only attempt made.
    assert!(world.state.diagnostics.frame_attempts <= writes_before + 1);
    assert_eq!(world.state.diagnostics.frames_applied, 0);
    world.intent(Intent::Preset("unknown".into()));
    assert_eq!(
        world.outcome(),
        IntentOutcome::NoOp(IntentNoOp::Preset(PresetNoOp::UnknownPreset))
    );
}

#[test]
fn preset_on_open_is_inert() {
    let mut world = World::new(
        Some(serde_json::json!({
            "workspaces": [{"name": "w", "layout": "floating", "preset_on_open": "half"}],
            "floating": {"presets": presets(), "default_position": "default"}
        })),
        false,
    );
    world.enable();
    let effects = world.add(1, 1, "w", 0.0);
    let _ = effects;
    assert!(world.state.frames.pinned.is_empty(), "no automatic preset");
    assert_eq!(world.state.diagnostics.frame_attempts, 0);
}

// ----------------------------------------------------------- layout commands

#[test]
fn layout_commands_manage_ratios_and_balance() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "w", "layout": "dwindle"}]})),
        false,
    );
    let a = world.add(1, 1, "a", 0.0);
    let _b = world.add(1, 2, "b", 0.0);
    world.focus(a);
    world.intent(Intent::Resize {
        dimension: ResizeDimension::Width,
        amount: 100,
    });
    assert_eq!(world.outcome(), IntentOutcome::Applied);
    let ratios = world.ws("w").ratios.split_ratios.clone();
    assert_eq!(ratios.len(), 1);
    assert!(ratios[0] > 0.5);
    world.intent(Intent::Resize {
        dimension: ResizeDimension::Height,
        amount: 100,
    });
    assert_eq!(
        world.outcome(),
        IntentOutcome::NoOp(IntentNoOp::LayoutIgnoresCommand)
    );
    world.intent(Intent::Resize {
        dimension: ResizeDimension::Width,
        amount: 0,
    });
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::Unchanged));
    // Re-selecting the layout keeps ratios; switching clears them.
    world.intent(Intent::SetLayout(LayoutType::Dwindle));
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::Unchanged));
    assert_eq!(world.ws("w").ratios.split_ratios, ratios);
    world.intent(Intent::Balance);
    assert_eq!(world.outcome(), IntentOutcome::Applied);
    assert!(world.ws("w").ratios.split_ratios.is_empty());
    world.intent(Intent::Balance);
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::Unchanged));
    world.intent(Intent::SetLayout(LayoutType::Master));
    assert!(world.ws("w").layout_overridden);
    world.intent(Intent::Resize {
        dimension: ResizeDimension::Width,
        amount: 50,
    });
    assert!(world.ws("w").ratios.master_ratio.is_some_and(|r| r > 0.6));
    world.intent(Intent::SetLayout(LayoutType::Dwindle));
    assert!(!world.ws("w").layout_overridden, "back at the configured layout");
    assert!(world.ws("w").ratios.master_ratio.is_none());
    world.intent(Intent::CycleLayout);
    assert_eq!(world.ws("w").layout, LayoutType::Monocle);
}

#[test]
fn resize_drives_the_planned_ratios_of_the_visible_layout() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "w", "layout": "dwindle"}]})),
        false,
    );
    let a = world.add(1, 1, "a", 0.0);
    let b = world.add(1, 2, "b", 0.0);
    world.enable();
    let before = world.state.frames.desired[&a].width;
    world.focus(a);
    world.intent(Intent::Resize {
        dimension: ResizeDimension::Width,
        amount: 200,
    });
    let after = world.state.frames.desired[&a].width;
    assert!(after > before, "{before} -> {after}");
    assert!(world.state.frames.desired[&b].width < before);
}

// ----------------------------------------------------------------- send

#[test]
fn send_window_to_workspace_and_screen_keeps_exact_tokens_and_focus_in_place() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "a", "screen": "main"}, {"name": "b", "screen": "main"},
            {"name": "c", "screen": "secondary"},
        ]})),
        true,
    );
    world.enable();
    let (w1, w2) = (world.add(1, 1, "one", 0.0), world.add(1, 2, "two", 0.0));
    world.focus(w1);
    let effects = world.intent(Intent::SendWindowToWorkspace {
        window: None,
        workspace: "b".into(),
    });
    assert_eq!(world.order("b"), vec![w1]);
    assert_eq!(
        world.state.windows[&w1].desired.workspace,
        Some(world.ws("b").id)
    );
    assert_eq!(
        world.state.focus.window,
        Some(w2),
        "focus stays in the workspace"
    );
    assert_eq!(focuses(&effects), vec![w2]);
    // An exact token other than the focused window.
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(w2),
        workspace: "b".into(),
    });
    assert_eq!(world.order("b"), vec![w1, w2], "appended in order");
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(w2),
        workspace: "b".into(),
    });
    assert_eq!(world.outcome(), IntentOutcome::NoOp(IntentNoOp::Unchanged));
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(w2),
        workspace: "zzz".into(),
    });
    assert_eq!(
        world.outcome(),
        IntentOutcome::Rejected(IntentRejection::UnknownWorkspace)
    );

    world.focus(w2);
    world.intent(Intent::SendWindowToScreen(ScreenTarget::Secondary));
    assert_eq!(world.order("c"), vec![w2]);
    world.intent(Intent::SendWindowToScreen(ScreenTarget::Named(
        "DISPLAY 9".into(),
    )));
    assert_eq!(
        world.outcome(),
        IntentOutcome::Rejected(IntentRejection::UnknownScreen)
    );
}

// ================================================================ TI-06-02

#[test]
fn a_needed_app_is_never_hide_wanted_and_the_conflict_is_published() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [{"name": "a"}, {"name": "b"}]})),
        false,
    );
    let editor_a = world.add(1, 1, "a", 0.0);
    let editor_b = world.add(1, 2, "b", 0.0);
    let only_b = world.add(2, 1, "browser", 0.0);
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(editor_b),
        workspace: "b".into(),
    });
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(only_b),
        workspace: "b".into(),
    });
    let (a, b) = (world.ws("a").id, world.ws("b").id);
    assert_eq!(world.order("a"), vec![editor_a]);

    let requirement = world.requirement();
    let editor = requirement.app(app(1)).expect("editor");
    assert_eq!(editor.needed_by, vec![a]);
    assert_eq!(editor.inactive_in, vec![b]);
    assert!(!editor.hide_wanted, "needed by a visible workspace");
    assert!(requirement.needed(app(1)) && !requirement.hide_wanted(app(1)));
    assert!(
        requirement.hide_wanted(app(2)),
        "only an inactive workspace wants the browser"
    );
    assert!(requirement.conflicts.iter().any(|c| {
        c.application == app(1)
            && c.kind == ConflictKind::InactiveWindowsStayVisible
            && c.affected == vec![b]
    }));
    // Logical assignments are kept even though the window stays on screen.
    assert_eq!(world.state.windows[&editor_b].desired.workspace, Some(b));

    // Repeated refresh and unrelated transitions never change the requirement.
    for _ in 0..4 {
        let again = world.feed.change(editor_a, WindowChange::Moved);
        world.send(again);
        world.send(Input::Relayout);
        world.retitle(editor_a, "a");
        assert_eq!(world.requirement(), requirement);
    }

    // Switching flips the roles exactly once, and the shared app stays needed.
    world.intent(Intent::FocusWorkspace("b".into()));
    let switched = world.requirement();
    assert!(!switched.hide_wanted(app(1)) && switched.needed(app(1)));
    assert!(!switched.hide_wanted(app(2)));
    assert_eq!(switched.app(app(1)).expect("editor").needed_by, vec![b]);
    assert_eq!(world.state.snapshot().visibility, switched);
}

#[test]
fn the_same_app_on_two_displays_is_needed_by_both_and_reported_as_shared() {
    let mut world = World::new(None, true);
    let left = world.add(1, 1, "l", 0.0);
    let right = world.add(1, 2, "r", 1920.0);
    assert_eq!(
        world.state.windows[&left].desired.workspace,
        Some(world.ws("workspace-1").id)
    );
    assert_eq!(
        world.state.windows[&right].desired.workspace,
        Some(world.ws("workspace-2").id)
    );
    let requirement = world.requirement();
    let editor = requirement.app(app(1)).expect("editor");
    assert_eq!(editor.needed_by.len(), 2);
    assert_eq!(editor.displays, vec![d(1), d(2)]);
    assert!(!editor.hide_wanted);
    assert!(
        requirement
            .conflicts
            .iter()
            .any(|c| c.kind == ConflictKind::SharedAcrossDisplays)
    );
    // Sending the right window to the main display leaves one need and no conflict.
    world.focus(right);
    world.intent(Intent::SendWindowToScreen(ScreenTarget::Main));
    let requirement = world.requirement();
    assert_eq!(requirement.app(app(1)).expect("editor").displays, vec![d(1)]);
    assert!(requirement.conflicts.is_empty());
}

#[test]
fn external_hidden_and_minimized_state_is_respected_and_never_cleared_by_refresh() {
    let mut world = World::new(None, false);
    let w = world.add(1, 1, "w", 0.0);
    let info = crate::test_support::info(1, "com.editor", "Editor");
    world.send(Input::Lifecycle {
        kind: LifecycleKind::Hidden,
        info,
    });
    assert!(world.state.windows[&w].observed.hidden);
    assert!(world.requirement().app(app(1)).expect("editor").externally_hidden);
    let input = world.feed.change(w, WindowChange::Miniaturized);
    world.send(input);
    for _ in 0..3 {
        world.retitle(w, "w");
        world.send(Input::Relayout);
        let again = world.feed.change(w, WindowChange::Moved);
        world.send(again);
    }
    let window = &world.state.windows[&w];
    assert!(window.observed.hidden, "refresh never unhides");
    assert!(world.requirement().app(app(1)).expect("editor").externally_hidden);
    assert!(
        world.requirement().needed(app(1)),
        "a hidden window still needs its workspace"
    );
}

// ================================================================ reload

fn two_apps_two_workspaces() -> serde_json::Value {
    serde_json::json!({"workspaces": [{"name": "a"}, {"name": "b"}]})
}

#[test]
fn reload_keeps_matching_workspaces_and_adds_with_the_configured_layout() {
    let mut world = World::new(Some(two_apps_two_workspaces()), false);
    let w = world.add(1, 1, "w", 0.0);
    let (a_id, b_id) = (world.ws("a").id, world.ws("b").id);
    world.reload(serde_json::json!({"workspaces": [
        {"name": "a"}, {"name": "b"}, {"name": "c", "layout": "grid"}
    ]}));
    assert_eq!((world.ws("a").id, world.ws("b").id), (a_id, b_id));
    assert_eq!(world.order("a"), vec![w]);
    assert_eq!(world.ws("c").layout, LayoutType::Grid);
    assert!(world.ws("c").id.0 > b_id.0);
    assert_eq!(world.state.workspaces.iter().filter(|x| x.visible).count(), 1);
    assert!(world.ws("a").focused);
}

#[test]
fn reload_moves_removed_workspace_windows_in_stable_order_to_the_visible_workspace() {
    let mut world = World::new(Some(two_apps_two_workspaces()), false);
    let w0 = world.add(1, 1, "w0", 0.0);
    world.intent(Intent::FocusWorkspace("b".into()));
    let (w1, w2) = (world.add(1, 2, "w1", 0.0), world.add(1, 3, "w2", 0.0));
    world.intent(Intent::FocusWorkspace("a".into()));
    assert_eq!(world.order("b"), vec![w1, w2]);
    world.reload(serde_json::json!({"workspaces": [{"name": "a"}]}));
    assert_eq!(world.order("a"), vec![w0, w1, w2], "stable order, appended");
    for token in [w0, w1, w2] {
        assert_eq!(
            world.state.windows[&token].desired.workspace,
            Some(world.ws("a").id)
        );
    }
    assert!(world.state.workspaces.iter().all(|w| w.name != "b"));
    assert!(world.ws("a").visible && world.ws("a").focused);
}

#[test]
fn reload_treats_a_rename_as_remove_plus_add_and_keeps_the_windows() {
    let mut world = World::new(Some(two_apps_two_workspaces()), false);
    let w = world.add(1, 1, "w", 0.0);
    world.reload(serde_json::json!({"workspaces": [{"name": "a2"}, {"name": "b"}]}));
    assert_eq!(world.order("a2"), vec![w]);
    assert!(
        world.ws("a2").visible,
        "the visible/default workspace of the display"
    );
    assert_eq!(world.state.focus.workspace, Some(world.ws("a2").id));
}

#[test]
fn reload_keeps_a_user_layout_until_the_configured_layout_changes() {
    let mut world = World::new(
        Some(serde_json::json!({"default_layout": "dwindle", "workspaces": [
            {"name": "a"}, {"name": "b"}, {"name": "m", "layout": "monocle"}
        ]})),
        false,
    );
    let first = world.add(1, 1, "w", 0.0);
    world.add(1, 2, "w", 0.0);
    world.focus(first);
    world.intent(Intent::SetLayout(LayoutType::Master));
    world.intent(Intent::Resize {
        dimension: ResizeDimension::Width,
        amount: 50,
    });
    let master = world.ws("a").ratios.master_ratio;
    assert!(master.is_some());

    // Unchanged layout configuration (other edits): the override and ratios stay.
    world.reload(
        serde_json::json!({"default_layout": "dwindle", "gaps": {"inner": 3}, "workspaces": [
            {"name": "a"}, {"name": "b"}, {"name": "m", "layout": "monocle"}
        ]}),
    );
    assert_eq!(world.ws("a").layout, LayoutType::Master);
    assert_eq!(world.ws("a").ratios.master_ratio, master);

    // A default-layout edit reaches followers only, not the user override or explicit layouts.
    world.reload(serde_json::json!({"default_layout": "split", "workspaces": [
        {"name": "a"}, {"name": "b"}, {"name": "m", "layout": "monocle"}
    ]}));
    assert_eq!(
        world.ws("a").layout,
        LayoutType::Master,
        "explicit user override"
    );
    assert_eq!(world.ws("b").layout, LayoutType::Split, "default-following");
    assert_eq!(world.ws("m").layout, LayoutType::Monocle);

    // A changed configured layout replaces the layout and clears incompatible ratios.
    world.reload(serde_json::json!({"default_layout": "split", "workspaces": [
        {"name": "a", "layout": "grid"}, {"name": "b"}, {"name": "m", "layout": "monocle"}
    ]}));
    assert_eq!(world.ws("a").layout, LayoutType::Grid);
    assert!(!world.ws("a").layout_overridden);
    assert!(
        world.ws("a").ratios.master_ratio.is_none() && world.ws("a").ratios.split_ratios.is_empty()
    );
}

#[test]
fn reload_moves_a_workspace_when_its_screen_assignment_changes() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "m", "screen": "main"}, {"name": "s", "screen": "secondary"}
        ]})),
        true,
    );
    let w = world.add(1, 1, "w", 1920.0);
    assert_eq!(world.ws("s").screen, d(2));
    world.reload(serde_json::json!({"workspaces": [
        {"name": "m", "screen": "main"}, {"name": "s", "screen": "main"}
    ]}));
    assert_eq!(world.ws("s").screen, d(1));
    assert_eq!(world.order("s"), vec![w], "the window goes with its workspace");
    for display in [d(1), d(2)] {
        assert_eq!(
            world
                .state
                .workspaces
                .iter()
                .filter(|x| x.screen == display && x.visible)
                .count(),
            1
        );
    }
    assert_eq!(world.state.workspaces.iter().filter(|x| x.focused).count(), 1);
}

#[test]
fn reload_rule_edits_reassign_existing_windows_by_the_new_rules() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "a"}, {"name": "docs", "rules": [{"title": "docs"}]}
        ]})),
        false,
    );
    let first = world.add(1, 1, "docs", 0.0);
    assert_eq!(world.order("docs"), vec![first]);
    world.reload(serde_json::json!({"workspaces": [
        {"name": "a", "rules": [{"title": "docs"}]}, {"name": "docs"}
    ]}));
    assert_eq!(
        world.order("a"),
        vec![first],
        "an existing window follows the moved rule, as a fresh start would"
    );
    assert!(world.order("docs").is_empty());
    let second = world.add(1, 2, "docs", 0.0);
    assert_eq!(
        world.order("a"),
        vec![first, second],
        "new windows follow the new rules"
    );
}

/// Workspaces `a` (rule: Editor) and `b` (rule: Browser); Editor, Browser and
/// an unmatched Terminal window, the Terminal in `a`.
fn reeval_world() -> (World, [WindowInstance; 3]) {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "a", "rules": [{"app_id": "com.editor"}]},
            {"name": "b", "rules": [{"app_id": "com.browser"}]},
        ]})),
        false,
    );
    world.enable();
    let x = world.add(1, 1, "x", 0.0);
    let y = world.add(2, 1, "y", 0.0);
    let z = world.add(3, 1, "z", 0.0);
    world.focus(x);
    assert_eq!(world.order("a"), vec![x, z]);
    assert_eq!(world.order("b"), vec![y]);
    (world, [x, y, z])
}

fn names(world: &World) -> Vec<String> {
    world.state.workspaces.iter().map(|ws| ws.name.clone()).collect()
}

#[test]
fn reload_moves_a_window_to_a_new_workspace_that_took_its_rule() {
    let (mut world, [x, y, z]) = reeval_world();
    world.reload(serde_json::json!({"workspaces": [
        {"name": "a", "rules": [{"app_id": "com.editor"}]},
        {"name": "b"},
        {"name": "c", "rules": [{"app_id": "com.browser"}]},
    ]}));
    assert_eq!(names(&world), ["a", "b", "c"]);
    assert_eq!(world.order("a"), vec![x, z]);
    assert!(world.order("b").is_empty());
    assert_eq!(world.order("c"), vec![y]);
    assert_eq!(world.state.windows[&y].desired.workspace, Some(world.ws("c").id));
    assert_eq!(world.state.focus.workspace, Some(world.ws("a").id));
    assert_eq!(world.state.focus.window, Some(x));
}

#[test]
fn reload_places_windows_of_a_removed_workspace_by_rule_else_by_the_startup_fallback() {
    let (mut world, [x, y, z]) = reeval_world();
    world.reload(serde_json::json!({"workspaces": [
        {"name": "b", "rules": [{"app_id": "com.browser"}]},
        {"name": "c", "rules": [{"app_id": "com.editor"}]},
    ]}));
    assert_eq!(names(&world), ["b", "c"]);
    assert_eq!(world.order("c"), vec![x], "the rule decides");
    assert_eq!(
        world.order("b"),
        vec![y, z],
        "no rule: the display's focused/visible workspace, as at startup"
    );
    assert!(world.ws("b").visible && world.ws("b").focused);
    assert_eq!(world.state.focus.workspace, Some(world.ws("b").id));
    assert_eq!(
        world.state.focus.window,
        Some(y),
        "the focused window moved away: the workspace's own choice"
    );
}

#[test]
fn reload_keeps_an_unmatched_window_that_was_sent_by_hand() {
    let (mut world, [_, y, z]) = reeval_world();
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(z),
        workspace: "b".into(),
    });
    assert_eq!(world.order("b"), vec![y, z]);
    world.reload(serde_json::json!({"workspaces": [
        {"name": "a", "rules": [{"app_id": "com.editor"}]},
        {"name": "b", "rules": [{"app_id": "com.browser"}]},
        {"name": "c"},
    ]}));
    assert_eq!(
        world.order("b"),
        vec![y, z],
        "an unrelated reload undoes nothing"
    );
}

#[test]
fn reload_order_follows_the_configuration_and_focus_stays() {
    let (mut world, [x, y, z]) = reeval_world();
    world.reload(serde_json::json!({"workspaces": [
        {"name": "b", "rules": [{"app_id": "com.browser"}]},
        {"name": "a", "rules": [{"app_id": "com.editor"}]},
    ]}));
    assert_eq!(names(&world), ["b", "a"]);
    assert_eq!(world.order("a"), vec![x, z]);
    assert_eq!(world.order("b"), vec![y]);
    assert_eq!(world.state.focus.workspace, Some(world.ws("a").id));
    assert_eq!(world.state.focus.window, Some(x));
    assert!(world.ws("a").visible && !world.ws("b").visible);
}

#[test]
fn reload_rename_places_windows_by_rule_and_keeps_focus_on_a_surviving_workspace() {
    let (mut world, [x, y, z]) = reeval_world();
    world.reload(serde_json::json!({"workspaces": [
        {"name": "a", "rules": [{"app_id": "com.editor"}]},
        {"name": "b2", "rules": [{"app_id": "com.browser"}]},
    ]}));
    assert_eq!(names(&world), ["a", "b2"]);
    assert_eq!(world.order("b2"), vec![y]);
    assert_eq!(world.order("a"), vec![x, z]);
    assert_eq!(world.state.focus.workspace, Some(world.ws("a").id));
}

#[test]
fn a_reload_without_workspace_changes_reassigns_nothing() {
    let (mut world, [x, _, _]) = reeval_world();
    // A rule-matching window sent elsewhere by hand stays there.
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(x),
        workspace: "b".into(),
    });
    let before: Vec<_> = world.state.workspaces.clone();
    let focus = world.state.focus;
    let effects = world.reload(serde_json::json!({
        "animations": {"duration": 350},
        "workspaces": [
            {"name": "a", "rules": [{"app_id": "com.editor"}]},
            {"name": "b", "rules": [{"app_id": "com.browser"}]},
        ]
    }));
    assert_eq!(world.state.workspaces, before);
    assert_eq!(world.state.focus, focus);
    // Frames still unacknowledged here are re-planned for the new revision as
    // before this change; the runtime scenario counts native effects on a
    // settled desktop.
    assert!(
        !effects.iter().any(|e| matches!(
            e,
            Effect::Focus { .. } | Effect::HideApps { .. } | Effect::UnhideApp { .. }
        )),
        "{effects:?}"
    );
}

#[test]
fn newly_ignored_windows_release_tiling_and_visibility_needs_and_are_read_again_later() {
    let mut world = World::new(None, false);
    world.enable();
    let editor = world.add(1, 1, "w", 0.0);
    let browser = world.add(2, 1, "w", 0.0);
    assert!(world.requirement().app(app(1)).is_some());
    world.reload(serde_json::json!({"ignore": [{"app_name": "Editor"}]}));
    assert!(!world.state.windows.contains_key(&editor));
    assert!(world.state.windows.contains_key(&browser));
    assert!(
        world.requirement().app(app(1)).is_none(),
        "no visibility need remains"
    );
    assert!(world.state.excluded.contains_key(&editor));
    assert!(world.state.workspaces.iter().all(|w| !w.order.contains(&editor)));
    assert!(!world.state.frames.desired.contains_key(&editor));

    let effects = world.reload(serde_json::json!({}));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Snapshot { window, .. } if *window == editor)),
        "windows no longer ignored are read again"
    );
}

#[test]
fn a_rejected_reload_candidate_leaves_the_old_state_and_publication() {
    let mut world = World::new(Some(two_apps_two_workspaces()), false);
    let w = world.add(1, 1, "w", 0.0);
    let before = (
        world.state.workspaces.clone(),
        world.state.config_revision,
        world.state.windows.clone(),
        world.state.focus,
    );
    let bad: TilingConfig = serde_json::from_value(
        serde_json::json!({"workspaces": [{"name": "x"}, {"name": "x"}, {"name": "y"}]}),
    )
    .expect("parses; validation is the host's job");
    assert!(matches!(
        prepare_reload(&world.state, &bad),
        Err(ReloadError::DuplicateWorkspace(name)) if name == "x"
    ));
    let revision = world.revision + 1;
    world.send(Input::Config {
        revision,
        config: Arc::new(bad.clone()),
    });
    assert_eq!(
        (
            world.state.workspaces.clone(),
            world.state.config_revision,
            world.state.windows.clone(),
            world.state.focus
        ),
        before
    );
    assert_eq!(world.state.diagnostics.rejected_reloads, 1);
    assert!(world.state.snapshot().last_reload_error.is_some());
    assert_eq!(world.order("a"), vec![w]);
    // The module's staging check refuses the same candidate from the snapshot.
    assert_eq!(
        prepare_reload_from_snapshot(&world.state.snapshot(), &bad),
        Err(ReloadError::DuplicateWorkspace("x".into()))
    );
    let empty_name: TilingConfig =
        serde_json::from_value(serde_json::json!({"workspaces": [{"name": ""}]})).expect("config");
    assert_eq!(
        prepare_reload(&world.state, &empty_name).err(),
        Some(ReloadError::EmptyWorkspaceName)
    );
    // A good candidate is accepted afterwards with the next revision.
    world.reload(serde_json::json!({"workspaces": [{"name": "a"}]}));
    assert_eq!(world.state.diagnostics.rejected_reloads, 1);
    assert_eq!(world.state.config_revision, world.revision);
}

#[test]
fn reload_preparation_is_pure_and_deterministic() {
    let mut world = World::new(Some(two_apps_two_workspaces()), true);
    world.add(1, 1, "w", 0.0);
    let candidate: TilingConfig = serde_json::from_value(
        serde_json::json!({"workspaces": [{"name": "a"}, {"name": "z", "screen": "secondary"}]}),
    )
    .expect("config");
    let snapshot_before = world.state.snapshot();
    let first = prepare_reload(&world.state, &candidate).expect("mapping");
    let second = prepare_reload(&world.state, &candidate).expect("mapping");
    assert_eq!(
        world.state.snapshot(),
        snapshot_before,
        "preparation changes nothing"
    );
    assert_eq!(
        first.workspaces.iter().map(|w| (w.id, &w.name, w.screen)).collect::<Vec<_>>(),
        second.workspaces.iter().map(|w| (w.id, &w.name, w.screen)).collect::<Vec<_>>()
    );
    assert_eq!(first.moved, second.moved);
    assert_eq!(first.next_workspace, second.next_workspace);
}

// ------------------------------------------- reload re-evaluation: triggers

const AB: [(&str, &str); 2] = [("a", "com.editor"), ("b", "com.browser")];

/// The `reeval_world` configuration, with `edit` applied to each workspace.
fn ab_with(edit: impl Fn(&str, &mut serde_json::Value)) -> serde_json::Value {
    let workspaces: Vec<_> = AB
        .iter()
        .map(|(name, app)| {
            let mut ws = serde_json::json!({"name": name, "rules": [{"app_id": app}]});
            edit(name, &mut ws);
            ws
        })
        .collect();
    serde_json::json!({ "workspaces": workspaces })
}

/// `reeval_world` with the rule-matching Editor window sent to `b` by hand.
fn hand_moved() -> (World, WindowInstance) {
    let (mut world, [x, _, _]) = reeval_world();
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(x),
        workspace: "b".into(),
    });
    assert_eq!(world.state.windows[&x].desired.workspace, Some(world.ws("b").id));
    (world, x)
}

#[test]
fn layout_and_screen_edits_do_not_re_evaluate_windows() {
    for edit in ["layout", "screen"] {
        let (mut world, x) = hand_moved();
        let before = world.state.focus;
        let effects = world.reload(ab_with(|name, ws| {
            if name == "b" {
                if edit == "layout" {
                    ws["layout"] = "grid".into();
                } else {
                    ws["screen"] = "primary".into();
                }
            }
        }));
        assert_eq!(
            world.order("b").last(),
            Some(&x),
            "{edit}: the manual move stays"
        );
        assert_eq!(world.state.focus, before, "{edit}");
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Focus { .. })),
            "{edit}: {effects:?}"
        );
    }
}

#[test]
fn names_order_and_rule_edits_re_evaluate_windows() {
    let cases: Vec<(&str, serde_json::Value)> = vec![
        (
            "rules",
            ab_with(|name, ws| {
                if name == "b" {
                    ws["rules"] =
                        serde_json::json!([{"app_id": "com.browser"}, {"title": "nothing"}]);
                }
            }),
        ),
        (
            "order",
            serde_json::json!({"workspaces": [
                {"name": "b", "rules": [{"app_id": "com.browser"}]},
                {"name": "a", "rules": [{"app_id": "com.editor"}]},
            ]}),
        ),
        (
            "added",
            serde_json::json!({"workspaces": [
                {"name": "a", "rules": [{"app_id": "com.editor"}]},
                {"name": "b", "rules": [{"app_id": "com.browser"}]},
                {"name": "c"},
            ]}),
        ),
        (
            "removed",
            serde_json::json!({"workspaces": [
                {"name": "a", "rules": [{"app_id": "com.editor"}]},
            ]}),
        ),
        (
            "renamed",
            serde_json::json!({"workspaces": [
                {"name": "a", "rules": [{"app_id": "com.editor"}]},
                {"name": "b2", "rules": [{"app_id": "com.browser"}]},
            ]}),
        ),
    ];
    for (what, config) in cases {
        let (mut world, x) = hand_moved();
        world.reload(config);
        assert_eq!(
            world.state.windows[&x].desired.workspace,
            Some(world.ws("a").id),
            "{what}: the rule places the window again"
        );
        assert!(world.order("a").contains(&x), "{what}");
    }
}

#[test]
fn a_window_leaving_hands_its_workspace_focus_to_the_most_recent_one() {
    let (mut world, [x, _, z]) = reeval_world();
    let w = world.add(3, 2, "w", 0.0);
    world.focus(z);
    world.focus(x);
    assert_eq!(world.order("a").len(), 3);
    assert!(world.order("a").contains(&w));
    let effects = world.reload(serde_json::json!({"workspaces": [
        {"name": "a"},
        {"name": "b", "rules": [{"app_id": "com.browser"}]},
        {"name": "c", "rules": [{"app_id": "com.editor"}]},
    ]}));
    assert_eq!(world.order("c"), vec![x]);
    assert_eq!(
        world.ws("a").focused_window,
        Some(z),
        "the focus history decides"
    );
    assert_eq!(world.state.focus.window, Some(z));
    assert_eq!(world.state.focus.workspace, Some(world.ws("a").id));
    assert_eq!(focuses(&effects), vec![z], "native focus follows the state");
}

#[test]
fn a_focused_window_moved_to_a_visible_workspace_keeps_the_focus() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "m", "screen": "main", "rules": [{"app_id": "com.editor"}]},
            {"name": "s", "screen": "secondary"},
        ]})),
        true,
    );
    world.enable();
    let x = world.add(1, 1, "x", 0.0);
    let other = world.add(3, 1, "o", 0.0);
    world.focus(x);
    let effects = world.reload(serde_json::json!({"workspaces": [
        {"name": "m", "screen": "main"},
        {"name": "s", "screen": "secondary", "rules": [{"app_id": "com.editor"}]},
    ]}));
    assert_eq!(world.order("s"), vec![x]);
    assert_eq!(world.order("m"), vec![other]);
    assert_eq!(world.state.focus.window, Some(x));
    assert_eq!(world.state.focus.workspace, Some(world.ws("s").id));
    assert!(world.ws("s").focused && world.ws("s").visible && world.ws("m").visible);
    assert!(focuses(&effects).is_empty(), "it is still natively focused");
}

#[test]
fn rule_and_fallback_targets_on_a_second_display() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "m", "screen": "main"},
            {"name": "s", "screen": "secondary"},
            {"name": "gone", "screen": "secondary"},
        ]})),
        true,
    );
    let side = world.add(3, 1, "side", 1920.0);
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(side),
        workspace: "gone".into(),
    });
    let browser = world.add(2, 1, "b", 0.0);
    assert_eq!(world.order("m"), vec![browser]);
    world.reload(serde_json::json!({"workspaces": [
        {"name": "m", "screen": "main"},
        {"name": "s", "screen": "secondary"},
        {"name": "s2", "screen": "secondary", "rules": [{"app_id": "com.browser"}]},
    ]}));
    assert_eq!(
        world.order("s2"),
        vec![browser],
        "a rule target on the second display"
    );
    assert_eq!(world.ws("s2").screen, d(2));
    assert_eq!(
        world.order("s"),
        vec![side],
        "the fallback: the visible workspace of the window's own display"
    );
}

#[test]
fn a_screen_edit_moves_the_workspace_without_re_evaluating() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "m", "screen": "main", "rules": [{"app_id": "com.browser"}]},
            {"name": "s", "screen": "secondary"},
        ]})),
        true,
    );
    let browser = world.add(2, 1, "b", 0.0);
    world.intent(Intent::SendWindowToWorkspace {
        window: Some(browser),
        workspace: "s".into(),
    });
    world.reload(serde_json::json!({"workspaces": [
        {"name": "m", "screen": "main", "rules": [{"app_id": "com.browser"}]},
        {"name": "s", "screen": "main"},
    ]}));
    assert_eq!(world.ws("s").screen, d(1), "the workspace moves as before");
    assert_eq!(world.order("s"), vec![browser], "the manual move stays");
}

#[test]
fn floating_pinned_and_minimized_windows_are_re_evaluated() {
    let (mut world, [x, y, z]) = reeval_world();
    world.focus(z);
    world.intent(Intent::ToggleFloating);
    assert!(world.state.windows[&z].desired.floating);
    let pin = Rect {
        x: 1.0,
        y: 2.0,
        width: 300.0,
        height: 200.0,
    };
    world.state.frames.pinned.insert(z, pin);
    world.state.frames.pinned.insert(x, pin);
    let input = world.feed.change(y, WindowChange::Miniaturized);
    world.send(input);
    assert!(world.state.windows[&y].observed.minimized);
    world.reload(serde_json::json!({"workspaces": [
        {"name": "a", "rules": [{"app_id": "com.term"}]},
        {"name": "c", "rules": [{"app_id": "com.editor"}, {"app_id": "com.browser"}]},
    ]}));
    assert_eq!(world.order("c"), vec![x, y], "minimized windows move too");
    assert_eq!(world.order("a"), vec![z]);
    assert!(world.state.windows[&y].observed.minimized, "still minimized");
    assert!(world.state.windows[&z].desired.floating, "floating is kept");
    assert!(
        !world.state.frames.pinned.contains_key(&x),
        "a moved window's pin is cleared"
    );
    assert_eq!(
        world.state.frames.pinned.get(&z),
        Some(&pin),
        "a window that stays keeps its pin"
    );
}

/// Each write of `effects` with its `animate` flag and whether it wants a size.
fn animated_writes(effects: &[Effect]) -> Vec<(WindowInstance, u64, Rect, bool)> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::WriteFrame {
                window,
                plan_sequence,
                target,
                animate,
                ..
            } => Some((*window, *plan_sequence, *target, *animate)),
            _ => None,
        })
        .collect()
}

/// The user's four presets on a floating workspace with animations on: A, B,
/// C, A each animate, including a retarget while the previous preset is still
/// moving (no acknowledgement yet) and a position-only change (left to right).
#[test]
fn switching_presets_animates_every_time_including_a_retarget_mid_animation() {
    let mut world = World::new(
        Some(serde_json::json!({
            "workspaces": [{"name": "f", "layout": "floating", "screen": "main"}],
            "animations": { "enabled": true, "duration": 275, "easing": "ease_out_expo" },
            "floating": {"presets": [
                {"name": "centered", "width": 1000, "height": 600, "center": true},
                {"name": "full", "width": "100%", "height": "100%"},
                {"name": "aligned-left", "width": "50%", "height": "100%", "x": 0, "y": 0},
                {"name": "aligned-right", "width": "50%", "height": "100%", "x": "50%", "y": 0},
            ]}
        })),
        false,
    );
    world.enable();
    let w = world.feed.token(1, 1);
    // The window appears on the revealed workspace: written directly, settled.
    for (window, plan, target, _) in animated_writes(&world.add_effects(w)) {
        world.ack(window, plan, target);
    }
    world.focus(w);
    let preset = |world: &mut World, name: &str| {
        let effects = world.intent(Intent::Preset(name.into()));
        assert_eq!(world.outcome(), IntentOutcome::Applied, "{name}");
        let written = animated_writes(&effects);
        let [(window, plan, target, animate)] = written[..] else {
            panic!("{name}: one write: {written:?}");
        };
        assert_eq!(window, w);
        assert!(animate, "{name} animates");
        (plan, target)
    };
    // A, B, C, A, each acknowledged before the next.
    for name in ["centered", "full", "aligned-left", "centered"] {
        let (plan, target) = preset(&mut world, name);
        world.ack(w, plan, target);
    }
    // A retarget while the previous preset still moves: never acknowledged.
    let (_, full) = preset(&mut world, "full");
    let (plan, left) = preset(&mut world, "aligned-left");
    assert_ne!(full, left);
    world.ack(w, plan, left);
    // A position-only change (left to right keep the size) animates too.
    let (plan, right) = preset(&mut world, "aligned-right");
    assert_eq!((right.width, right.height), (left.width, left.height));
    world.ack(w, plan, right);
    let (plan, centered) = preset(&mut world, "centered");
    world.ack(w, plan, centered);
    // The planner never kept a reveal mark or a spent pin for it.
    assert!(!world.state.frames.revealed.contains(&w));
    assert!(!world.state.frames.pinned.contains_key(&w));
}

// ------------------------------------------------- unmanaged-window activation

/// `term` (Terminal) is visible; Browser's only window sits on hidden `files`.
fn dialog_world() -> (World, WindowInstance, WindowInstance) {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "term", "rules": [{"app_id": "com.term"}]},
            {"name": "files", "rules": [{"app_id": "com.browser"}]},
        ]})),
        false,
    );
    world.enable();
    let term = world.add(3, 1, "shell", 0.0);
    let files = world.add(2, 1, "browser", 0.0);
    world.focus(term);
    world.send(Input::Activated(term.application()));
    assert!(world.ws("term").visible && !world.ws("files").visible);
    (world, term, files)
}

fn focus_read(world: &mut World, application: ApplicationId, outcome: FocusOutcome) {
    let stamp = world.feed.stamp;
    world.send(Input::Completion {
        stamp,
        result: CompletionResult::Focus(application, outcome),
    });
}

/// The browser comes forward for its modal alert (an untracked focused
/// window); when the alert closes its focus returns to the window on hidden
/// `files`.
fn activate_for_dialog(world: &mut World, files: WindowInstance) {
    let browser = files.application();
    world.send(Input::Activated(browser));
    focus_read(world, browser, FocusOutcome::Unmanaged);
    assert_eq!(world.state.pending_focus.unmanaged, Some(browser));
    assert_eq!(world.state.pending_focus.reread, None);
}

#[test]
fn a_dialog_activation_never_switches_and_rehides_the_application() {
    let (mut world, term, files) = dialog_world();
    activate_for_dialog(&mut world, files);
    world.focus(files);
    assert!(world.ws("term").visible, "stays on the current workspace");
    assert!(!world.ws("files").visible);
    assert_eq!(world.state.focus.window, Some(term));
    let requirement = world.requirement();
    let browser = requirement.app(files.application()).expect("browser");
    assert!(browser.hide_wanted && browser.rehide, "{browser:?}");
    // The resolved read of the same focus is refused the same way.
    focus_read(&mut world, files.application(), FocusOutcome::Resolved(files));
    assert!(world.ws("term").visible);
}

#[test]
fn a_resolved_activation_to_a_hidden_workspace_still_switches() {
    let (mut world, _, files) = dialog_world();
    world.send(Input::Activated(files.application()));
    focus_read(&mut world, files.application(), FocusOutcome::Resolved(files));
    assert!(world.ws("files").visible && !world.ws("term").visible);
    assert_eq!(world.state.pending_focus.unmanaged, None);
}

#[test]
fn another_activation_ends_the_unmanaged_mark() {
    let (mut world, term, files) = dialog_world();
    activate_for_dialog(&mut world, files);
    world.send(Input::Activated(term.application()));
    assert_eq!(world.state.pending_focus.unmanaged, None);
    world.send(Input::Activated(files.application()));
    world.focus(files);
    assert!(world.ws("files").visible, "a plain focus switches again");
}

#[test]
fn an_intent_ends_the_unmanaged_mark() {
    let (mut world, _, files) = dialog_world();
    activate_for_dialog(&mut world, files);
    world.focus(files);
    assert!(world.state.pending_focus.rehide);
    world.intent(Intent::FocusWindow(FocusTarget::Direction(FocusDirection::Next)));
    assert_eq!(world.state.pending_focus.unmanaged, None);
    assert!(!world.state.pending_focus.rehide);
    assert!(!world.requirement().app(files.application()).expect("browser").rehide);
    world.focus(files);
    assert!(world.ws("files").visible);
}

#[test]
fn a_new_window_ends_the_unmanaged_mark_and_keeps_its_switch() {
    let (mut world, _, files) = dialog_world();
    activate_for_dialog(&mut world, files);
    let fresh = world.feed.token(2, 2);
    world.focus(fresh);
    world.add(2, 2, "browser 2", 900.0);
    assert_eq!(world.state.pending_focus.unmanaged, None);
    assert_eq!(world.state.focus.window, Some(fresh));
    assert!(world.ws("files").visible, "today's new-window behavior");
}

#[test]
fn a_focus_on_a_visible_workspace_ends_the_unmanaged_mark() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "term", "rules": [{"app_id": "com.term"}, {"title": "near"}]},
            {"name": "files", "rules": [{"app_id": "com.browser"}]},
        ]})),
        false,
    );
    world.enable();
    let term = world.add(3, 1, "shell", 0.0);
    let near = world.add(2, 2, "near", 900.0);
    let far = world.add(2, 1, "browser", 0.0);
    world.focus(term);
    world.send(Input::Activated(term.application()));
    assert_eq!(
        world.state.windows[&near].desired.workspace,
        Some(world.ws("term").id)
    );
    world.send(Input::Activated(far.application()));
    focus_read(&mut world, far.application(), FocusOutcome::Unmanaged);
    world.focus(near);
    assert_eq!(world.state.pending_focus.unmanaged, None);
    assert_eq!(world.state.focus.window, Some(near));
    world.focus(far);
    assert!(world.ws("files").visible, "the mark is gone");
}

#[test]
fn termination_ends_the_unmanaged_mark() {
    let (mut world, _, files) = dialog_world();
    activate_for_dialog(&mut world, files);
    world.send(Input::Lifecycle {
        kind: LifecycleKind::Terminated,
        info: info(2, "com.browser", "Browser"),
    });
    assert_eq!(world.state.pending_focus.unmanaged, None);
}

fn focus_reads(effects: &[Effect], application: ApplicationId) -> usize {
    effects
        .iter()
        .filter(
            |e| matches!(e, Effect::ReadFocus { application: held, .. } if *held == application),
        )
        .count()
}

/// The `WhatsApp` case: the activated application's first focus read finds no
/// focused window yet (right after its unhide). No mark is set, the re-read
/// is requested, and its resolved answer switches as a normal activation.
#[test]
fn an_unresolved_activation_sets_no_mark_and_a_resolved_reread_switches() {
    let (mut world, _, files) = dialog_world();
    let browser = files.application();
    world.send(Input::Activated(browser));
    focus_read(&mut world, browser, FocusOutcome::Unresolved);
    assert_eq!(world.state.pending_focus.unmanaged, None);
    assert!(matches!(world.state.pending_focus.reread, Some((held, _)) if held == browser));
    assert!(world.ws("term").visible, "no switch on an unknown answer");

    let effects = world.send(Input::RereadFocus(browser));
    assert_eq!(focus_reads(&effects, browser), 1, "{effects:?}");
    // Still unresolved: the backoff stays armed (same key), one read at a time.
    let key = world.state.pending_focus.reread;
    focus_read(&mut world, browser, FocusOutcome::Unresolved);
    assert_eq!(world.state.pending_focus.reread, key);
    assert_eq!(focus_reads(&world.send(Input::RereadFocus(browser)), browser), 1);
    assert_eq!(
        focus_reads(&world.send(Input::RereadFocus(browser)), browser),
        0,
        "never a second read in flight"
    );

    focus_read(&mut world, browser, FocusOutcome::Resolved(files));
    assert!(world.ws("files").visible && !world.ws("term").visible);
    assert_eq!(world.state.focus.window, Some(files));
    assert_eq!(world.state.pending_focus.reread, None);
    assert_eq!(world.state.pending_focus.unmanaged, None);
}

#[test]
fn an_unresolved_reread_of_an_application_no_longer_active_does_nothing() {
    let (mut world, term, files) = dialog_world();
    let browser = files.application();
    world.send(Input::Activated(browser));
    focus_read(&mut world, browser, FocusOutcome::Unresolved);
    world.send(Input::Activated(term.application()));
    assert_eq!(
        world.state.pending_focus.reread, None,
        "another activation decided"
    );
    assert_eq!(focus_reads(&world.send(Input::RereadFocus(browser)), browser), 0);
    assert!(world.ws("term").visible);
}

#[test]
fn a_focus_of_its_window_ends_the_unresolved_reread() {
    let (mut world, _, files) = dialog_world();
    let browser = files.application();
    world.send(Input::Activated(browser));
    focus_read(&mut world, browser, FocusOutcome::Unresolved);
    world.focus(files);
    assert_eq!(world.state.pending_focus.reread, None);
    assert!(
        world.ws("files").visible,
        "a plain focus switches without a mark"
    );
    assert_eq!(focus_reads(&world.send(Input::RereadFocus(browser)), browser), 0);
}

/// The Finder Empty Trash case: an untracked focused window sets the mark and
/// requests no re-read.
#[test]
fn an_unmanaged_activation_sets_the_mark_without_a_reread() {
    let (mut world, _, files) = dialog_world();
    let browser = files.application();
    world.send(Input::Activated(browser));
    focus_read(&mut world, browser, FocusOutcome::Unmanaged);
    assert_eq!(world.state.pending_focus.unmanaged, Some(browser));
    assert_eq!(world.state.pending_focus.reread, None);
    assert_eq!(focus_reads(&world.send(Input::RereadFocus(browser)), browser), 0);
}

// ------------------------------------------- signs of an undecided activation

/// The browser is active and its focus reads answered `Unresolved` past the
/// timed re-reads: its decision is open and no read is in flight.
fn undecided_browser() -> (World, WindowInstance, WindowInstance) {
    let (mut world, term, files) = dialog_world();
    let browser = files.application();
    world.send(Input::Activated(browser));
    focus_read(&mut world, browser, FocusOutcome::Unresolved);
    for _ in 0..4 {
        assert_eq!(focus_reads(&world.send(Input::RereadFocus(browser)), browser), 1);
        focus_read(&mut world, browser, FocusOutcome::Unresolved);
    }
    assert!(!world.state.pending_focus.inflight.contains(&browser));
    assert!(world.ws("term").visible && !world.ws("files").visible);
    (world, term, files)
}

fn browser_lifecycle(kind: LifecycleKind) -> Input {
    Input::Lifecycle {
        kind,
        info: info(2, "com.browser", "Browser"),
    }
}

/// Every sign of the undecided active application: its lifecycle notices,
/// an application-level and a window-level accessibility notification, and
/// its windows' coalesced moved or resized notices.
fn signs(world: &mut World, files: WindowInstance) -> Vec<Input> {
    let browser = files.application();
    vec![
        browser_lifecycle(LifecycleKind::Unhidden),
        browser_lifecycle(LifecycleKind::Hidden),
        world.feed.input(WindowEventKind::Application {
            application: browser,
            change: stache_macos::windows::ApplicationChange::Shown,
        }),
        world.feed.change(files, WindowChange::TitleChanged),
        Input::GeometryBatch(vec![files]),
    ]
}

/// Live 2026-11-29 (Zed): the unhide notice arrives after the timed re-reads
/// gave up. It reads again; the resolved answer switches.
#[test]
fn a_sign_of_the_undecided_active_application_reads_again_and_its_answer_switches() {
    let count = {
        let (mut world, _, files) = dialog_world();
        signs(&mut world, files).len()
    };
    for index in 0..count {
        let (mut world, _, files) = undecided_browser();
        let browser = files.application();
        let sign = signs(&mut world, files).swap_remove(index);
        let effects = world.send(sign);
        assert_eq!(focus_reads(&effects, browser), 1, "sign {index}: {effects:?}");
        focus_read(&mut world, browser, FocusOutcome::Resolved(files));
        assert!(
            world.ws("files").visible && !world.ws("term").visible,
            "sign {index}"
        );
        assert_eq!(world.state.focus.window, Some(files));
        assert_eq!(world.state.pending_focus.reread, None);
        // Decided: a later sign reads nothing.
        let sign = signs(&mut world, files).swap_remove(index);
        assert_eq!(focus_reads(&world.send(sign), browser), 0, "sign {index}");
    }
}

/// A burst of signs while a read is in flight issues no read; the read's
/// `Unresolved` answer reads once more at once. Without a sign, it does not.
#[test]
fn signs_during_an_in_flight_read_are_one_read_after_its_unresolved_answer() {
    let (mut world, _, files) = dialog_world();
    let browser = files.application();
    assert_eq!(focus_reads(&world.send(Input::Activated(browser)), browser), 1);
    for sign in signs(&mut world, files) {
        assert_eq!(focus_reads(&world.send(sign), browser), 0, "in flight");
    }
    let stamp = world.feed.stamp;
    let effects = world.send(Input::Completion {
        stamp,
        result: CompletionResult::Focus(browser, FocusOutcome::Unresolved),
    });
    assert_eq!(focus_reads(&effects, browser), 1, "one read for the burst");
    assert_eq!(
        focus_reads(&world.send(Input::RereadFocus(browser)), browser),
        0,
        "never a second read in flight"
    );
    let effects = world.send(Input::Completion {
        stamp,
        result: CompletionResult::Focus(browser, FocusOutcome::Unresolved),
    });
    assert_eq!(focus_reads(&effects, browser), 0, "no sign: the backoff decides");
    // A burst while nothing is in flight is one read too.
    let reads: usize = signs(&mut world, files)
        .into_iter()
        .map(|sign| focus_reads(&world.send(sign), browser))
        .sum();
    assert_eq!(reads, 1);
}

/// Signs of an application that is not active, or whose focus is decided
/// (resolved, or unmanaged for a dialog), issue nothing.
#[test]
fn signs_of_a_background_or_decided_application_read_nothing() {
    // No longer active: another activation decided.
    let (mut world, term, files) = undecided_browser();
    let browser = files.application();
    world.send(Input::Activated(term.application()));
    for sign in signs(&mut world, files) {
        assert_eq!(focus_reads(&world.send(sign), browser), 0);
    }
    assert!(world.ws("term").visible);
    // An intent decides too.
    let (mut world, _, files) = undecided_browser();
    world.intent(Intent::FocusWorkspace("term".to_owned()));
    for sign in signs(&mut world, files) {
        assert_eq!(focus_reads(&world.send(sign), browser), 0);
    }
    // Never activated: a background application.
    let (mut world, _, files) = dialog_world();
    for sign in signs(&mut world, files) {
        assert_eq!(focus_reads(&world.send(sign), browser), 0);
    }
    assert!(world.ws("term").visible);
    // Unmanaged: the dialog rule holds, no read and no switch.
    let (mut world, _, files) = dialog_world();
    activate_for_dialog(&mut world, files);
    for sign in signs(&mut world, files) {
        assert_eq!(focus_reads(&world.send(sign), browser), 0);
    }
    assert!(world.ws("term").visible && !world.ws("files").visible);
}

// ------------------------------------------------------- background focus

/// Terminal is frontmost on `term`; the browser, in the background on hidden
/// `files`, reports a focus change of its own (Finder unhiding itself after
/// Empty Trash). Nothing switches. Its activation does not switch either: the
/// focus read's answer does (also the Cmd-Tab case where the focus notice
/// arrives before the activation notice).
#[test]
fn a_background_focus_never_switches_and_the_activation_read_decides() {
    let (mut world, term, files) = dialog_world();
    let browser = files.application();
    let before = world.requirement();
    world.focus(files);
    assert!(world.ws("term").visible && !world.ws("files").visible);
    assert_eq!(world.state.focus.window, Some(term));
    assert_eq!(world.state.focus.workspace, Some(world.ws("term").id));
    assert_eq!(world.requirement(), before, "no visibility change");

    let effects = world.send(Input::Activated(browser));
    assert_eq!(focus_reads(&effects, browser), 1);
    assert!(
        world.ws("term").visible && !world.ws("files").visible,
        "no switch before the read answers"
    );
    assert_eq!(world.state.focus.window, Some(term));
    focus_read(&mut world, browser, FocusOutcome::Resolved(files));
    assert!(world.ws("files").visible && !world.ws("term").visible);
    assert_eq!(world.state.focus.window, Some(files));
}

/// The Finder Empty Trash case again: a stale background focus of its browser
/// window, then an activation for the confirmation dialog. Nothing switches
/// and the unmanaged mark is set.
#[test]
fn a_stale_background_focus_never_switches_an_activation_for_a_dialog() {
    let (mut world, term, files) = dialog_world();
    let browser = files.application();
    world.focus(files);
    world.send(Input::Activated(browser));
    assert!(world.ws("term").visible && !world.ws("files").visible);
    focus_read(&mut world, browser, FocusOutcome::Unmanaged);
    assert!(world.ws("term").visible && !world.ws("files").visible);
    assert_eq!(world.state.focus.window, Some(term));
    assert_eq!(world.state.pending_focus.unmanaged, Some(browser));
}

#[test]
fn the_frontmost_application_moving_focus_between_its_windows_is_followed() {
    let mut world = World::new(
        Some(serde_json::json!({"workspaces": [
            {"name": "term", "rules": [{"title": "shell"}]},
            {"name": "files", "rules": [{"title": "logs"}]},
        ]})),
        false,
    );
    world.enable();
    let shell = world.add(3, 1, "shell", 0.0);
    let logs = world.add(3, 2, "logs", 0.0);
    world.focus(shell);
    world.send(Input::Activated(shell.application()));
    assert!(world.ws("term").visible);
    world.focus(logs);
    assert!(world.ws("files").visible && !world.ws("term").visible);
    assert_eq!(world.state.focus.window, Some(logs));
}

/// A background focus of a window not tracked yet is read and adopted, and
/// does not switch on adoption; the activation's read decides.
#[test]
fn an_adopted_background_focus_is_not_followed() {
    let (mut world, term, _) = dialog_world();
    let fresh = world.feed.token(2, 2);
    world.focus(fresh);
    world.add(2, 2, "browser 2", 900.0);
    assert!(world.ws("term").visible && !world.ws("files").visible);
    assert_eq!(world.state.focus.window, Some(term));
    world.send(Input::Activated(fresh.application()));
    assert!(world.ws("term").visible, "no switch before the read answers");
    focus_read(&mut world, fresh.application(), FocusOutcome::Resolved(fresh));
    assert!(world.ws("files").visible);
    assert_eq!(world.state.focus.window, Some(fresh));
}

/// With no frontmost application known, a focus is followed as before.
#[test]
fn a_focus_without_a_known_frontmost_application_is_followed() {
    let (mut world, _, files) = dialog_world();
    world.send(Input::Lifecycle {
        kind: LifecycleKind::Terminated,
        info: info(3, "com.term", "Terminal"),
    });
    assert_eq!(world.state.active_application, None);
    world.focus(files);
    assert!(world.ws("files").visible);
    assert_eq!(world.state.focus.window, Some(files));
}

// ------------------------------------------ forced-visible parking (part 01)

mod parking {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::parking::{self as park, parked_set};
    use crate::visibility::{HideEvidence, Ledger, LedgerFact, Planned, Report};
    use crate::workspaces::ForcedTrigger;

    fn forced(world: &World, application: ApplicationId) -> Option<ForcedTrigger> {
        world.requirement().app(application).and_then(|app| app.forced)
    }

    fn facts(application: ApplicationId, fact: LedgerFact) -> BTreeMap<ApplicationId, LedgerFact> {
        BTreeMap::from([(application, fact)])
    }

    /// Browser forced visible by its unmanaged dialog, its window parked.
    fn parked_world() -> (World, WindowInstance, WindowInstance) {
        let (mut world, term, files) = dialog_world();
        activate_for_dialog(&mut world, files);
        let changes = park::update(&mut world.state);
        assert_eq!(changes.parked, vec![files]);
        (world, term, files)
    }

    fn snapshot_read(world: &mut World, token: WindowInstance, frame: Rect) {
        let stamp = world.feed.stamp;
        let mut snap = snapshot(token, "browser", 201);
        snap.frame = frame_read(frame.x, frame.y, frame.width, frame.height);
        world.send(Input::Completion {
            stamp,
            result: CompletionResult::Snapshot(token, SnapshotOutcome::Snapshot(Box::new(snap))),
        });
    }

    fn geometry(world: &mut World, token: WindowInstance, frame: Rect) {
        let stamp = world.feed.stamp;
        world.send(Input::Completion {
            stamp,
            result: CompletionResult::Geometry(token, frame),
        });
    }

    // ------------------------------------------------------------ trigger

    #[test]
    fn the_unmanaged_mark_forces_the_front_application() {
        let (mut world, _, files) = dialog_world();
        activate_for_dialog(&mut world, files);
        assert_eq!(
            forced(&world, files.application()),
            Some(ForcedTrigger::UnmanagedFront)
        );
    }

    #[test]
    fn the_mark_without_the_application_active_does_not_force() {
        let (mut world, term, files) = dialog_world();
        activate_for_dialog(&mut world, files);
        world.state.active_application = Some(term.application());
        assert_eq!(forced(&world, files.application()), None);
    }

    #[test]
    fn ledger_facts_force_through_the_suppression_ambiguous_and_observed_shown() {
        let (mut world, _, files) = dialog_world();
        let browser = files.application();
        assert_eq!(
            forced(&world, browser),
            None,
            "no fact: never forced through the ledger"
        );
        let cases = [
            (
                LedgerFact {
                    suppressed: true,
                    ..LedgerFact::default()
                },
                Some(ForcedTrigger::ShownOutside),
            ),
            (
                LedgerFact {
                    ambiguous: true,
                    hide_pending: true,
                    ..LedgerFact::default()
                },
                Some(ForcedTrigger::Ambiguous),
            ),
            (LedgerFact::default(), Some(ForcedTrigger::ObservedShown)),
            (
                LedgerFact {
                    confirming: true,
                    ..LedgerFact::default()
                },
                None,
            ),
        ];
        for (fact, expected) in cases {
            world.state.set_ledger_facts(facts(browser, fact));
            assert_eq!(forced(&world, browser), expected, "{fact:?}");
        }
    }

    #[test]
    fn a_needed_application_and_the_host_finder_are_never_forced() {
        let (mut world, term, _) = dialog_world();
        let finder = app(9);
        let suppressed = LedgerFact {
            suppressed: true,
            ..LedgerFact::default()
        };
        let mut all = facts(term.application(), suppressed);
        all.insert(finder, suppressed);
        world.state.set_ledger_facts(all);
        world.state.active_application = Some(term.application());
        world.state.pending_focus.unmanaged = Some(term.application());
        let requirement = world.requirement();
        assert_eq!(requirement.app(term.application()).and_then(|a| a.forced), None);
        let host = requirement.app(finder).expect("finder host");
        assert!(host.host && host.forced.is_none(), "{host:?}");
    }

    #[test]
    fn a_plain_workspace_switch_is_never_forced_through_observed_shown() {
        let (mut world, _, files) = dialog_world();
        let browser = files.application();
        let now = Instant::now();
        let mut ledger = Ledger::default();
        let planned = ledger.plan(&world.requirement(), &|_| true, true, now);
        assert!(planned.contains(&Planned::Hide(browser)), "{planned:?}");
        // The hide planned this turn.
        world
            .state
            .set_ledger_facts(facts(browser, ledger.fact(browser, &planned, now)));
        assert_eq!(forced(&world, browser), None);
        // The confirmation wait.
        ledger.apply(Report::Hide(browser, HideEvidence::Sent));
        let later = now + Duration::from_millis(500);
        world.state.set_ledger_facts(facts(browser, ledger.fact(browser, &[], later)));
        assert_eq!(forced(&world, browser), None);
    }

    #[test]
    fn an_active_application_with_a_focus_read_in_flight_is_never_forced() {
        let (mut world, _, files) = dialog_world();
        let browser = files.application();
        world.state.set_ledger_facts(facts(browser, LedgerFact {
            suppressed: true,
            ..LedgerFact::default()
        }));
        world.state.active_application = Some(browser);
        world.state.pending_focus.unmanaged = Some(browser);
        world.state.pending_focus.inflight.insert(browser);
        assert_eq!(forced(&world, browser), None);
    }

    /// Live 2026-11-29: the activated application's read is in flight (slow,
    /// under load) when its unhide reads it shown: neither the suppression
    /// (b) nor a hide wanted (c) forces it. Not active, it is forced.
    #[test]
    fn an_active_application_whose_focus_read_is_in_flight_is_not_forced_by_the_ledger() {
        let (mut world, _, files) = dialog_world();
        let browser = files.application();
        for fact in [
            LedgerFact {
                suppressed: true,
                ..LedgerFact::default()
            },
            LedgerFact::default(),
        ] {
            world.state.set_ledger_facts(facts(browser, fact));
            world.state.active_application = Some(browser);
            world.state.pending_focus.inflight.insert(browser);
            assert_eq!(forced(&world, browser), None, "{fact:?}");
            world.state.pending_focus.inflight.clear();
            world.state.active_application = None;
            assert!(forced(&world, browser).is_some(), "{fact:?}");
        }
    }

    /// An unresolved read leaves no read in flight while its re-read waits:
    /// the application is still deciding, and (b) and (c) wait for it.
    #[test]
    fn an_active_application_waiting_for_a_focus_re_read_is_not_forced_by_the_ledger() {
        let (mut world, term, files) = dialog_world();
        let browser = files.application();
        world.state.set_ledger_facts(facts(browser, LedgerFact {
            suppressed: true,
            ..LedgerFact::default()
        }));
        world.state.active_application = Some(browser);
        world.state.pending_focus.reread = Some((browser, world.state.sequence));
        assert_eq!(forced(&world, browser), None);
        // Another application's re-read does not shield it.
        world.state.pending_focus.reread = Some((term.application(), world.state.sequence));
        assert_eq!(forced(&world, browser), Some(ForcedTrigger::ShownOutside));
        // Nor does it shield an application that is not active.
        world.state.pending_focus.reread = Some((browser, world.state.sequence));
        world.state.active_application = Some(term.application());
        assert_eq!(forced(&world, browser), Some(ForcedTrigger::ShownOutside));
    }

    #[test]
    fn an_abandoned_hide_while_the_application_reads_shown_is_forced() {
        let (mut world, _, files) = dialog_world();
        let browser = files.application();
        let mut ledger = Ledger::default();
        ledger.seed_abandoned(browser);
        let fact = ledger.fact(browser, &[], Instant::now());
        assert!(!fact.hide_work(), "{fact:?}");
        world.state.set_ledger_facts(facts(browser, fact));
        assert_eq!(forced(&world, browser), Some(ForcedTrigger::ObservedShown));
    }

    // ---------------------------------------------------------------- set

    #[test]
    fn the_set_excludes_a_dialog_a_minimized_window_and_a_visible_workspace() {
        let (mut world, term, files) = dialog_world();
        // The dialog: an unmanaged (too small) AXDialog of the browser.
        let dialog = world.feed.token(2, 9);
        let mut snap = snapshot(dialog, "Empty Trash?", 299);
        snap.subrole = AxReading::Value("AXDialog".to_owned());
        snap.frame = frame_read(500.0, 300.0, 300.0, 150.0);
        let input = world.feed.input(WindowEventKind::Snapshot {
            snapshot: snap,
            origin: SnapshotOrigin::Created,
        });
        world.send(input);
        assert!(
            world.state.excluded.contains_key(&dialog),
            "the dialog is unmanaged"
        );
        let minimized = world.add(2, 2, "minimized", 0.0);
        world.state.windows.get_mut(&minimized).expect("tracked").observed.minimized = true;
        let shown = world.add(2, 3, "on term", 0.0);
        activate_for_dialog(&mut world, files);
        // Move `shown` onto the visible workspace by hand: the set is decided
        // from the requirement this test pins as forced.
        let term_ws = world.ws("term").id;
        for ws in &mut world.state.workspaces {
            ws.order.retain(|t| *t != shown);
            if ws.id == term_ws {
                ws.order.push(shown);
            }
        }
        world.state.windows.get_mut(&shown).expect("tracked").desired.workspace = Some(term_ws);
        let mut requirement = world.requirement();
        for app in &mut requirement.apps {
            if app.application == files.application() {
                app.forced = Some(ForcedTrigger::UnmanagedFront);
            }
        }
        let set = parked_set(&world.state, &requirement);
        assert_eq!(set.keys().copied().collect::<Vec<_>>(), vec![files]);
        assert!(!set.contains_key(&term));
    }

    // ---------------------------------------------------- end conditions

    #[test]
    fn a_hidden_observation_releases_with_a_restore_to_home() {
        let (mut world, _, files) = parked_world();
        world.send(Input::Lifecycle {
            kind: LifecycleKind::Hidden,
            info: info(2, "com.browser", "Browser"),
        });
        let changes = park::update(&mut world.state);
        assert_eq!(changes.released, vec![(files, ReleaseCause::Hidden)]);
        assert!(world.state.parking.records.is_empty());
        let restore = &world.state.parking.restores[&files];
        assert_eq!(restore.home, Rect::new(10.0, 10.0, 800.0, 600.0));
        assert!(world.requirement().app(files.application()).expect("browser").restore_pending);
    }

    #[test]
    fn revealing_the_workspace_releases() {
        let (mut world, _, files) = parked_world();
        world.intent(Intent::FocusWorkspace("files".into()));
        let changes = park::update(&mut world.state);
        assert_eq!(changes.released, vec![(files, ReleaseCause::Revealed)]);
    }

    #[test]
    fn moving_the_window_to_a_visible_workspace_releases() {
        let (mut world, _, files) = parked_world();
        let term_ws = world.ws("term").id;
        for ws in &mut world.state.workspaces {
            ws.order.retain(|t| *t != files);
            if ws.id == term_ws {
                ws.order.push(files);
            }
        }
        world.state.windows.get_mut(&files).expect("tracked").desired.workspace = Some(term_ws);
        let changes = park::update(&mut world.state);
        assert_eq!(changes.released, vec![(files, ReleaseCause::Revealed)]);
    }

    #[test]
    fn a_close_and_a_termination_drop_the_record() {
        let (mut world, _, files) = parked_world();
        let input = world.feed.change(files, WindowChange::Destroyed);
        world.send(input);
        let changes = park::update(&mut world.state);
        assert_eq!(changes.dropped, vec![files]);
        assert!(world.state.parking.records.is_empty() && world.state.parking.restores.is_empty());

        let (mut world, _, files) = parked_world();
        world.send(Input::Lifecycle {
            kind: LifecycleKind::Terminated,
            info: info(2, "com.browser", "Browser"),
        });
        let changes = park::update(&mut world.state);
        assert_eq!(changes.dropped, vec![files]);
    }

    #[test]
    fn a_reload_keeps_records_and_a_removed_workspace_releases_its_windows() {
        let (mut world, _, files) = parked_world();
        world.reload(serde_json::json!({"workspaces": [
            {"name": "term", "rules": [{"app_id": "com.term"}]},
            {"name": "files", "rules": [{"app_id": "com.browser"}]},
            {"name": "extra"},
        ]}));
        let changes = park::update(&mut world.state);
        assert!(
            changes.released.is_empty() && changes.dropped.is_empty(),
            "{changes:?}"
        );
        assert!(world.state.parking.records.contains_key(&files));
        // `files` removed: its window moves to the visible workspace.
        world.reload(serde_json::json!({"workspaces": [
            {"name": "term", "rules": [{"app_id": "com.term"}]},
        ]}));
        let changes = park::update(&mut world.state);
        assert_eq!(changes.released, vec![(files, ReleaseCause::Revealed)]);
    }

    #[test]
    fn the_mark_ending_while_visible_keeps_the_windows_parked() {
        let (mut world, term, files) = parked_world();
        world.send(Input::Activated(term.application()));
        assert_eq!(world.state.pending_focus.unmanaged, None);
        let changes = park::update(&mut world.state);
        assert_eq!(changes, park::ParkChanges::default());
        assert!(world.state.parking.records.contains_key(&files));
    }

    #[test]
    fn becoming_needed_keeps_parked_windows_and_the_conflict_is_not_counted() {
        let (mut world, _, files) = parked_world();
        // A new browser window lands on the visible workspace.
        let other = world.add(2, 2, "new", 0.0);
        let term_ws = world.ws("term").id;
        for ws in &mut world.state.workspaces {
            ws.order.retain(|t| *t != other);
            if ws.id == term_ws {
                ws.order.push(other);
            }
        }
        world.state.windows.get_mut(&other).expect("tracked").desired.workspace = Some(term_ws);
        let requirement = world.requirement();
        assert!(requirement.needed(files.application()));
        assert!(
            !requirement.conflicts.iter().any(|c| c.application == files.application()
                && c.kind == ConflictKind::InactiveWindowsStayVisible),
            "{:?}",
            requirement.conflicts
        );
        let changes = park::update(&mut world.state);
        assert!(changes.released.is_empty(), "{changes:?}");
        assert!(world.state.parking.records.contains_key(&files));
    }

    // --------------------------------------------------------------- home

    #[test]
    fn home_is_captured_before_the_first_park_and_never_follows_echoes() {
        let (mut world, _, files) = parked_world();
        let home = Rect::new(10.0, 10.0, 800.0, 600.0);
        let record = world.state.parking.records[&files].clone();
        assert_eq!(record.home, home);
        // The park echo, then a readback macOS clamped back on screen.
        geometry(&mut world, files, record.park);
        snapshot_read(&mut world, files, Rect::new(1880.0, 1040.0, 800.0, 600.0));
        park::update(&mut world.state);
        assert_eq!(world.state.parking.records[&files].home, home);
        assert_eq!(world.state.diagnostics.park_echoes_ignored, 2);
    }

    // ---------------------------------------------------------- isolation

    // A parked read larger than the target: `minimum_tests`
    // (`growth_of_a_parked_window_teaches_no_minimum`).
    #[test]
    fn parked_frames_record_no_user_span_or_external_deviation() {
        let (mut world, _, files) = parked_world();
        let before = world.state.frames.records.get(&files).cloned();
        let frame = Rect::new(1900.0, 1000.0, 800.0, 600.0);
        frames::note_user_span(&mut world.state, &[(files, frame, frame)]);
        frames::force_deviating(&mut world.state, &[files]);
        frames::reset_externals(&mut world.state, &[files]);
        assert_eq!(world.state.frames.records.get(&files).cloned(), before);
    }

    #[test]
    fn a_drag_over_a_restoring_window_starts_no_gesture() {
        let (mut world, _, files) = parked_world();
        world.intent(Intent::FocusWorkspace("files".into()));
        park::update(&mut world.state);
        assert!(world.state.parking.restores.contains_key(&files));
        world.state.drag.button_held = Some(true);
        geometry(&mut world, files, Rect::new(400.0, 300.0, 800.0, 600.0));
        assert!(world.state.drag.gesture.is_none());
    }

    #[test]
    fn parking_never_writes_ratios_floating_or_pinned() {
        let (mut world, _, files) = dialog_world();
        let ratios: Vec<_> = world.state.workspaces.iter().map(|ws| ws.ratios.clone()).collect();
        let desired = world.state.windows[&files].desired;
        let pinned = world.state.frames.pinned.clone();
        activate_for_dialog(&mut world, files);
        park::update(&mut world.state);
        world.intent(Intent::FocusWorkspace("files".into()));
        park::update(&mut world.state);
        let after: Vec<_> = world.state.workspaces.iter().map(|ws| ws.ratios.clone()).collect();
        assert_eq!(after, ratios);
        assert_eq!(world.state.windows[&files].desired.floating, desired.floating);
        assert_eq!(world.state.frames.pinned, pinned);
    }

    #[test]
    fn restore_echoes_are_absorbed_and_the_next_reveal_write_is_ordinary() {
        let (mut world, _, files) = parked_world();
        world.intent(Intent::FocusWorkspace("files".into()));
        park::update(&mut world.state);
        let echo = Rect::new(1919.0, 1079.0, 800.0, 600.0);
        geometry(&mut world, files, echo);
        assert_eq!(world.state.diagnostics.park_echoes_ignored, 1);
        // Part 02 settles the restore; the planner's frames are ordinary again.
        park::restore_settled(&mut world.state, files);
        let planned = Rect::new(0.0, 25.0, 1920.0, 1055.0);
        geometry(&mut world, files, planned);
        assert_eq!(world.state.diagnostics.park_echoes_ignored, 1);
        assert_eq!(world.state.windows[&files].observed.frame, Some(planned));
        let record = world.state.frames.records.get(&files);
        assert!(record.is_none_or(|r| r.user_span.is_none()), "{record:?}");
    }
}

// ------------------------------------- forced-visible parking writes (part 02)

mod park_writes {
    use stache_macos::windows::NotIssuedReason;

    use super::*;
    use crate::workspaces::ForcedTrigger;

    /// Every frame write of `effects` with whether it animates.
    fn frame_writes(effects: &[Effect]) -> Vec<(WindowInstance, u64, Rect, bool)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::WriteFrame {
                    window,
                    plan_sequence,
                    target,
                    animate,
                    ..
                } => Some((*window, *plan_sequence, *target, *animate)),
                _ => None,
            })
            .collect()
    }

    fn refuse(world: &mut World, window: WindowInstance, plan: u64) -> Vec<Effect> {
        let stamp = world.feed.stamp;
        let revision = world.state.config_revision;
        world.send(Input::Completion {
            stamp,
            result: CompletionResult::Frame {
                window,
                plan_sequence: plan,
                revision,
                outcome: WindowActionOutcome::NotIssued(NotIssuedReason::Cancelled),
            },
        })
    }

    /// The browser's dialog is up; its two windows on hidden `files` are
    /// parked by one step (the dialog's transition).
    fn parked() -> (World, WindowInstance, WindowInstance, Vec<Effect>) {
        let (mut world, _, files) = dialog_world();
        let second = world.add(2, 2, "second", 100.0);
        activate_for_dialog(&mut world, files);
        let (fx, changes) = world.state.park_step();
        assert_eq!(changes.parked, vec![files, second]);
        (world, files, second, fx)
    }

    #[test]
    fn each_parked_window_gets_one_direct_write_outside_the_planner() {
        let (world, files, second, fx) = parked();
        let writes = frame_writes(&fx);
        assert_eq!(writes.len(), 2, "one park write per window, none for the dialog");
        for (window, plan, target, animate) in writes {
            assert!(window == files || window == second);
            assert!(!animate, "a park write is never animated");
            let record = &world.state.parking.records[&window];
            assert_eq!(target, record.park);
            let attempt = record.attempt.as_ref().expect("its own attempt");
            assert!(attempt.corrective && !attempt.animated && attempt.in_flight());
            assert_eq!(attempt.plan_sequence, plan);
            assert!(
                world.state.frames.records.get(&window).is_none_or(|r| r.attempt.is_none()),
                "never `records.attempt`"
            );
        }
        assert_eq!(world.state.diagnostics.parks, 2);
        assert_eq!(
            world.state.parking.triggers.get(&files.application()),
            Some(&ForcedTrigger::UnmanagedFront)
        );
    }

    #[test]
    fn a_park_in_flight_is_not_written_twice() {
        let (mut world, _, files) = dialog_world();
        activate_for_dialog(&mut world, files);
        let (fx, _) = world.state.park_step();
        assert_eq!(frame_writes(&fx).len(), 1);
        // A second step issues nothing more for a write in flight.
        let (fx, _) = world.state.park_step();
        assert!(frame_writes(&fx).is_empty());
    }

    #[test]
    fn nothing_is_parked_without_frame_authority() {
        let (mut world, _, files) = dialog_world();
        activate_for_dialog(&mut world, files);
        world.send(Input::FrameWrites(false));
        let (fx, changes) = world.state.park_step();
        assert!(fx.is_empty() && changes.parked.is_empty());
        assert!(world.state.parking.records.is_empty());
    }

    #[test]
    fn a_landed_park_reads_parked_and_counts_nothing_failed() {
        let (mut world, files, _, fx) = parked();
        let (_, plan, target, _) = frame_writes(&fx)[0];
        let more = world.ack(files, plan, target);
        assert!(frame_writes(&more).is_empty());
        let record = &world.state.parking.records[&files];
        assert!(record.failed.is_none() && !record.retried);
        assert!(!record.attempt.as_ref().expect("attempt").in_flight());
        assert_eq!(world.state.diagnostics.park_failures, 0);
        assert_eq!(world.state.diagnostics.park_clamped, 0);
    }

    #[test]
    fn a_rejected_park_is_retried_once_then_failed_and_the_others_stay_parked() {
        let (mut world, files, second, fx) = parked();
        let plan = frame_writes(&fx).iter().find(|w| w.0 == files).expect("write").1;
        // Rejected: one retry in the same transition.
        let retry = frame_writes(&refuse(&mut world, files, plan));
        assert_eq!(retry.len(), 1, "{retry:?}");
        assert_eq!(retry[0].0, files);
        assert!(world.state.parking.records[&files].retried);
        // Rejected again: failed with the reason, no more writes.
        let more = refuse(&mut world, files, retry[0].1);
        assert!(frame_writes(&more).is_empty());
        let failed = world.state.parking.records[&files].failed.clone().expect("failed");
        assert!(failed.contains("Cancelled"), "{failed}");
        assert_eq!(world.state.diagnostics.park_failures, 1);
        // The other window is untouched, and no step re-issues the failed one.
        let other = &world.state.parking.records[&second];
        assert!(
            other.failed.is_none() && other.attempt.as_ref().is_some_and(FrameAttempt::in_flight)
        );
        let (fx, _) = world.state.park_step();
        assert!(frame_writes(&fx).is_empty());
        // No hide while the mark holds: the browser is not even wanted hidden
        // through rehide yet.
        let browser = world.requirement().app(files.application()).cloned().expect("browser");
        assert!(!browser.rehide, "{browser:?}");
    }

    #[test]
    fn a_clamped_readback_counts_and_is_retried() {
        let (mut world, files, _, fx) = parked();
        let plan = frame_writes(&fx).iter().find(|w| w.0 == files).expect("write").1;
        // macOS kept the window well on screen.
        let retry = frame_writes(&world.ack(files, plan, Rect::new(1700.0, 900.0, 800.0, 600.0)));
        assert_eq!(world.state.diagnostics.park_clamped, 1);
        assert_eq!(retry.len(), 1, "{retry:?}");
    }

    #[test]
    fn the_mark_ending_with_parked_windows_asks_for_the_rehide() {
        let (mut world, files, _, _) = parked();
        let term = world.state.windows.keys().copied().find(|t| t.application() == app(3));
        world.send(Input::Activated(term.expect("terminal").application()));
        assert_eq!(world.state.pending_focus.unmanaged, None);
        let browser = world.requirement().app(files.application()).cloned().expect("browser");
        assert!(browser.rehide && browser.hide_wanted, "{browser:?}");
        // Still parked: the restore follows the hide.
        let (fx, changes) = world.state.park_step();
        assert!(changes.released.is_empty() && frame_writes(&fx).is_empty());
    }

    #[test]
    fn a_restore_after_a_hide_goes_out_only_once_the_hide_is_confirmed() {
        let (mut world, files, second, _) = parked();
        // Our hide is in flight: the runtime already owns the application.
        world.state.set_owned_hidden([files.application()].into());
        let (fx, changes) = world.state.park_step();
        assert_eq!(changes.released.len(), 2);
        assert!(
            frame_writes(&fx).is_empty(),
            "nothing at a visible position while it shows"
        );
        assert!(world.requirement().app(files.application()).expect("browser").restore_pending);
        // The hidden observation confirms it: the restores go out.
        world.send(Input::Lifecycle {
            kind: LifecycleKind::Hidden,
            info: info(2, "com.browser", "Browser"),
        });
        let (fx, _) = world.state.park_step();
        let writes = frame_writes(&fx);
        assert_eq!(writes.len(), 2, "{writes:?}");
        for (window, plan, target, animate) in writes {
            assert!(!animate);
            assert_eq!(target, world.state.parking.restores[&window].home);
            world.ack(window, plan, target);
        }
        assert!(!world.requirement().app(files.application()).expect("browser").restore_pending);
        assert_eq!(world.state.diagnostics.restores, 2);
        world.state.restore_settled(files);
        world.state.restore_settled(second);
        assert!(world.state.parking.restores.is_empty());
    }

    #[test]
    fn a_reveal_restores_to_home_and_a_superseded_restore_has_landed() {
        let (mut world, files, _, fx) = parked();
        let plan = frame_writes(&fx).iter().find(|w| w.0 == files).expect("write").1;
        world.ack(files, plan, world.state.parking.records[&files].park);
        let home = world.state.parking.records[&files].home;
        world.intent(Intent::FocusWorkspace("files".into()));
        let (fx, _) = world.state.park_step();
        let restore = frame_writes(&fx).into_iter().find(|w| w.0 == files).expect("restore");
        assert_eq!(restore.2, home, "a restore writes `home`");
        assert!(!restore.3);
        // The planner's reveal write superseded it before it was sent.
        let stamp = world.feed.stamp;
        let revision = world.state.config_revision;
        world.send(Input::Completion {
            stamp,
            result: CompletionResult::Frame {
                window: files,
                plan_sequence: restore.1,
                revision,
                outcome: WindowActionOutcome::NotIssued(NotIssuedReason::Superseded),
            },
        });
        let record = &world.state.parking.restores[&files];
        assert!(record.failed.is_none() && !record.unacknowledged(), "{record:?}");
    }

    #[test]
    fn status_lists_the_parked_application_and_its_counters() {
        let (world, files, _, _) = parked();
        let snapshot = world.state.snapshot();
        assert_eq!(snapshot.parking.len(), 1);
        assert_eq!(snapshot.parking[0].application, files.application());
        assert_eq!(snapshot.parking[0].windows, 2);
        let status = crate::status::parking_status(&snapshot);
        assert_eq!(status.active[0].name, "Browser");
        assert_eq!(status.active[0].trigger, "unmanagedFront");
        assert_eq!(status.parks, 2);
    }
}

// ------------------------- forced-visible parking: lifecycle and displays (03)

mod park_lifecycle {
    use stache_macos::applications::DisplayRect;

    use super::*;

    fn frame_writes(effects: &[Effect]) -> Vec<(WindowInstance, u64, Rect)> { writes(effects) }

    /// Adds an enumerated (pre-existing) window of application `n` at `frame`.
    fn add_at(world: &mut World, n: u64, serial: u64, frame: Rect) -> WindowInstance {
        let token = world.feed.token(n, serial);
        let mut snap = snapshot(token, "w", u32::try_from(n * 100 + serial).unwrap_or(1));
        snap.frame = frame_read(frame.x, frame.y, frame.width, frame.height);
        let input = world.feed.input(WindowEventKind::Snapshot {
            snapshot: snap,
            origin: SnapshotOrigin::Enumeration,
        });
        world.send(input);
        token
    }

    /// Answers the relist a display change asks for: every tracked window is
    /// listed again at its current frame and each application completes, so
    /// the planner writes the relayout. Returns the effects.
    fn relist_all(world: &mut World) -> Vec<Effect> {
        let mut effects = Vec::new();
        // Refreshes go out a few at a time: answer each one in flight.
        for _ in 0..8 {
            let inflight: Vec<ApplicationId> =
                world.state.reconcile.inflight.iter().copied().collect();
            if inflight.is_empty() {
                break;
            }
            for application in inflight {
                let windows: Vec<(WindowInstance, Option<u32>, Option<Rect>)> = world
                    .state
                    .windows
                    .values()
                    .filter(|w| w.application == application)
                    .map(|w| (w.token, w.cg_window_id, w.observed.frame))
                    .collect();
                for (token, cg, frame) in windows {
                    let mut snap = snapshot(token, "w", cg.unwrap_or(1));
                    if let Some(f) = frame {
                        snap.frame = frame_read(f.x, f.y, f.width, f.height);
                    }
                    let input = world.feed.input(WindowEventKind::Snapshot {
                        snapshot: snap,
                        origin: SnapshotOrigin::Enumeration,
                    });
                    effects.extend(world.send(input));
                }
                let complete = world.feed.complete(application);
                effects.extend(world.send(complete));
            }
        }
        // The browser is settled: the planner may write its windows now.
        let browser = app(2);
        assert!(
            world.state.unsettled_apps().is_some_and(|apps| !apps.contains(&browser)),
            "{:?}",
            world.state.unsettled_apps()
        );
        effects
    }

    /// Parks `files` (the dialog's transition) and acknowledges the park.
    fn park_and_land(world: &mut World, files: WindowInstance) -> Rect {
        activate_for_dialog(world, files);
        let (fx, changes) = world.state.park_step();
        assert_eq!(changes.parked, vec![files]);
        let (_, plan, target) = frame_writes(&fx)[0];
        world.ack(files, plan, target);
        target
    }

    /// `term` visible on display 1; `files` hidden on display 2 (`side` is the
    /// visible one there), with the browser window on it, parked.
    fn parked_on_display_two() -> (World, WindowInstance, Rect) {
        let mut world = World::new(
            Some(serde_json::json!({"workspaces": [
                {"name": "term", "screen": "main", "rules": [{"app_id": "com.term"}]},
                {"name": "side", "screen": "secondary"},
                {"name": "files", "screen": "secondary", "rules": [{"app_id": "com.browser"}]},
            ]})),
            true,
        );
        world.enable();
        let term = world.add(3, 1, "shell", 0.0);
        let files = world.add(2, 1, "browser", 1920.0);
        world.focus(term);
        world.send(Input::Activated(term.application()));
        assert!(world.ws("side").visible && !world.ws("files").visible);
        assert_eq!(world.ws("files").screen, d(2));
        let park = park_and_land(&mut world, files);
        assert!(park.x >= 3800.0, "parked at display 2's corner: {park:?}");
        (world, files, park)
    }

    #[test]
    fn unplugging_the_park_display_parks_again_on_a_connected_one_with_no_layout_write() {
        let (mut world, files, _) = parked_on_display_two();
        let mut effects = world.send(Input::Displays(Arc::new(crate::test_support::one_display())));
        let target = world.state.frames.desired.get(&files).copied();
        effects.extend(relist_all(&mut world));
        assert!(
            frame_writes(&effects).iter().all(|w| w.0 != files),
            "no layout frame for a parked window: {effects:?}"
        );
        assert_eq!(world.ws("files").screen, d(1), "the workspace fell back to main");
        // The same turn's parking step parks it again on the connected display.
        let (fx, _) = world.state.park_step();
        let repark: Vec<_> = frame_writes(&fx).into_iter().filter(|w| w.0 == files).collect();
        assert_eq!(repark.len(), 1, "{fx:?}");
        let record = &world.state.parking.records[&files];
        assert_eq!(repark[0].2, record.park);
        assert!(
            record.park.x >= 1900.0 && record.park.x < 1920.0 && record.park.y >= 1000.0,
            "display 1's corner, never the gone display: {:?}",
            record.park
        );
        // `home` is the relayout's target for the window.
        assert_eq!(Some(record.home), target);
        assert!(
            record.home.x < 1920.0,
            "home is on the connected display: {:?}",
            record.home
        );
    }

    #[test]
    fn a_relayout_while_parked_writes_no_layout_frame_and_it_stays_parked() {
        let (mut world, _, files) = dialog_world();
        let before = park_and_land(&mut world, files);
        let mut big = display(1, true, Some(60.0), 0.0);
        big.frame = DisplayRect::new(0.0, 0.0, 2560.0, 1440.0);
        big.visible_frame = DisplayRect::new(0.0, 0.0, 2560.0, 1415.0);
        let mut effects = world.send(Input::Displays(Arc::new(DisplayLayout::new(vec![big]))));
        let target = world.state.frames.desired.get(&files).copied();
        assert!(target.is_some(), "the hidden workspace is relaid out");
        // The relist the display change asks for settles; still no layout write.
        effects.extend(relist_all(&mut world));
        assert!(
            frame_writes(&effects).iter().all(|w| w.0 != files),
            "{effects:?}"
        );
        let (fx, changes) = world.state.park_step();
        assert!(changes.released.is_empty(), "it stays parked");
        let record = world.state.parking.records[&files].clone();
        assert_ne!(record.park, before);
        assert!(
            record.park.x >= 2550.0 && record.park.y >= 1400.0,
            "{:?}",
            record.park
        );
        assert_eq!(frame_writes(&fx), vec![(
            files,
            frame_writes(&fx)[0].1,
            record.park
        )]);
        assert_eq!(Some(record.home), target);
        // A later plan never writes the layout to it either.
        let effects = world.send(Input::Relayout);
        assert!(
            frame_writes(&effects).iter().all(|w| w.0 != files),
            "{effects:?}"
        );
        assert!(world.state.parking.records.contains_key(&files));
    }

    #[test]
    fn stop_releases_every_parked_window_and_writes_home_at_once() {
        let (mut world, _, files) = dialog_world();
        let second = world.add(2, 2, "second", 100.0);
        activate_for_dialog(&mut world, files);
        let (fx, _) = world.state.park_step();
        for (window, plan, target) in frame_writes(&fx) {
            world.ack(window, plan, target);
        }
        let homes: BTreeMap<_, _> =
            world.state.parking.records.iter().map(|(t, r)| (*t, r.home)).collect();
        assert_eq!(homes.len(), 2);
        world.send(Input::StopParking(crate::actor::StopAck::new()));
        let (fx, changes) = world.state.park_step();
        assert_eq!(changes.released, vec![
            (files, ReleaseCause::Stopped),
            (second, ReleaseCause::Stopped),
        ]);
        let restores = frame_writes(&fx);
        assert_eq!(restores.len(), 2, "{restores:?}");
        for (window, _, target) in &restores {
            assert_eq!(*target, homes[window], "a stop writes `home`");
        }
        assert_eq!(world.state.restoring_windows(), vec![files, second]);
        // Nothing is parked again while stopping, though the dialog is still up.
        let (fx, changes) = world.state.park_step();
        assert!(changes.parked.is_empty() && frame_writes(&fx).is_empty());
        assert!(world.state.parking.records.is_empty());
    }

    #[test]
    fn stop_sends_a_restore_still_waiting_for_the_hide_confirmation() {
        let (mut world, _, files) = dialog_world();
        let home = park_and_land(&mut world, files);
        let home = {
            let _ = home;
            world.state.parking.records[&files].home
        };
        // Our hide is in flight: the restore waits for its confirmation.
        world.state.set_owned_hidden([files.application()].into());
        let (fx, changes) = world.state.park_step();
        assert_eq!(changes.released, vec![(files, ReleaseCause::Hidden)]);
        assert!(frame_writes(&fx).is_empty());
        world.send(Input::StopParking(crate::actor::StopAck::new()));
        let (fx, _) = world.state.park_step();
        assert_eq!(
            frame_writes(&fx).iter().map(|w| (w.0, w.2)).collect::<Vec<_>>(),
            vec![(files, home)]
        );
    }

    /// The park corner of a 800 x 600 window on the one 1920 x 1080 display.
    const CORNER: Rect = Rect::new(1919.0, 1079.0, 800.0, 600.0);

    #[test]
    fn a_stranded_tiled_window_on_start_is_planned_normally() {
        let mut world = World::new(
            Some(serde_json::json!({"workspaces": [{"name": "term", "screen": "main"}]})),
            false,
        );
        let stranded = add_at(&mut world, 3, 1, CORNER);
        assert!(crate::parking::stranded(&CORNER, &world.state.layout));
        let effects = world.enable();
        let slot = world.state.frames.desired[&stranded];
        assert!(slot.x < 1920.0 && slot.y < 1080.0, "{slot:?}");
        assert!(
            frame_writes(&effects).iter().any(|w| w.0 == stranded && w.2 == slot),
            "{effects:?}"
        );
        assert!(world.state.frames.pinned.is_empty());
    }

    #[test]
    fn a_stranded_floating_window_is_positioned_once_on_reveal() {
        let mut world = World::new(
            Some(serde_json::json!({"workspaces": [
                {"name": "term", "screen": "main", "rules": [{"app_id": "com.term"}]},
                {"name": "files", "screen": "main", "layout": "floating",
                 "rules": [{"app_id": "com.browser"}]},
            ]})),
            false,
        );
        let term = add_at(&mut world, 3, 1, Rect::new(10.0, 10.0, 800.0, 600.0));
        let stranded = add_at(&mut world, 2, 1, CORNER);
        let effects = world.enable();
        world.focus(term);
        assert!(!world.ws("files").visible);
        assert!(
            frame_writes(&effects).iter().all(|w| w.0 != stranded),
            "hidden: untouched"
        );
        assert!(world.state.frames.pinned.is_empty());
        let usable = world.area(1);
        let want = center_frame(&CORNER, &usable).expect("center");
        let effects = world.intent(Intent::FocusWorkspace("files".into()));
        let [(window, plan, target)] = frame_writes(&effects)[..] else {
            panic!("one positioning write, got {effects:?}");
        };
        assert_eq!((window, target), (stranded, want));
        world.ack(window, plan, want);
        // Once: back to the corner (a relaunch while parked), another reveal
        // does not position it again.
        world.intent(Intent::FocusWorkspace("term".into()));
        let stamp = world.feed.stamp;
        world.send(Input::Completion {
            stamp,
            result: CompletionResult::Geometry(stranded, CORNER),
        });
        let effects = world.intent(Intent::FocusWorkspace("files".into()));
        assert!(
            frame_writes(&effects).iter().all(|w| w.0 != stranded),
            "{effects:?}"
        );
    }

    #[test]
    fn a_floating_window_on_screen_is_never_stranded() {
        let layout = crate::test_support::one_display();
        assert!(!crate::parking::stranded(
            &Rect::new(10.0, 10.0, 800.0, 600.0),
            &layout
        ));
        // Off screen, but nowhere near a corner of the display.
        assert!(!crate::parking::stranded(
            &Rect::new(600.0, 1079.0, 800.0, 600.0),
            &layout
        ));
        // Clamped back a little by macOS: still at the corner.
        assert!(crate::parking::stranded(
            &Rect::new(1890.0, 1060.0, 800.0, 600.0),
            &layout
        ));
        // The live clamp: a 1-point column with 52 points of the title bar
        // kept on screen vertically.
        assert!(crate::parking::stranded(
            &Rect::new(1919.0, 1080.0 - 52.0, 800.0, 600.0),
            &layout
        ));
    }
}
