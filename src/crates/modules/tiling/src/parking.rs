//! Forced-visible parking: the pure model (2026-11-28 spec, part 01).
//!
//! When macOS shows an application Tiling wants hidden (its trigger is
//! [`crate::workspaces::forced_trigger`]), its tracked windows on non-visible
//! workspaces leave the visible area: each moves to a display corner, keeping
//! its size, until it may be seen again. Everything here is a function of
//! values; nothing writes a frame. The write path (part 02) turns
//! [`ParkChanges`] into park and restore writes.
//!
//! Coordinates are AX global points with a top-left origin (y grows down).

use std::collections::BTreeMap;

use stache_macos::windows::WindowInstance;
use stache_macos::{DisplayId, DisplayLayout};

use crate::geometry::Rect;
use crate::state::{ParkRecord, ReleaseCause, RestoreRecord, TilingState, WindowState};
use crate::workspaces::{ForcedTrigger, VisibilityRequirement, visibility_requirement};

/// A read-back frame counts as parked while less than this many points of
/// at least one axis overlap any display's visible frame.
///
/// macOS clamps a window back on screen along one axis (it keeps about 52 pt of the title
/// bar reachable vertically) while a 1 pt sliver along the other axis stays
/// accepted, and a strip that thin is invisible whatever its length.
pub const PARK_SLIVER_MAX: f64 = 48.0;

/// Where one window is parked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParkTarget {
    /// The display it is parked against.
    pub display: DisplayId,
    /// The park frame.
    pub park: Rect,
}

/// What [`update`] changed in one step.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParkChanges {
    /// Windows that entered the parked set: a park write is owed (part 02).
    pub parked: Vec<WindowInstance>,
    /// Windows released with a restore to `home` owed (part 02).
    pub released: Vec<(WindowInstance, ReleaseCause)>,
    /// Records dropped without a restore: the window is gone (closed,
    /// untracked, unmanaged, or its application terminated).
    pub dropped: Vec<WindowInstance>,
}

// ------------------------------------------------------------------ geometry

fn overlap(a: &Rect, b: &Rect) -> (f64, f64) {
    let width = a.max_x().min(b.max_x()) - a.x.max(b.x);
    let height = a.max_y().min(b.max_y()) - a.y.max(b.y);
    if width <= 0.0 || height <= 0.0 {
        (0.0, 0.0)
    } else {
        (width, height)
    }
}

/// The park frame of a window of `window`'s size against `display`.
///
/// `display` is its full bounds. The top-left corner goes to `(maxX - 1, maxY - 1)`. When that
/// frame would land on another display, the bottom-left corner is used
/// (`x = minX - width + 1`), then the top corners, so the window never lands
/// on a neighbour; with every corner taken the bottom-right one stays.
#[must_use]
pub fn park_frame(window: Rect, display: Rect, all_displays: &[Rect]) -> Rect {
    let (width, height) = (window.width, window.height);
    let right = display.max_x() - 1.0;
    let left = display.x - width + 1.0;
    let bottom = display.max_y() - 1.0;
    let top = display.y - height + 1.0;
    let candidates = [
        Rect::new(right, bottom, width, height),
        Rect::new(left, bottom, width, height),
        Rect::new(right, top, width, height),
        Rect::new(left, top, width, height),
    ];
    let on_neighbour = |candidate: &Rect| {
        all_displays.iter().filter(|other| **other != display).any(|other| {
            let (w, h) = overlap(candidate, other);
            w > 0.0 && h > 0.0
        })
    };
    candidates.iter().copied().find(|c| !on_neighbour(c)).unwrap_or(candidates[0])
}

/// Whether a read-back frame counts as parked: on every display, less than
/// [`PARK_SLIVER_MAX`] points of at least one axis overlap its visible frame.
#[must_use]
pub fn park_accepted(readback: &Rect, visible_frames: &[Rect]) -> bool {
    visible_frames.iter().all(|visible| {
        let (width, height) = overlap(readback, visible);
        width < PARK_SLIVER_MAX || height < PARK_SLIVER_MAX
    })
}

/// The display a window parks against: its workspace's screen when that
/// display is connected, else the display under `home`, else the primary.
/// Never a display missing from `layout`.
#[must_use]
pub fn park_display(
    layout: &DisplayLayout,
    screen: Option<DisplayId>,
    home: Rect,
) -> Option<DisplayId> {
    screen
        .filter(|id| layout.get(*id).is_some())
        .or_else(|| {
            layout.display_for_ax_rect(stache_macos::applications::DisplayRect::new(
                home.x,
                home.y,
                home.width,
                home.height,
            ))
        })
        .or_else(|| layout.primary().map(|display| display.id))
}

fn full_frames(layout: &DisplayLayout) -> Vec<(DisplayId, Rect)> {
    layout
        .displays()
        .iter()
        .filter_map(|display| Some((display.id, rect_of(layout.ax_frame(display)?))))
        .collect()
}

/// The visible frame of every connected display, in the AX space.
#[must_use]
pub fn visible_frames(layout: &DisplayLayout) -> Vec<Rect> {
    layout
        .displays()
        .iter()
        .filter_map(|display| layout.ax_visible_frame(display).map(rect_of))
        .collect()
}

const fn rect_of(rect: stache_macos::applications::DisplayRect) -> Rect {
    Rect::new(rect.x, rect.y, rect.width, rect.height)
}

/// The park target of a window whose restore frame is `home`.
#[must_use]
pub fn target_for(
    layout: &DisplayLayout,
    screen: Option<DisplayId>,
    home: Rect,
) -> Option<ParkTarget> {
    let display = park_display(layout, screen, home)?;
    let frames = full_frames(layout);
    let bounds = frames.iter().find(|(id, _)| *id == display)?.1;
    let all: Vec<Rect> = frames.iter().map(|(_, frame)| *frame).collect();
    Some(ParkTarget {
        display,
        park: park_frame(home, bounds, &all),
    })
}

// ----------------------------------------------------------------- the set

/// Whether a window may be parked at all: tracked (the caller holds it),
/// managed, not minimized, fullscreen, an inactive tab, suspended or closing.
const fn eligible(window: &WindowState) -> bool {
    !window.observed.minimized
        && !window.observed.fullscreen
        && !window.is_inactive_tab()
        && !window.suspended
        && window.departing.is_none()
}

fn workspace_visible(state: &TilingState, window: &WindowState) -> Option<bool> {
    let id = window.desired.workspace?;
    state.workspaces.iter().find(|ws| ws.id == id).map(|ws| ws.visible)
}

fn app_hidden(state: &TilingState, window: &WindowState) -> bool {
    state.apps.get(&window.application).is_some_and(|app| app.hidden)
        || state.owned_hidden.contains(&window.application)
}

/// The windows the forced-visible trigger parks (overview decision 1).
///
/// Of every forced, shown application, its tracked, eligible windows whose
/// workspace exists and is not visible. Untracked and unmanaged windows (a
/// dialog) are never in `state.windows`, so they are never listed. A window
/// already parked keeps its target; a new one is targeted from its observed
/// frame (a window without one is not parked).
#[must_use]
pub fn parked_set(
    state: &TilingState,
    requirement: &VisibilityRequirement,
) -> BTreeMap<WindowInstance, ParkTarget> {
    let mut out = BTreeMap::new();
    for window in state.windows.values() {
        let forced = requirement.app(window.application).is_some_and(|app| app.forced.is_some());
        if !forced
            || app_hidden(state, window)
            || !eligible(window)
            || workspace_visible(state, window) != Some(false)
        {
            continue;
        }
        let screen = window
            .desired
            .workspace
            .and_then(|id| state.workspaces.iter().find(|ws| ws.id == id))
            .map(|ws| ws.screen);
        let home = match state.parking.records.get(&window.token) {
            Some(record) => record.home,
            None => match home_of(state, window) {
                Some(home) => home,
                None => continue,
            },
        };
        if let Some(target) = target_for(&state.layout, screen, home) {
            out.insert(window.token, target);
        }
    }
    out
}

/// The restore frame a window entering the set captures: a pending restore's
/// `home` (its observed frame may still be a park echo), else its last
/// observed frame.
fn home_of(state: &TilingState, window: &WindowState) -> Option<Rect> {
    state
        .parking
        .restores
        .get(&window.token)
        .map(|restore| restore.home)
        .or(window.observed.frame)
}

// ------------------------------------------------------------------ update

/// One pure parking step over the current state (overview decisions 1, 2, 4).
///
/// It releases windows whose end condition holds, then records every
/// window that entered the parked set with its `home`. Leaving the trigger
/// while the application stays visible releases nothing, and a window whose
/// application became needed stays parked until its workspace is visible.
///
/// [`TilingState::park_step`] calls it after each transition and after the
/// visibility plan of each turn, and issues the owed writes.
pub fn update(state: &mut TilingState) -> ParkChanges {
    let mut changes = ParkChanges::default();
    let tokens: Vec<WindowInstance> = state.parking.records.keys().copied().collect();
    for token in tokens {
        let Some(window) = state.windows.get(&token) else {
            state.parking.records.remove(&token);
            changes.dropped.push(token);
            continue;
        };
        let cause = if state.parking.stopping {
            Some(ReleaseCause::Stopped)
        } else if app_hidden(state, window) {
            Some(ReleaseCause::Hidden)
        } else if !eligible(window) {
            Some(ReleaseCause::Ineligible)
        } else if workspace_visible(state, window) != Some(false) {
            Some(ReleaseCause::Revealed)
        } else {
            None
        };
        if let Some(cause) = cause
            && let Some(record) = state.parking.records.remove(&token)
        {
            state.parking.restores.insert(token, RestoreRecord {
                home: record.home,
                cause,
                attempt: None,
                failed: None,
                retried: false,
                released_park: record.attempt.filter(crate::state::FrameAttempt::in_flight),
            });
            changes.released.push((token, cause));
        }
    }
    // A window gone while its restore was pending needs no restore.
    state.parking.restores.retain(|token, _| state.windows.contains_key(token));
    // A stopping Tiling parks nothing again (part 03).
    if state.parking.stopping {
        state.parking.triggers.clear();
        state.parking.marked.clear();
        return changes;
    }
    let requirement = visibility_requirement(state);
    for (token, target) in parked_set(state, &requirement) {
        if state.parking.records.contains_key(&token) {
            continue;
        }
        let Some(window) = state.windows.get(&token) else {
            continue;
        };
        let Some(home) = home_of(state, window) else { continue };
        state.parking.restores.remove(&token);
        state.parking.records.insert(token, ParkRecord {
            park: target.park,
            home,
            attempt: None,
            failed: None,
            retried: false,
        });
        if let Some(trigger) = requirement.app(token.application()).and_then(|app| app.forced) {
            state.parking.triggers.entry(token.application()).or_insert(trigger);
            if trigger == ForcedTrigger::UnmanagedFront {
                state.parking.marked.insert(token.application());
            }
        }
        changes.parked.push(token);
    }
    let book = &mut state.parking;
    let parked: std::collections::BTreeSet<_> =
        book.records.keys().map(WindowInstance::application).collect();
    book.triggers.retain(|application, _| parked.contains(application));
    book.marked.retain(|application| parked.contains(application));
    changes
}

/// Parks `token` again against its workspace's current screen (overview
/// decision 9), after a display change. With `home`, that frame becomes the
/// restore target first (the relayout's target for the window). A new park
/// frame owes a new park write (the next [`TilingState::park_step`]); the
/// fallback display is never a gone one. `true` when a park write is owed.
pub fn repark(state: &mut TilingState, token: WindowInstance, home: Option<Rect>) -> bool {
    let screen = state
        .windows
        .get(&token)
        .and_then(|window| window.desired.workspace)
        .and_then(|id| state.workspaces.iter().find(|ws| ws.id == id))
        .map(|ws| ws.screen);
    let layout = &state.layout;
    let Some(record) = state.parking.records.get_mut(&token) else {
        return false;
    };
    if let Some(home) = home {
        record.home = home;
    }
    let Some(target) = target_for(layout, screen, record.home) else {
        return false;
    };
    if near(&target.park, &record.park) && record.failed.is_none() {
        return false;
    }
    record.park = target.park;
    record.attempt = None;
    record.failed = None;
    record.retried = false;
    true
}

fn near(a: &Rect, b: &Rect) -> bool {
    (a.x - b.x).abs() < 0.5
        && (a.y - b.y).abs() < 0.5
        && (a.width - b.width).abs() < 0.5
        && (a.height - b.height).abs() < 0.5
}

/// Whether `frame` is a window left at a display's park corner (overview
/// decision 10): it counts as parked ([`park_accepted`]) and sits within
/// [`PARK_SLIVER_MAX`] of where [`park_frame`] puts a window of its size on
/// some connected display along one axis, and within twice that along the
/// other (macOS clamps one axis back, keeping about 52 points of the title
/// bar reachable). Tiling
/// was stopped without its restore (a crash), or the application was
/// relaunched while parked.
#[must_use]
pub fn stranded(frame: &Rect, layout: &DisplayLayout) -> bool {
    let visible = visible_frames(layout);
    if visible.is_empty() || !park_accepted(frame, &visible) {
        return false;
    }
    let frames = full_frames(layout);
    let all: Vec<Rect> = frames.iter().map(|(_, bounds)| *bounds).collect();
    frames.iter().any(|(_, bounds)| {
        let corner = park_frame(*frame, *bounds, &all);
        let (dx, dy) = ((corner.x - frame.x).abs(), (corner.y - frame.y).abs());
        dx.min(dy) <= PARK_SLIVER_MAX && dx.max(dy) <= 2.0 * PARK_SLIVER_MAX
    })
}

/// The restore of `token` settled (acknowledged, plus its settle echoes), so
/// its frames are ordinary again. The actor calls it
/// [`crate::actor::RESTORE_ECHO_SETTLE`] after the acknowledgement.
pub fn restore_settled(state: &mut TilingState, token: WindowInstance) {
    state.parking.restores.remove(&token);
}
