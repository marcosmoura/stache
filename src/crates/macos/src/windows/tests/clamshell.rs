//! A clamshell dark wake (the lid closes, or the last external display is
//! unplugged with the lid closed), modelled on what the debug listing reports
//! of real runs prove:
//!
//! - every tracked window's element dies (reads answer `InvalidElement`);
//! - `AXWindows` lists elements whose `CGWindowID` cannot be read, and the same
//!   element (`CFEqual`) is handed out again at every listing and at the next
//!   dark wake;
//! - seconds later the listing reads cleanly: the same window ids under new
//!   elements.
//!
//! A window's `CGWindowID` is its identity: an element without one is never
//! adopted, a listing holding one proves nothing about the windows it misses,
//! and a held window without an id that a clean listing misses is a ghost.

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

fn unsettled(events: &[WindowEvent]) -> bool {
    kinds(events)
        .iter()
        .any(|kind| matches!(kind, WindowEventKind::EnumerationUnsettled { .. }))
}

fn listed(events: &[WindowEvent]) -> Vec<WindowInstance> {
    let mut tokens: Vec<WindowInstance> = snapshots(events).iter().map(|s| s.window).collect();
    tokens.sort_unstable();
    tokens
}

fn report(events: &[WindowEvent]) -> Option<ListingReport> {
    kinds(events).into_iter().find_map(|kind| match kind {
        WindowEventKind::EnumerationReport { report, .. } => Some(report),
        _ => None,
    })
}

fn unverified(outcome: &WindowActionOutcome) -> bool {
    matches!(
        outcome,
        WindowActionOutcome::NotIssued(NotIssuedReason::MembershipUnverified(_))
    )
}

/// The dark wake: the old elements die and `AXWindows` lists `dark`, elements
/// whose window id cannot be read.
fn dark_wake(h: &H, app_el: NodeId, old: &[NodeId], dark: &[NodeId]) {
    for node in old {
        h.ax.kill(*node);
    }
    for node in dark {
        h.ax.unidentify(*node);
    }
    h.ax.edit(app_el, |n| n.windows = Ok(dark.to_vec()));
}

#[test]
fn clamshell_dark_wake_keeps_every_token_and_rebinds_them_once_the_listing_reads_cleanly() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, mut tokens) = h.app_with_windows(app(1), 500, 2);
    tokens.sort_unstable();
    let dark = window_node(&h.ax, 0);
    dark_wake(&h, app_el, &nodes, &[dark]);

    // A frame write during the dark wake: the listing holds an element without
    // an id, so it proves nothing about the window it misses.
    let outcome = h.act(tokens[0], frame(5.0));
    assert!(unverified(&outcome), "{outcome:?}");
    assert!(changes(&h.events(), WindowChange::Destroyed).is_empty());

    // Every listing of the dark wake (the same element each time) adopts
    // nothing, retires nothing and suspends nothing, and asks for a relist.
    for _ in 0..3 {
        let events = refresh(&mut h, app(1));
        assert!(
            snapshots(&events).is_empty(),
            "no token for an element without id: {events:?}"
        );
        assert!(
            changes(&events, WindowChange::Destroyed).is_empty(),
            "{events:?}"
        );
        assert!(
            changes(&events, WindowChange::Suspended).is_empty(),
            "{events:?}"
        );
        assert!(unsettled(&events), "{events:?}");
        let report = report(&events).expect("a listing report");
        assert_eq!(report.listed.len(), 1);
        assert_eq!(report.listed[0].cg_window_id, None);
        assert_eq!(report.listed[0].outcome, ListedOutcome::Transient);
        assert!(report.suspended.is_empty());
    }
    assert_eq!(h.core.tracked_windows(), 2);

    // The listing reads cleanly: the same ids under new elements.
    let fresh = [window_node(&h.ax, 100), window_node(&h.ax, 101)];
    h.ax.edit(app_el, |n| n.windows = Ok(fresh.to_vec()));
    let events = refresh(&mut h, app(1));
    assert_eq!(listed(&events), tokens, "the same tokens, rebound: {events:?}");
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert!(!unsettled(&events), "{events:?}");
    assert_eq!(h.core.tracked_windows(), 2, "no ghost, no second token");
    assert!(matches!(
        h.act(tokens[0], frame(5.0)),
        WindowActionOutcome::Issued { kind: IssuedKind::Applied, .. }
    ));
}

#[test]
fn clamshell_a_creation_of_an_element_without_id_adopts_nothing_and_suspends_nothing() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, _nodes, _tokens) = h.app_with_windows(app(1), 500, 1);
    // The old element still answers, but the listing holds only an element
    // without an id: that is not proof the window left.
    let dark = window_node(&h.ax, 0);
    h.ax.unidentify(dark);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![dark]));
    h.obs.inject(500, AxNotification::WindowCreated, dark);
    h.turn();
    let events = h.events();
    assert!(snapshots(&events).is_empty(), "{events:?}");
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert!(unsettled(&events), "{events:?}");
    assert_eq!(h.core.tracked_windows(), 1);
}

#[test]
fn clamshell_a_ghost_listed_again_never_returns_and_the_real_window_keeps_its_token() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    // A token held without an id (minted by an earlier dark wake): its element
    // is the one the next dark wake lists again.
    let (ghost, real) = (tokens[0], tokens[1]);
    h.core.forget_window_id(ghost);
    dark_wake(&h, app_el, &nodes[1..], &nodes[..1]);

    // The ghost's element is listed without an id: it does not come back, and
    // the real window (its element dead) is not retired by that listing.
    let outcome = h.act(real, frame(5.0));
    assert!(unverified(&outcome), "{outcome:?}");
    let events = refresh(&mut h, app(1));
    assert!(snapshots(&events).is_empty(), "{events:?}");
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    let report = report(&events).expect("a listing report");
    assert_eq!(report.listed[0].outcome, ListedOutcome::Transient);
    assert!(report.tracked.iter().any(|(serial, _)| *serial == real.serial()));

    // The listing reads cleanly: the real window is rebound under its token and
    // the ghost, unlisted and without an id, is retired.
    let fresh = window_node(&h.ax, 101);
    h.ax.edit(app_el, |n| n.windows = Ok(vec![fresh]));
    let events = refresh(&mut h, app(1));
    assert_eq!(listed(&events), vec![real], "{events:?}");
    assert_eq!(
        changes(&events, WindowChange::Destroyed),
        vec![ghost],
        "{events:?}"
    );
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert_eq!(h.core.tracked_windows(), 1);
}

#[test]
fn clamshell_a_suspended_ghost_is_retired_by_the_next_clean_listing() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    let (ghost, real) = (tokens[0], tokens[1]);
    h.core.forget_window_id(ghost);
    h.ax.unidentify(nodes[0]);
    // Before the fix, a clean listing without the ghost suspended it for good.
    h.ax.edit(app_el, |n| n.windows = Ok(vec![nodes[1]]));
    let events = refresh(&mut h, app(1));
    assert_eq!(
        changes(&events, WindowChange::Destroyed),
        vec![ghost],
        "{events:?}"
    );
    assert!(
        changes(&events, WindowChange::Suspended).is_empty(),
        "{events:?}"
    );
    assert_eq!(listed(&events), vec![real]);
    assert_eq!(h.core.tracked_windows(), 1);
    // Nothing is left to relist.
    let events = refresh(&mut h, app(1));
    assert!(report(&events).is_none(), "a clean listing: {events:?}");
}

#[test]
fn clamshell_a_held_window_without_id_whose_id_reads_again_is_kept() {
    let mut h = H::with_options(1024, false, true);
    let (app_el, nodes, tokens) = h.app_with_windows(app(1), 500, 2);
    h.core.forget_window_id(tokens[0]);
    // Unlisted but alive with a readable id (another Space): suspended, not a
    // ghost.
    h.ax.edit(app_el, |n| n.windows = Ok(vec![nodes[1]]));
    let events = refresh(&mut h, app(1));
    assert_eq!(changes(&events, WindowChange::Suspended), vec![tokens[0]]);
    assert!(
        changes(&events, WindowChange::Destroyed).is_empty(),
        "{events:?}"
    );
    assert_eq!(report(&events).expect("a report").suspended, vec![(
        tokens[0].serial(),
        Some(100)
    )]);
}
