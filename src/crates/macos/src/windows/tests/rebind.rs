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
