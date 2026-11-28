---
status: draft
---

# 01 — Parking model

## Scope

The pure state for parking: no effects yet. This part covers the trigger, the parked set, park geometry, and keeping park frames out of the user-frame logic. Files: `workspaces.rs` (`AppVisibility` gains `forced: Option<ForcedTrigger>`), a new `parking.rs` (pure geometry and the set computation), `state/mod.rs` (`ParkRecord` per window), `state/frames.rs` (`observe_growth`, `note_user_span`, `force_deviating`, `reset_externals`, echoes), `state/drag.rs` (gesture capture), and `visibility.rs` (expose suppression or ambiguity per application to the requirement, read only).

## Requirements

1. `ForcedTrigger::{UnmanagedFront, ShownOutside, Ambiguous, ObservedShown}` is computed per application exactly as overview decision 1 specifies. The ledger facts reach the pure state through a read-only snapshot that is passed in, so the requirement function stays pure.
2. `parked_set(state) -> BTreeMap<WindowInstance, ParkTarget>` lists only tracked, managed, non-minimized, non-fullscreen, non-tab-inactive, non-suspended windows of forced applications whose workspace is not visible. It never lists untracked or unmanaged windows.
3. The end conditions of decision 2 remove a window. Leaving the trigger alone does not.
4. `park_frame(window_frame, display, all_displays) -> Rect` implements decision 3: the bottom-right corner with a 1 point sliver, the opposite corner when another display adjoins, and the size kept. `park_accepted(readback, displays)` applies the 48 point overlap tolerance.
5. While a `ParkRecord` exists, and for the settle echoes of its restore, observed frames never feed `observe_growth`, external move or resize detection, drag capture or ratios. Each one absorbed increments `diagnostics.park_echoes_ignored`.
6. `desired_frames` is unchanged for parked windows. The floating frame and ratios are untouched.

## Acceptance criteria

- [ ] Pure tests for the trigger: each of the four triggers on, the mark without `active_application`, an application needed on a visible workspace (never forced), and the host Finder (never forced).
- [ ] Pure tests for the set: a dialog (unmanaged) is excluded, a minimized window is excluded, and a window on a visible workspace is excluded.
- [ ] End-condition tests: hidden observation, workspace revealed, window moved to a visible workspace, close, termination, disable. The mark ending while the application is visible keeps the window parked.
- [ ] Geometry tests: one display, two side by side (the corner flips away from the neighbour), two stacked, mismatched heights, and a clamped readback inside and outside the tolerance.
- [ ] Isolation tests: a parked read larger than the target leaves `minimum.inferred` unchanged, no `UserResize` or external deviation is recorded, a drag down over a parked window starts no gesture, and ratios and the floating frame are unchanged.

## Tests

Pure tests in `pure_tests/parking.rs`, plus state tests in `state/workspace_tests.rs` using the existing world builder.

## Notes

- Keep the snapshot of ledger facts small: a `BTreeMap<ApplicationId, LedgerFact>`. Do not move ledger logic into the state.
