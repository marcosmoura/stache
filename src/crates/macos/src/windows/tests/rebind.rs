//! Rebinding by `CGWindowID`: during a display reconfiguration macOS
//! invalidates a window's AX element and lists the same window (same
//! `CGWindowID`) under a new element. The tracked window keeps its token and
//! moves to the new element; only a window whose id no element lists is retired.

use super::*;

fn changes(events: &[WindowEvent], wanted: WindowChange) -> Vec<WindowInstance> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            WindowEventKind::Window { window, change } if *change == wanted => Some(*window),
            _ => None,
        })
        .collect()
}

fn registered(h: &H, node: NodeId) -> bool {
    h.obs.registrations(500).iter().any(|(held, _)| *held == node)
}

#[test]
fn rebind_an_invalid_element_to_the_listed_element_with_its_window_id() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    h.ax.kill(nodes[0]);
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh, nodes[1]]));

    assert!(matches!(
        h.act(tokens[0], frame(5.0)),
        WindowActionOutcome::Issued { kind: IssuedKind::Applied, .. }
    ));
    let events = h.events();
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    assert_eq!(h.core.tracked_windows(), 2);
    assert!(registered(&h, fresh), "notifications move to the new element");
    assert!(!registered(&h, nodes[0]), "the old registrations are released");
    // The write reached the new element.
    assert!(
        h.ax.calls()
            .iter()
            .any(|call| matches!(call, Call::SetPosition(node, _) if *node == fresh))
    );
}

#[test]
fn rebind_on_element_destroyed_when_the_window_id_is_listed_again() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    h.ax.kill(nodes[0]);
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh]));
    h.obs.inject(500, AxNotification::ElementDestroyed, nodes[0]);
    h.turn();
    assert!(changes(&h.events(), WindowChange::Destroyed).is_empty());
    assert!(registered(&h, fresh) && !registered(&h, nodes[0]));
    assert!(matches!(
        h.act(tokens[0], WindowAction::Raise),
        WindowActionOutcome::Issued { .. }
    ));
    // A later notification of the new element names the same token.
    h.obs.inject(500, AxNotification::WindowMoved, fresh);
    h.turn();
    assert_eq!(changes(&h.events(), WindowChange::Moved), vec![tokens[0]]);
}

#[test]
fn rebind_a_refresh_keeps_the_token_of_a_window_listed_under_a_new_element() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    h.ax.kill(nodes[1]);
    let fresh = window_node(&h.ax, 101);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![nodes[0], fresh]));
    let events = refresh(&mut h, app(1));
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    assert_eq!(
        snapshots(&events).iter().map(|s| s.window).collect::<Vec<_>>(),
        tokens
    );
    assert_eq!(h.core.tracked_windows(), 2, "no second window is minted");
    assert!(registered(&h, fresh) && !registered(&h, nodes[1]));
}

#[test]
fn rebind_nothing_when_no_element_lists_the_window_id() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    h.ax.kill(nodes[0]);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![nodes[1]]));
    h.obs.inject(500, AxNotification::ElementDestroyed, nodes[0]);
    h.turn();
    assert_eq!(changes(&h.events(), WindowChange::Destroyed), vec![tokens[0]]);
    assert_eq!(h.core.tracked_windows(), 1);
    assert!(!registered(&h, nodes[0]));
}

#[test]
fn rebind_misses_yet_a_retired_window_still_listed_by_id_is_adopted_again() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    // The destroy arrives before macOS lists the replacement: retired.
    h.ax.kill(nodes[0]);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![]));
    h.obs.inject(500, AxNotification::ElementDestroyed, nodes[0]);
    h.turn();
    assert_eq!(changes(&h.events(), WindowChange::Destroyed), vec![tokens[0]]);

    // The replacement is listed but cannot be observed yet (AX churn): the
    // listing is unsettled, so the consumer lists again instead of losing it.
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh]));
    h.obs.set_add_error(500, Some(AxError::CannotComplete));
    let events = refresh(&mut h, app(1));
    assert!(kinds(&events).iter().any(|k| matches!(
        k,
        WindowEventKind::EnumerationUnsettled { application, windows: 1 } if *application == app(1)
    )));

    // Once it answers, the next listing adopts it.
    h.obs.set_add_error(500, None);
    let events = refresh(&mut h, app(1));
    let shots = snapshots(&events);
    assert_eq!(shots.len(), 1);
    assert_eq!(shots[0].cg_window_id, Some(100));
    assert_ne!(shots[0].window, tokens[0]);
}

// ---- replaced elements whose old element still answers ------------------------

/// A display change: every window is listed under a new element with its
/// `CGWindowID`, while the old elements still answer (alive, or unreadable).
fn replace_all(h: &H, app_el: NodeId, nodes: &[NodeId]) -> Vec<NodeId> {
    let fresh: Vec<NodeId> = (100..).take(nodes.len()).map(|cg| window_node(&h.ax, cg)).collect();
    h.ax.edit(app_el, |n| n.windows = Ok(fresh.clone()));
    fresh
}

#[test]
fn rebind_every_replaced_element_on_a_listing_whatever_the_old_element_answers() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 3);
    // The old elements stay alive, except one whose reads fail (unknown).
    h.ax.edit(nodes[2], |n| {
        n.strings.insert(WindowString::Role, Err(AxError::CannotComplete));
    });
    let fresh = replace_all(&h, app_el, &nodes);
    let events = refresh(&mut h, app(1));
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    let mut listed: Vec<WindowInstance> = snapshots(&events).iter().map(|s| s.window).collect();
    listed.sort_unstable();
    let mut expected = tokens;
    expected.sort_unstable();
    assert_eq!(listed, expected, "the same tokens, no new window");
    assert_eq!(h.core.tracked_windows(), 3);
    for (old, new) in nodes.iter().zip(&fresh) {
        assert!(registered(&h, *new) && !registered(&h, *old));
    }
}

#[test]
fn rebind_a_write_to_a_window_whose_live_old_element_left_the_listing() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    let fresh = replace_all(&h, app_el, &nodes);
    assert!(matches!(
        h.act(tokens[0], frame(5.0)),
        WindowActionOutcome::Issued { kind: IssuedKind::Applied, .. }
    ));
    assert!(changes(&h.events(), WindowChange::Suspended).is_empty());
    assert!(
        h.ax.calls()
            .iter()
            .any(|call| matches!(call, Call::SetPosition(node, _) if *node == fresh[0]))
    );
}

#[test]
fn rebind_on_a_creation_never_suspends_the_window_it_replaces() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    let fresh = replace_all(&h, app_el, &nodes);
    h.obs.inject(500, AxNotification::WindowCreated, fresh[0]);
    h.turn();
    let events = h.events();
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert!(snapshots(&events).is_empty(), "no second window: {events:?}");
    assert_eq!(h.core.tracked_windows(), 1);
    h.obs.inject(500, AxNotification::WindowMoved, fresh[0]);
    h.turn();
    assert_eq!(changes(&h.events(), WindowChange::Moved), vec![tokens[0]]);
}

#[test]
fn rebind_a_suspended_window_listed_again_under_a_new_element_returns_it() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    // Unlisted while alive: suspended.
    h.ax.edit(app_el, |n| n.windows = Ok(vec![nodes[1]]));
    let events = refresh(&mut h, app(1));
    assert_eq!(changes(&events, WindowChange::Suspended), vec![tokens[0]]);
    // Listed again under a new element with its id: the same token returns.
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh, nodes[1]]));
    let events = refresh(&mut h, app(1));
    let listed: Vec<WindowInstance> = snapshots(&events).iter().map(|s| s.window).collect();
    assert_eq!(listed, tokens, "{events:?}");
    assert_eq!(h.core.tracked_windows(), 2);
    assert!(registered(&h, fresh) && !registered(&h, nodes[0]));
    // No longer refused as suspended.
    assert!(matches!(
        h.act(tokens[0], WindowAction::Raise),
        WindowActionOutcome::Issued { .. }
    ));
}

#[test]
fn rebind_nothing_when_both_live_elements_of_one_id_are_listed() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    let twin = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![nodes[0], twin]));
    let events = refresh(&mut h, app(1));
    let shots = snapshots(&events);
    assert_eq!(shots.len(), 2, "{events:?}");
    assert!(shots.iter().any(|s| s.window != tokens[0]), "a second window");
    assert!(registered(&h, nodes[0]) && registered(&h, twin));
    assert_eq!(h.core.tracked_windows(), 2);
}

#[test]
fn rebind_nothing_for_an_inactive_tab_unlisted_next_to_another_id() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    // A tab switch: the selected tab is another window with another id.
    let other = window_node(&h.ax, 200);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![other]));
    let events = refresh(&mut h, app(1));
    assert_eq!(changes(&events, WindowChange::Suspended), vec![tokens[0]]);
    assert!(registered(&h, nodes[0]), "the inactive tab stays observed");
    assert_eq!(h.core.tracked_windows(), 2);
}

// ---- a lid close (clamshell sleep and dark wake) ----------------------------
//
// While the lid closes, macOS swaps the display layout and back within a few
// seconds, hands out new AX elements and answers reads with `CannotComplete`.
// An `AXObserverAddNotification` that times out may still be applied by the
// application: every later add of that element answers
// `kAXErrorNotificationAlreadyRegistered`. That answer is a registration, not a
// failure; read as one, the element was refused (`NotObservable`/`Gone`) on
// every listing and its window stayed suspended for good.

fn unsettled(events: &[WindowEvent]) -> bool {
    kinds(events)
        .iter()
        .any(|kind| matches!(kind, WindowEventKind::EnumerationUnsettled { .. }))
}

/// The dark wake: adds time out yet are applied natively.
fn dark_wake_adds(h: &H, on: bool) {
    h.obs.set_applied_add_error(500, on.then_some(AxError::CannotComplete));
}

#[test]
fn lid_close_keeps_the_token_through_the_dark_wake_and_rebinds_once_the_listing_reads_cleanly() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    let window = tokens[0];
    // The lid closes: the element dies and a transitional one is listed whose
    // id and frame cannot be read.
    h.ax.kill(nodes[0]);
    let dark = window_node(&h.ax, 100);
    h.ax.unidentify(dark);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![dark]));
    // That listing proves nothing: the write is not issued and the window is
    // not retired, and no token is minted for the transitional element.
    assert!(matches!(
        h.act(window, frame(5.0)),
        WindowActionOutcome::NotIssued(NotIssuedReason::MembershipUnverified(_))
    ));
    assert!(changes(&h.events(), WindowChange::Destroyed).is_empty());
    let events = refresh(&mut h, app(1));
    assert!(snapshots(&events).is_empty(), "{events:?}");
    assert!(unsettled(&events), "{events:?}");

    // The lid opens: the window is listed under a new element with its id
    // while the adds still time out (and are applied). The rebind cannot
    // observe it yet: nothing is suspended or retired, the listing is unsettled.
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh]));
    dark_wake_adds(&h, true);
    let events = refresh(&mut h, app(1));
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    assert!(unsettled(&events), "{events:?}");
    // The listing says why, for the debug log.
    let report = kinds(&events)
        .into_iter()
        .find_map(|kind| match kind {
            WindowEventKind::EnumerationReport { report, .. } => Some(report),
            _ => None,
        })
        .expect("a listing report");
    assert_eq!(report.listed, vec![ListedElement {
        cg_window_id: Some(100),
        outcome: ListedOutcome::Gone,
        claim: Some(ListedClaim::Held(window.serial())),
        register_error: Some(AxError::CannotComplete),
    }]);
    assert!(report.suspended.is_empty());

    // Everything reads cleanly again: the window is rebound under its token
    // and the listing settles (no further relist).
    dark_wake_adds(&h, false);
    let events = refresh(&mut h, app(1));
    assert!(!unsettled(&events), "{events:?}");
    let listed: Vec<WindowInstance> = snapshots(&events).iter().map(|s| s.window).collect();
    assert_eq!(listed, vec![window], "{events:?}");
    assert_eq!(h.core.tracked_windows(), 1);
    assert!(registered(&h, fresh) && !registered(&h, dark));
    assert!(matches!(
        h.act(window, WindowAction::Raise),
        WindowActionOutcome::Issued { .. }
    ));
    // The next listing is settled too.
    assert!(!unsettled(&refresh(&mut h, app(1))));
}

#[test]
fn lid_close_keeps_a_window_whose_new_element_was_registered_by_a_timed_out_add() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    // The old element stays alive but unlisted; the new one is listed while
    // the adds time out (and are applied): not adopted, so nothing leaves.
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh]));
    dark_wake_adds(&h, true);
    let events = refresh(&mut h, app(1));
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert!(unsettled(&events), "{events:?}");

    dark_wake_adds(&h, false);
    let events = refresh(&mut h, app(1));
    assert!(!unsettled(&events), "{events:?}");
    let listed: Vec<WindowInstance> = snapshots(&events).iter().map(|s| s.window).collect();
    assert_eq!(listed, tokens, "{events:?}");
    assert!(registered(&h, fresh) && !registered(&h, nodes[0]));
}

#[test]
fn lid_close_a_reread_of_a_window_whose_new_element_was_registered_by_a_timed_out_add_rebinds() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    h.ax.kill(nodes[0]);
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh]));
    // A creation of the new element arrives while the adds time out.
    dark_wake_adds(&h, true);
    h.obs.inject(500, AxNotification::WindowCreated, fresh);
    h.turn();
    let _ = h.events();
    dark_wake_adds(&h, false);
    // A single read (an activation re-reading a refused window) finds it.
    let window = tokens[0];
    let SnapshotOutcome::Snapshot(shot) = h.run(|reply| Command::Snapshot { window, reply }) else {
        panic!("no snapshot");
    };
    assert_eq!((shot.window, shot.cg_window_id), (window, Some(100)));
    assert!(registered(&h, fresh));
}

// ---- the focused-window read ------------------------------------------------

fn read_focus(h: &mut H, application: ApplicationId) -> FocusOutcome {
    let epoch = h.epoch;
    h.run(|reply| Command::FocusedWindow { epoch, application, reply })
}

#[test]
fn focus_read_of_a_new_element_of_a_tracked_window_rebinds_and_resolves_its_token() {
    let mut h = H::new();
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 1);
    // macOS replaced the element (as after an unhide): same `CGWindowID` 100.
    h.ax.kill(nodes[0]);
    let fresh = window_node(&h.ax, 100);
    h.ax.edit(app_el, |n| {
        n.windows = Ok(vec![fresh]);
        n.focused = Ok(fresh);
    });
    assert_eq!(read_focus(&mut h, app(1)), FocusOutcome::Resolved(tokens[0]));
    assert_eq!(h.core.tracked_windows(), 1, "no second window is minted");
    assert!(registered(&h, fresh) && !registered(&h, nodes[0]));
    // The rebound element now names the same token.
    h.obs.inject(500, AxNotification::WindowMoved, fresh);
    h.turn();
    assert_eq!(changes(&h.events(), WindowChange::Moved), vec![tokens[0]]);
}

#[test]
fn focus_read_of_an_untracked_window_is_unmanaged() {
    let mut h = H::new();
    let (app_el, _nodes, _tokens) = h.app_with_windows(app(1), 500, 1);
    let dialog = window_node(&h.ax, 900);
    h.ax.edit(app_el, |n| n.focused = Ok(dialog));
    assert_eq!(read_focus(&mut h, app(1)), FocusOutcome::Unmanaged);
    assert_eq!(h.core.tracked_windows(), 1, "nothing is adopted");
}

#[test]
fn focus_read_that_fails_or_finds_nothing_readable_is_unresolved() {
    let mut h = H::new();
    let (app_el, _nodes, _tokens) = h.app_with_windows(app(1), 500, 1);
    h.ax.edit(app_el, |n| n.focused = Err(AxError::CannotComplete));
    assert_eq!(read_focus(&mut h, app(1)), FocusOutcome::Unresolved);
    h.ax.edit(app_el, |n| n.focused = Err(AxError::NoValue));
    assert_eq!(read_focus(&mut h, app(1)), FocusOutcome::Unresolved);
    // A new element whose role cannot be read proves nothing.
    let unreadable = window_node(&h.ax, 901);
    h.ax.edit(unreadable, |n| {
        n.strings.insert(WindowString::Role, Err(AxError::CannotComplete));
    });
    h.ax.edit(app_el, |n| n.focused = Ok(unreadable));
    assert_eq!(read_focus(&mut h, app(1)), FocusOutcome::Unresolved);
}

#[test]
fn focus_read_with_accessibility_revoked_fails() {
    let mut h = H::new();
    let (app_el, _nodes, _tokens) = h.app_with_windows(app(1), 500, 1);
    h.ax.edit(app_el, |n| n.focused = Err(AxError::ApiDisabled));
    assert_eq!(
        read_focus(&mut h, app(1)),
        FocusOutcome::Failed(AxError::ApiDisabled)
    );
}
