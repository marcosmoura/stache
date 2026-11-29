---
status: done
---

# 03 — Lifecycle and display changes

## Scope

Keeps parked windows correct across display changes, stop and start. Depends on 02. Files: `state/frames.rs` (`note_display_change`, `plan_and_issue`), `parking.rs`, `actor/mod.rs` (a stop turn), `module.rs` (teardown order), and the start reconciliation.

## Requirements

1. Display change (overview decision 9): no layout frame is ever written to a parked window. In that transition the window is parked again against its workspace's new screen, or the fallback display, never a gone one. `home` becomes the relayout target.
2. Stop (decision 10): before `quiesce` and the seal, one actor turn writes `home` to every parked window through the park/restore path. Teardown waits for those writes inside the frame-drain stage's budget. An unanswered write is a stop note, not an owed stage. The seal and "no frame after the seal" stay true.
3. Start: a tracked window whose frame passes `park_accepted` at a display corner is stranded. A tiled one is planned normally. A floating one gets default positioning once, on reveal.
4. Disable is a stop and follows requirement 2.

## Acceptance criteria

- [ ] Unplugging the park display: the parked windows are parked again on a connected display in the same transition, with no layout write. `home` is updated.
- [ ] A relayout while parked (resolution change): no layout frame is written to the parked windows, and they stay parked.
- [ ] **Stop with parked windows writes `home` before the seal** (`runtime_tests`: the effect order shows the restore writes ahead of the seal). With the write held, stop finishes within the drain budget, with a note and nothing owed.
- [ ] Start with a stranded tiled window plans it normally. A stranded floating window is positioned once when its workspace is revealed.

## Tests

`runtime_tests` for stop ordering, and state tests for display changes and stranded windows.

## Notes

- Native only: AppKit frame autosave across an application relaunch while parked. Documented as a limit in part 04.
- Implementation decisions (accepted 2026-11-29): the registry cancels the module token, which seals the runtime, before `stop`, so the stop restore runs once in that cancellation listener just before the seal (`stop_slot` calls it too; disable takes the same path). It waits only when windows are parked or restoring, bounded by the 2 s hop. A stranded floating window is always centred whatever `floating.default_position` says, and stranded detection runs on every reveal, once per window.
