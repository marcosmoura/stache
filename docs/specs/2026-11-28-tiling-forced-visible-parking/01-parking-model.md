---
status: done
---

# 01 — Parking model

## Scope

Pure state only, with no effects. Covers the trigger, the parked set, `home`, park geometry and isolation from user-frame logic. Files: `workspaces.rs` (`AppVisibility` gains `forced: Option<ForcedTrigger>` and `restore_pending: bool`), a new `parking.rs` (geometry, set computation), `state/mod.rs` (`ParkRecord` per window), `state/frames.rs` (`observe_growth`, `note_user_span`, `force_deviating`, `reset_externals`, echoes), `state/drag.rs` (gesture capture), and `visibility.rs` (a read-only per-application ledger fact).

## Requirements

1. `ForcedTrigger::{UnmanagedFront, ShownOutside, Ambiguous, ObservedShown}` follows overview decision 1. The ledger facts come in as a read-only `BTreeMap<ApplicationId, LedgerFact>`. Each fact includes whether a hide is pending, waiting for confirmation, or planned this turn, so the requirement stays pure. (c) is false whenever any of those holds.
2. No trigger applies while the application is active and `pending_focus.inflight` is set (option A). While it is active and its `pending_focus.reread` is pending, (b) and (c) do not apply (2026-11-29). The mark behind (a) comes only from an `Unmanaged` focus read (an untracked focused window) or a resolved token that is not adopted. An `Unresolved` read sets no mark and forces nothing: it only retries the read (`pending_focus.reread`).
3. `parked_set(state) -> BTreeMap<WindowInstance, ParkTarget>` lists only the windows decision 1 allows. It never lists untracked or unmanaged windows.
4. `ParkRecord { park, home, attempt, failed }`. `home` is captured from the last observed non-park frame before the first park write, and it is never updated from a park echo.
5. End conditions follow decision 2. A reload keeps records. A window that becomes needed mid-park stays parked, and while it is parked it does not count toward `InactiveWindowsStayVisible`.
6. `park_frame(window_frame, display, all_displays) -> Rect` and `park_accepted(readback, displays) -> bool` follow decision 3. The display fallback never picks a disconnected display.
7. Isolation follows decision 5. Each absorbed echo increments `diagnostics.park_echoes_ignored`. The planner's first reveal write after a restore is ordinary.
8. `desired_frames` is unchanged. `floating`, `pinned` and ratios are never written by parking.

## Acceptance criteria

- [ ] Trigger tests:
  - each of the four triggers on;
  - the mark without `active_application`;
  - an `Unresolved` focus read (no mark) is never forced through (a);
  - a needed application and the host Finder are never forced;
  - **a plain workspace switch** (hide planned this turn, then during the confirmation wait) is never forced through (c);
  - an active application with a focus read in flight is never forced;
  - an abandoned hide while the application reads shown is forced through (c).
- [ ] Set tests: a dialog (unmanaged), a minimized window and a window on a visible workspace are excluded.
- [ ] End-condition tests: hidden observation, workspace revealed, moved to a visible workspace, close, termination. A reload keeps records, but a removed workspace releases its windows. The mark ending while the application is visible keeps the windows parked. Becoming needed keeps them parked, and the conflict is not counted.
- [ ] `home` tests: captured before the first park, unchanged by park echoes and clamped readbacks.
- [ ] Geometry tests (pure): one display, two side by side (the corner flips away from the neighbour), two stacked, mismatched heights, a missing workspace screen (falls back, never to a gone display), and `park_accepted` inside and outside the tolerance. The fake arena does not clamp, so clamping is tested only here.
- [ ] Isolation tests: a parked read larger than the target leaves `minimum.inferred` unchanged. No `UserResize` or external deviation is recorded. A drag over a parked window starts no gesture. Ratios, `floating` and `pinned` are unchanged. Restore echoes are absorbed, while the following planner reveal write is treated as a normal plan.

## Tests

Pure tests in `pure_tests/parking.rs`, and state tests in `state/workspace_tests.rs` with the existing world builder.

## Notes

- Keep `LedgerFact` small. Ledger logic stays in `visibility.rs`.
