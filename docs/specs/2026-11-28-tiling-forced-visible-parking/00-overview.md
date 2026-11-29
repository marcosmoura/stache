---
branch: fix/tiling-forced-visible-parking
---

# Tiling: park the windows of an application that is visible against Tiling's wish

Read when you plan or implement the 2026-11-28 fix for Finder (or any application) windows from a hidden workspace showing over the current one while an unmanaged dialog of that application is up. Drafted from the user's report and a live log on `main` at `92eab028`.

## Goal

When macOS shows an application that Tiling wants hidden, that application's tracked windows from non-visible workspaces leave the visible area at once. They come back to their layout only when they may be seen again. Whole-application hiding remains the isolation mechanism. Parking covers only the window in which the application is visible against the requirement.

## Background

Live evidence (2026-11-28, user report, debug log):

- The `files` workspace (Finder browser windows) is hidden. The user is on the terminal workspace and chooses Finder's "Empty Trash". Finder shows its confirmation, an `AXDialog` that Tiling does not manage. macOS activates Finder and unhides the whole application.
- Log: `20:57:03.815` Finder activated, `20:57:03.847` Finder unhidden, `20:57:06.149` hide Finder. For about 2.3 s the Finder browser windows sit over the terminal workspace.
- Since `69c317b7` the workspace no longer switches. After Cancel, Tiling hides Finder again (the `rehide` path), and the user sees that as a blink.

Code facts:

- `workspaces::visibility_requirement` builds one `AppVisibility` per application: `needed_by`, `inactive_in`, `hide_wanted`, `externally_hidden`, `host`, `rehide`. `rehide` is `pending_focus.rehide && pending_focus.unmanaged == Some(app)`.
- `PendingFocus::unmanaged` (state/mod.rs) is set when the active application's focused-window read finds an untracked focused window (`FocusOutcome::Unmanaged`, or a resolved token that is excluded or not adopted). An `Unresolved` read (no focused window yet, a failed read, an unreadable element) sets no mark; Tiling only reads again on a short bounded backoff (`PendingFocus::reread`). The mark ends on another activation, any intent, a focus on a visible workspace, a newly adopted window of the application, or its termination (`end_unmanaged`, `end_unmanaged_of`). `follow_focus` (state/transition.rs) refuses a focus on a hidden workspace under the mark and sets `rehide`.
- `VisibilityLedger::observe_shown` (visibility.rs) turns a show we did not send for a `Confirmed` hide into a `suppressed` entry ("shown outside Stache; not hidden again until needed"). `plan` drops the suppression when the app is needed or `rehide` is set.
- `frames::plan_and_issue` (state/frames.rs) writes frames per window from `desired_frames`. Attempts carry `animated`, `corrective` and settle echoes. `observe_growth` learns inferred minimums from reads that are larger than the target. `note_user_span`, `force_deviating` and the drag commit compare observed frames with targets.
- With SIP enabled, SkyLight `SLSSetWindowAlpha` and `SLSOrderWindow` on another process's window are accepted and do nothing (measured in the borders work). The public AX frame write is the only per-window lever.
- `borders/model.rs` reserves a `parked` set input ("Reserved: parked windows") for whichever spec lands second.

## Non-goals

- Replacing application hiding with parking for workspace switches. AeroSpace-style parking everywhere was rejected.
- Making the window from the moment macOS unhides the application until the first park write lands invisible. That is impossible without SkyLight (see Decisions, "Honest limit").
- Managing the dialog, or switching workspaces for it.
- The `InactiveWindowsStayVisible` conflict, where an application needed on a visible workspace also has windows on hidden ones. This spec does not change it (resolved question 1).
- Minimized, fullscreen, native-tab-inactive and suspended windows. They are never parked.

This spec revises the 2026-11-26 non-goal "never move windows off-screen to hide them". It does so only for the forced-visible case defined below.

## Decisions

Coordinates are AX global points with a top-left origin (y grows down). "Bottom-right" means `(maxX, maxY)` of a display's full bounds.

1. **Trigger (per application, recomputed every transition).** An application is _forced visible_ when the requirement does not need it (`needed_by` is empty, `host` is false), it has windows in `inactive_in`, and Tiling knows it is on screen against that wish. That is one of:
   - (a) `pending_focus.unmanaged == Some(app)` and `active_application == Some(app)`. This covers the case the ledger cannot: an application Tiling never hid has no ledger record, so (b) cannot see it.
   - (b) the ledger holds a "shown outside Stache" suppression for it, or an `Ambiguous` record while it reads visible.
   - (c) it reads shown (`externally_hidden == false`) while `hide_wanted` is true, **and the ledger holds no hide work for it**: no `PendingIssued`/`PendingPossible` record, no confirmation wait (`CONFIRMATION_TIMEOUT`, 1 s), and no hide planned by this turn's `reconcile_visibility`. The actor runs `reconcile_visibility` after the pure transition, so the transition alone cannot tell a planned hide apart. The actor therefore passes the ledger fact in, and computes (c) only after the plan of that turn is known. In practice (c) means an abandoned hide, or a visible application with no ledger record. A plain workspace switch never meets (c).

   **Activation never forces (option A).** While the application is active and its focus read is in flight (`pending_focus.inflight`), it is not forced by any trigger. While it is active and an `Unresolved` read waits for its re-read (`pending_focus.reread`, no read in flight between two tries), (b) and (c) do not force it either (live 2026-11-29: under load the unhide of a Cmd-Tabbed application was reported 2.6 s after the activation, between two reads, and parked it). Only (a) parks an active application. Today `focus_undecided` already makes `hide_wanted` false (workspaces.rs `focus_undecided`), `observe_shown` sets the suppression before the transition (actor/mod.rs, `observe_visibility`), and `follow_focus`/`on_focused` switch to the window's workspace. The answer decides. A resolved focus on a hidden workspace switches as today, with no park. An untracked focused window (`Unmanaged`) sets the unmanaged mark, and (a) parks in that same transition. `Unresolved` sets no mark and never parks: it only retries the read, and a later answer decides as above. So Cmd-Tab and Dock clicks never park. An application shown **without** activation (`open -g`, AppleScript, another application unhiding it) meets (b) or (c) and parks.

   The parked set is that application's tracked, managed, non-minimized, non-fullscreen, non-tab-inactive, non-suspended windows whose `desired.workspace` is not visible. Untracked or unmanaged windows (the dialog) are never touched.

2. **End conditions.** A window is _released_ (its restore is planned) when: its application is hidden again (hidden observation, or our hide confirmed); its workspace becomes visible; it is moved to a visible workspace; it is closed, minimized, untracked or becomes unmanaged; the application terminates; Tiling stops (part 03). A reload is not an end condition: parked records survive it, and a window whose workspace was removed or became visible by the reload is released by the rules above. Leaving the trigger while the application stays visible does not release, because releasing would show the windows over the current workspace.
   - **Mark ends with parked windows** (for example a click on another application): the application's suppression is dropped and it is hidden (today's rehide). The restore follows the hide.
   - **Application becomes needed while parked** (one of its windows moves to, or opens on, a visible workspace): the parked windows stay parked until their workspace is revealed. Its `InactiveWindowsStayVisible` conflict is not counted for windows that are parked.

3. **Park geometry.** Per window, the display is its workspace's `screen` if that display is connected, else the display under `home` (decision 4), else the main display. Never a display that is gone. The size is kept. The top-left corner goes to `(maxX - 1, maxY - 1)`. If another display adjoins that corner, the bottom-left corner is used instead (`x = minX - width + 1`, `y = maxY - 1`) so the window never lands on a neighbour. macOS clamps windows back on screen, so a read-back frame counts as parked (`park_accepted`) when less than `PARK_SLIVER_MAX` (48 points) of at least one axis overlaps any display's visible frame (the native check showed macOS keeping about 52 points vertically while accepting the 1 point horizontal sliver). Otherwise the park failed (decision 8). Pure function, tested with one display, two side by side, two stacked and mismatched heights.

4. **Home frame.** `ParkRecord { park: Rect, home: Rect, attempt, failed }`. `home` is the last observed frame of the window that is not a park frame, captured before the first park write. A restore writes `home`. `desired_frames` plans only visible and relayout workspaces, and floating windows have no remembered frame (`pinned` is one-shot), so `home` is the only restore target. After the reveal, the ordinary plan corrects a tiled window to its slot. A floating window keeps `home`.

5. **Isolation.** While a `ParkRecord` exists, and for the settle echoes of the restore write, observed frames are not user input. They are skipped by `observe_growth`, `note_user_span`, `force_deviating`, `reset_externals`, passive drag capture and ratios, and do not update `home`. The planner's first reveal write after a restore is an ordinary plan with ordinary echoes, not a user span. Parking never writes `floating`, `pinned` or ratios.

6. **Restore ordering.** The window is never seen at the corner and never on the wrong workspace:
   - Hidden again: the restore is written after the hide is confirmed, while the application is hidden. AX writes to hidden applications work and never unhide (2026-11-26 display relayout).
   - Workspace revealed while the application is hidden: `AppVisibility.restore_pending` is set, and the ledger's `plan` does not unhide while it is set. The focus intent's unhide (`execute_focus`) honours the same flag. The wait ends when every restore write is acknowledged, or after `FRAME_PLAN_DEADLINE` (2 s).
   - Workspace revealed while the application is forced visible: the restore writes are queued first in the application's write lane (actor/lanes.rs) in the same transition. There is no ordering across applications, and none is needed.

7. **Own write path.** Park and restore writes are direct, `corrective`, never animated, and skip `animation_fallback`. Their attempt lives in `ParkRecord.attempt` and never touches `records.attempt`. They bypass the planner's gates: in-flight cancellation, the drag early return, the unsettled skip, the hidden-application skip (an external Cmd-H must not block a restore) and the `MAX_IN_FLIGHT_FRAMES` cap. A park write supersedes an in-flight animation of that window.

8. **Failed park.** A rejected, timed-out or never-issued (`NotIssued`) write, or a readback outside `park_accepted`, is retried once in the same transition. A park write still unanswered when its window is released is not retried; its late answer, when it did not land and was not superseded, still counts in `failed`. Then the window stays where it is, marked `failed` with the AX reason. While the unmanaged mark holds, nothing else happens. The hide is requested once the mark ends, through the rehide path. An application whose hide was abandoned is not requested again; only `rearm_abandoned` re-arms it. Failure never blocks other windows or applications. A failed restore uses the same one retry; its window stays out of borders until a restore lands.

9. **Display changes.** `note_display_change` marks every workspace for relayout, and `plan_and_issue` writes hidden-workspace windows. The hidden-application skip does not cover a forced-visible application. Rule: a display change never writes a layout frame to a parked window. In the same transition the window is parked again against its workspace's new screen (decision 3 fallback), and `home` becomes the relayout target.

10. **Lifecycle.** Stop runs one actor turn before quiesce and seal that writes `home` to every parked window through the same path. Teardown waits for those writes inside the frame-drain stage's budget; an unanswered one is a stop note, never owed. On start, a tracked window whose frame passes `park_accepted` at a display corner is _stranded_. A tiled one is planned normally; a floating one gets default positioning once, on reveal. Remaining limit: a crash with Tiling then left disabled, or an application relaunched while parked (frame autosave keeps the corner), can leave windows at a corner. Window ▸ Move & Resize, or Zoom, brings them back.

11. **Diagnostics.** `tiling query status`: one line per parked application, `parked: <name> (<bundle id>): <n> windows; <trigger>; since <ms> ms`, and `parking: parks <n>, restores <n>, failed <n>, clamped <n>, echoes ignored <n>`. JSON adds `parking: {active: [{application, name, bundleId, windows, trigger, sinceMs}], parks, restores, failed, clamped, echoesIgnored}`, `trigger` one of `unmanagedFront` | `shownOutside` | `ambiguous` | `observedShown`. Debug log lines with `[t+<ms>ms]`: `park <app>: <n> windows (<trigger>)`, `restore <app>: <n> windows (<cause>)`, `park failed <app>: <window> (<reason>)`.

12. **Borders.** The reserved `parked` input is filled by `TilingState.restore_pending`: windows on a now-visible workspace whose restore is unacknowledged or failed are not bordered (part 04). Parked windows sit on hidden workspaces, which `border_model` never borders.

13. **Honest limit.** macOS unhides the whole application before Tiling hears about it. The exposure is the unhide notification, plus the focus read (the activation decides first, decision 1), plus one AX write. That is tens of milliseconds, more for a busy application. The 2.3 s exposure shrinks to that, never to zero. The blink after Cancel goes away, because the windows hidden again are already parked.

## Parts

| Part                               | Summary                                                                      | Status |
| ---------------------------------- | ---------------------------------------------------------------------------- | ------ |
| [01](01-parking-model.md)          | Pure trigger, parked set, `home`, geometry, isolation                        | done   |
| [02](02-park-and-restore.md)       | Park/restore write path, hide/unhide ordering, failures, status and bindings | done   |
| [03](03-lifecycle-and-displays.md) | Display changes, stop restore, stranded windows on start                     | done   |
| [04](04-borders-and-docs.md)       | Borders `parked` input, feature docs, native check                           | done   |

## Resolved questions

The user decided on 2026-11-28:

1. `InactiveWindowsStayVisible` is not parked; the documented partial-isolation limit stays.
2. An application shown without activation (`open -g`, AppleScript, another application unhiding it) parks its hidden-workspace windows. An activation (Cmd-Tab, Dock click) is decided by the focus read and switches workspaces instead (decision 1).
3. Bottom-right corner, a 1 point sliver, and a 48 point clamp tolerance.
4. Tiling still hides the application again when the dialog closes (today's rehide).
5. A park failure does not hide the application while its dialog is up; it is hidden after the mark ends, through the rehide path (decision 8).

## Verification

- Pure, state and `runtime_tests` scenarios per part (`cargo test -p stache-tiling`), `bun run lint`, `bun run format:check`, `bun run generate-schema` with no diff afterwards.
- Native only (the fake arena neither clamps like macOS nor autosaves frames): clamping of the park frame, AppKit frame autosave, exposure latency.
- Native check with the user's approval before the launch: release build, `files` hidden, Finder → Empty Trash from the terminal workspace. Expected: browser windows gone within the latency, dialog visible, Cancel without a blink, switching to `files` shows the windows in place. Repeat with `open -g` of a hidden application (parks) and Cmd-Tab to it (switches, no park). Stop Tiling while parked: windows return.

## Affected docs

- `docs/features/tiling.md` (listed in part 04).
- `docs/architecture/ipc.md` and `src/ui/src/ipc/bindings.gen.ts` (part 02).
- `src/crates/modules/tiling/src/borders/model.rs` module doc.
