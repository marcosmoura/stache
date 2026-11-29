---
status: done
---

# 02 — Park and restore effects

## Scope

Turns the part 01 set into writes, orders them against hide, unhide and switches, handles failures, and adds status. Depends on 01. Files:

- `state/frames.rs`: a park/restore path next to `plan_and_issue`, plus `complete` and `rejected`;
- `state/transition.rs`;
- `actor/mod.rs`: the trigger (c) fact after `reconcile_visibility`'s plan;
- `actor/lanes.rs`;
- `visibility.rs`: `restore_pending` in `plan` and `execute_focus`;
- the status types and their table/JSON rendering;
- `src/ui/src/ipc/bindings.gen.ts` (regenerated with `bun run generate-schema`);
- `docs/architecture/ipc.md`.

## Requirements

1. A window that enters the set gets one park write in that transition, queued first in its application's write lane. The write path follows overview decision 7: no `records.attempt`, and none of the planner's gates (in-flight cancellation, the drag early return, the unsettled skip, the hidden-application skip, `MAX_IN_FLIGHT_FRAMES`).
2. Restore writes `home` (decision 4) and follows decision 6:
   - after a confirmed hide, the write goes out while the application is hidden;
   - on a reveal of a hidden application, `restore_pending` holds the ledger's unhide and `execute_focus`'s unhide until the writes are acknowledged or `FRAME_PLAN_DEADLINE` expires;
   - on a reveal while forced visible, the restore is queued first in the lane.
3. Failure follows decision 8. The hide is requested only after the mark ends, through rehide. Abandoned applications wait for `rearm_abandoned`.
4. When the mark ends with parked windows, the suppression is dropped and the application is hidden (decision 2).
5. A park or restore write never activates, focuses or unhides.
6. Status, JSON `parking` and log lines follow decision 11. The field is unconditional: it goes into the bindings and `docs/architecture/ipc.md`.

## Acceptance criteria

- [ ] Finder's unmanaged dialog unhides Finder while `files` is hidden. A park write for each browser window is issued in the transition that resolves the focus read to the dialog, and none for the dialog.
- [ ] **A plain workspace switch issues zero park writes**, including during the hide's confirmation wait.
- [ ] **Cmd-Tab to a hidden application issues no parks.** The workspace switches as today.
- [ ] `open -g` of a hidden application (shown, not activated) parks its windows.
- [ ] Cancel, then rehide: restores go out only after the hide is confirmed, and no frame is written at a visible position while Finder is visible.
- [ ] **A parked floating window restores to `home`.** A tiled window restores to `home`, then the reveal plan moves it to its slot.
- [ ] A switch to `files` while Finder is hidden with parked windows (`runtime_tests`, fake backend `hold_sends`): the unhide is sent only after the restore is acknowledged. With the write held, the unhide waits until `FRAME_PLAN_DEADLINE`. A focus intent's unhide waits the same way.
- [ ] A switch to `files` while Finder is forced visible: the restore is first in Finder's lane. No animation attempt exists for parked or restored windows, even with animations on.
- [ ] An external Cmd-H during a restore does not drop the restore write.
- [ ] A rejected park: one retry, then `failed` with the reason. No hide while the mark holds, and the hide is requested after the mark ends. The other windows are parked. An abandoned application is not hidden again.
- [ ] The mark ends (activation of another application) with parked windows: the suppression is dropped, a hide is issued, and the restore follows its confirmation.
- [ ] Status table and `-j` tests for `parking`. `bun run generate-schema` leaves no diff. Existing status tests pass.

## Tests

Effect-order scenarios go in `runtime_tests` (real sharded adapter, fake backend and its `SendHold` holds), and pure planning goes in state tests. Status rendering tests.

## Notes

- The first frames after macOS unhides the application still show the windows (decision 13). Do not use SkyLight.
- Implementation decisions (accepted 2026-11-28): triggers (b) and (c) wait an activation grace of 100 ms after the application reads shown, because macOS can deliver the unhidden notice a turn before the activation and a Cmd-Tab must never park (trigger (a) is not delayed; an `open -g` show is exposed up to 100 ms longer). Revisited 2026-11-29: the grace stays. No state proves that no activation will follow an unhide (`open -g` is never followed by one, so waiting for an activation would never park it), and `NSWorkspace.frontmostApplication` is updated from the same notification stream, so it can be just as stale as the activation notice. An unhide reported late, after the activation, is covered by state instead: (b) and (c) never force the active application while its focus decision is pending (read in flight or re-read pending). Restore echoes are absorbed for 300 ms (`RESTORE_ECHO_SETTLE`) after the restore is acknowledged. Held-restore runtime tests hold only the application's frame writes (`hold_application`), not every send.
