//! Park geometry (2026-11-28 forced-visible parking, part 01, decision 3).
//! The fake arena does not clamp, so clamping is tested only here.

use stache_macos::{DisplayId, DisplayLayout};

use super::assert_rect;
use crate::Rect;
use crate::parking::{PARK_SLIVER_MAX, park_accepted, park_display, park_frame, target_for};
use crate::test_support::display;

const WINDOW: Rect = Rect::new(100.0, 100.0, 800.0, 600.0);

#[test]
fn one_display_parks_at_the_bottom_right_with_a_one_point_sliver() {
    let screen = Rect::new(0.0, 0.0, 1920.0, 1080.0);
    let park = park_frame(WINDOW, screen, &[screen]);
    assert_rect(park, 1919.0, 1079.0, 800.0, 600.0);
    assert!(park_accepted(&park, &[Rect::new(0.0, 25.0, 1920.0, 1055.0)]));
}

#[test]
fn two_side_by_side_flip_the_corner_away_from_the_neighbour() {
    let left = Rect::new(0.0, 0.0, 1920.0, 1080.0);
    let right = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
    let all = [left, right];
    // The left display's bottom-right corner adjoins the right display.
    assert_rect(park_frame(WINDOW, left, &all), -799.0, 1079.0, 800.0, 600.0);
    // The right display's bottom-right corner touches nothing.
    assert_rect(park_frame(WINDOW, right, &all), 3839.0, 1079.0, 800.0, 600.0);
}

#[test]
fn two_stacked_never_land_on_the_display_below() {
    let top = Rect::new(0.0, 0.0, 1920.0, 1080.0);
    let below = Rect::new(0.0, 1080.0, 1920.0, 1080.0);
    let all = [top, below];
    // Both bottom corners of the top display land on the one below: a top
    // corner is used.
    let park = park_frame(WINDOW, top, &all);
    assert_rect(park, 1919.0, -599.0, 800.0, 600.0);
    // The lower display's bottom-right corner is free.
    assert_rect(park_frame(WINDOW, below, &all), 1919.0, 2159.0, 800.0, 600.0);
}

#[test]
fn mismatched_heights_flip_only_when_the_neighbour_reaches_the_corner() {
    let main = Rect::new(0.0, 0.0, 1920.0, 1080.0);
    let taller = Rect::new(1920.0, 0.0, 2560.0, 1440.0);
    assert_rect(
        park_frame(WINDOW, main, &[main, taller]),
        -799.0,
        1079.0,
        800.0,
        600.0,
    );
    let shorter = Rect::new(1920.0, 0.0, 1440.0, 900.0);
    assert_rect(
        park_frame(WINDOW, main, &[main, shorter]),
        1919.0,
        1079.0,
        800.0,
        600.0,
    );
}

#[test]
fn park_accepted_holds_inside_the_clamp_tolerance_only() {
    let visible = [Rect::new(0.0, 25.0, 1920.0, 1055.0)];
    let inside = PARK_SLIVER_MAX - 1.0;
    // macOS clamped the window back so a 47-point sliver shows: still parked.
    let clamped = Rect::new(1920.0 - inside, 1080.0 - inside, 800.0, 600.0);
    assert!(park_accepted(&clamped, &visible));
    // Seen live (2026-11-29, 2560x1440): x accepted at a 1-point sliver while
    // macOS kept 52 points of the title bar on screen vertically.
    let title_kept = Rect::new(1919.0, 1080.0 - 52.0, 800.0, 600.0);
    assert!(park_accepted(&title_kept, &visible), "a 1-point strip is parked");
    let on_screen = Rect::new(1920.0 - PARK_SLIVER_MAX, 1080.0 - PARK_SLIVER_MAX, 800.0, 600.0);
    assert!(
        !park_accepted(&on_screen, &visible),
        "48 points of both axes overlap"
    );
    assert!(!park_accepted(&WINDOW, &visible));
    // Off every display.
    assert!(park_accepted(&Rect::new(5000.0, 5000.0, 800.0, 600.0), &visible));
}

#[test]
fn a_missing_workspace_screen_falls_back_and_never_to_a_gone_display() {
    let layout = DisplayLayout::new(vec![
        display(1, true, Some(60.0), 0.0),
        display(2, false, Some(60.0), 1920.0),
    ]);
    let gone = DisplayId::new(7);
    // Connected screen: used.
    assert_eq!(
        park_display(&layout, Some(DisplayId::new(2)), WINDOW),
        Some(DisplayId::new(2))
    );
    // Gone screen: the display under home.
    let home_right = Rect::new(2000.0, 100.0, 800.0, 600.0);
    assert_eq!(
        park_display(&layout, Some(gone), home_right),
        Some(DisplayId::new(2))
    );
    // Gone screen, home on no display: the primary.
    let nowhere = Rect::new(-9000.0, -9000.0, 10.0, 10.0);
    assert_eq!(
        park_display(&layout, Some(gone), nowhere),
        Some(DisplayId::new(1))
    );
    let target = target_for(&layout, Some(gone), nowhere).expect("target");
    assert_eq!(target.display, DisplayId::new(1));
    // No display at all: nothing to park against.
    assert_eq!(park_display(&DisplayLayout::default(), Some(gone), WINDOW), None);
}
