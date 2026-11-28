---
status: draft
---

# 02 — Park and restore effects

## Scope

This part turns the part 01 set into frame writes, orders them against hide, unhide and workspace switches, handles failures, and adds status. It depends on 01. Files: `state/frames.rs` (`plan_and_issue`, `complete`, `rejected`), `state/transition.rs` (switch and reveal ordering), `visibility.rs` (an unhide waits for restores), the status types and their table/JSON rendering, and `docs/architecture/ipc.md` if the status JSON is documented there.

## Requirements

1. A window that enters the set gets one park write in the same transition, before any other write of that transition. The write is direct, `corrective`, never animated, and cancels an in-flight animation of that window.
2. Restore follows overview decision 5. After a hide is confirmed, the target frame is written while the application is hidden. On reveal, restore writes go first, and the ledger holds that application's unhide until they are acknowledged or the frame-write deadline expires. A forced-visible application revealed by a switch is restored in the same transition, ahead of the switch's other writes.
3. Failure follows overview decision 8: one retry, then `failed` with the AX reason and a hide requested through the existing ledger path. Other windows and other applications continue.
4. Status and JSON `parking` as in overview decision 7. Debug log lines `park` and `restore` with `[t+<ms>ms]`.
5. A park or restore write never activates, focuses or unhides the application.

## Acceptance criteria

- [ ] Scenario over the fake AX arena: `files` hidden, Finder's unmanaged dialog activation unhides Finder → a park write for each browser window is issued in the same transition as the shown observation, none for the dialog.
- [ ] Scenario: Cancel, then rehide → the hide is confirmed → restore writes go to the tiled targets, issued after the confirmation. There is no frame write at a visible position while Finder is visible.
- [ ] Scenario: the switch to `files` while Finder is hidden with parked windows → restore writes are acknowledged before the unhide is sent (assert the effect order). With a held write, the unhide waits until the deadline.
- [ ] Scenario: the switch to `files` while Finder is forced visible → restore precedes every other write. No animation attempt exists for parked or restored windows even with animations enabled.
- [ ] Scenario: a rejected park → one retry → `failed` in status with the reason, a hide is requested, and the other windows are parked.
- [ ] Status table and `-j` tests for the `parking` lines and object. Existing status tests pass unchanged (additive field).

## Tests

End-to-end scenarios over the real sharded adapter and the fake arena (as in the 2026-11-26 parts), effect-order assertions, and status rendering tests.

## Notes

- Expect the first frames after macOS unhides the application to show the windows (overview decision 10). Do not attempt to hide that latency with SkyLight.
