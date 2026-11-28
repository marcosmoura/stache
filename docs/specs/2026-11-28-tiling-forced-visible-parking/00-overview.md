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
- `PendingFocus::unmanaged` (state/mod.rs) is set when the active application's focused-window read resolves to no tracked window. It ends on another activation, any intent, a focus on a visible workspace, a newly adopted window of the application, or its termination (`end_unmanaged`, `end_unmanaged_of`). `follow_focus` (state/transition.rs) refuses a focus on a hidden workspace under the mark and sets `rehide`.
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

1. **Trigger (per application, recomputed every transition).** An application is _forced visible_ when the requirement wants it hidden or not needed (`needed_by` is empty, `host` is false), it has windows in `inactive_in`, and Tiling knows it is on screen against that wish. That is one of:
   - (a) `pending_focus.unmanaged == Some(app)` and `active_application == Some(app)`;
   - (b) the ledger holds a "shown outside Stache" suppression for it, or an `Ambiguous` record while it reads visible;
   - (c) the ledger saw it shown (`externally_hidden == false`) while `hide_wanted` was true and a hide of ours is not in flight.

   The parked set is that application's tracked, managed, non-minimized windows whose `desired.workspace` is not visible. Its windows on visible workspaces (there are none by definition here) and its untracked or unmanaged windows (the dialog) are never touched.

2. **End conditions.** A window leaves the parked set (is _released_) when any of these holds: the application is hidden again (hidden observation, or our hide confirmed); its workspace becomes visible; the window is moved to a visible workspace; it is closed, minimized, untracked or becomes unmanaged; the application terminates; Tiling is disabled, sealed or reloaded. Leaving the trigger (the mark ends and nothing else holds) while the application is still visible does not release on its own. The windows stay parked until one of the conditions above, because releasing them would show them over the current workspace.
3. **Park geometry.** The park position is computed per window from the display its workspace lives on (`workspace.screen`), falling back to the display under the window's last frame. The window keeps its current size and is placed so that its top-left corner is at the bottom-right corner of that display's full bounds, minus a 1 point sliver (`x = maxX - 1`, `y = maxY - 1`). That is AeroSpace's corner, chosen because macOS keeps at least part of a window on some display. If the corner lies on the boundary with another display, the opposite corner is used (bottom-left: `x = minX - width + 1`) so the window never lands on a neighbour. When the read-back frame differs because macOS clamped it (it pulls title bars on screen), the clamped frame is accepted as parked if less than `PARK_SLIVER_MAX` (48 points) of each axis overlaps any display's visible frame. Otherwise the park counts as failed (decision 8). The size is never changed, so minimum sizes do not matter. The geometry is a pure function, tested against one display, two side by side, two stacked, and mismatched heights.
4. **Isolation from user-frame logic.** A parked window has a `parked` record holding its park frame. While it is parked, and for its settle echoes after it is released, its observed frames are not user input: they are skipped by `observe_growth` (no inferred minimum), by external-move and resize detection (`note_user_span`, `force_deviating`, `reset_externals`), by passive drag gesture capture, and by workspace ratios. The planner's desired frame for the window stays its tiled target or remembered floating frame. Parking never overwrites `floating` frames or ratios. Park reads are absorbed as echoes and counted.
5. **Restore ordering.** Each case is ordered so that the window is never seen at the corner and never seen on the wrong workspace:
   - Application hidden again: the restore write (target frame) is issued after the hide is confirmed, while the application is hidden. AX writes to hidden applications work and never unhide (as in the 2026-11-26 display relayout). The window is back in place before any later reveal.
   - Workspace becomes visible: the restore write is issued before the application is unhidden. If the application is already visible (forced), the restore write is part of the same transition as the switch and goes out before any other write of that switch.
   - The unhide that the reveal would normally send waits until the restore writes are acknowledged, or until the existing frame-write deadline times out. The application is never unhidden over a parked window.
6. **Instant.** Park and restore writes are never animated. They are direct writes, `corrective`, and they bypass the animation decision and `animation_fallback`. A park cancels any in-flight animation of that window.
7. **Diagnostics.** `tiling query status` gets one line per parked application, `parked: <name> (<bundle id>): <n> windows; <trigger>; since <ms> ms`, and a counter line, `parking: parks <n>, restores <n>, failed <n>, clamped <n>`. JSON gets an additive `parking` object: `{active: [{application, name, bundleId, windows, trigger, sinceMs}], parks, restores, failed, clamped}`, with `trigger` being one of `unmanagedFront` | `shownOutside` | `ambiguous` | `observedShown`. Debug log lines carry `[t+<ms>ms]`: `park <app>: <n> windows (<trigger>)`, `restore <app>: <n> windows (<cause>)`.
8. **A failed park.** If the write is rejected or times out, or the readback is outside the sliver tolerance, the window is retried once in the same transition. After that it is left where it is, marked `failed` in status with the AX reason, and a hide of the application is requested as today (the existing ledger path, the suppression dropped for that application). Failure never blocks the restore of the application's other windows or other applications. A failed restore uses the existing frame-write retry. Its window stays out of borders until a restore lands.
9. **Borders.** The border model gets the reserved `parked: &BTreeSet<WindowInstance>` input. A parked window, or one whose restore has not been acknowledged, is never bordered, and an existing overlay is removed in the same batch as the park write. The module doc paragraph is updated to say that the input exists and that the snapshot-animation spec reuses it.
10. **Honest limit.** macOS unhides the whole application before Tiling hears about it. Between the unhide (`.847` in the log) and the park write being applied, the hidden workspace's windows are visible: one notification hop plus one AX write round trip, expected to be tens of milliseconds and longer for a busy application. The 2.3 s exposure shrinks to that latency. It does not reach zero. The blink after Cancel goes away, because the windows hidden again are already parked.

## Parts

| Part                         | Summary                                                                  | Status |
| ---------------------------- | ------------------------------------------------------------------------ | ------ |
| [01](01-parking-model.md)    | Pure trigger, parked set, park geometry, isolation from user-frame logic | draft  |
| [02](02-park-and-restore.md) | Park/restore effects, ordering against hide/unhide, failures, status     | draft  |
| [03](03-borders-and-docs.md) | Borders `parked` input, feature docs, native check                       | draft  |

## Resolved questions

The user approved every default on 2026-11-28:

1. `InactiveWindowsStayVisible` (an application needed on a visible workspace that also has windows on hidden ones) is not parked; the documented partial-isolation limit stays.
2. A plain observed show with no mark and no suppression (for example a Dock click on a hidden application) parks.
3. Bottom-right corner, a 1 point sliver, and a 48 point clamp tolerance.
4. Tiling still hides the application again when the dialog closes (today's rehide).
5. A park failure does not hide the application while its dialog is up; it is hidden after the dialog closes, through the existing rehide path.

## Verification

- Pure and scenario tests per part (`cargo test -p stache-tiling`), `bun run lint`, `bun run format:check`.
- Native check with the user's approval before the launch: release build, `files` workspace hidden, Finder → Empty Trash from the terminal workspace. Expected: browser windows gone within the AX write latency, dialog visible, Cancel without a blink, and switching to `files` shows the windows in place, never at the corner. Repeat with a Dock click on a hidden application (resolved question 2).

## Affected docs

- `docs/features/tiling.md`: the dialog rule, "Hide/unhide never gets stuck", Status, Borders and the inactive-workspaces notes.
- `src/crates/modules/tiling/src/borders/model.rs` module doc.
