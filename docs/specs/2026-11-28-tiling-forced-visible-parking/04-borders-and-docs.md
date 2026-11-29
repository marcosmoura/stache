---
status: done
---

# 04 — Borders, docs and native check

## Scope

Adds the reserved `parked` input to the border model, documents the behaviour, and runs the native check. Depends on 03. Files: `borders/model.rs` (input, module doc), `state/mod.rs` (the set lives in `TilingState`, because `border_model` reads only the state), the borders scenario tests, and `docs/features/tiling.md`.

## Requirements

1. `border_model` borders only windows on visible workspaces, so a parked window is never a candidate. The input that matters is `TilingState.restore_pending: BTreeSet<WindowInstance>`: windows on a now-visible workspace whose restore is not yet acknowledged, plus windows whose restore failed. They are never bordered until a restore lands.
2. Module doc: the "Reserved: parked windows" paragraph says that the input exists and is available for other parking uses.
3. `docs/features/tiling.md` changes:
   - "Layout slots of runtime-hidden applications… Nothing is written to such a window while its application reads hidden": add the exception that park and restore writes go to hidden applications.
   - "No persistence": state the stranded-window limit and the recovery (Window ▸ Move & Resize, or Zoom).
   - Lifecycle **Stop**: the stop restore turn before the seal, inside the drain budget. "No frame is written after the seal" stays.
   - "Diagnosing a quiet desktop" log list: the `park`, `restore` and `park failed` lines.
   - The dialog rule: the trigger, option A (activation decides first), end conditions, geometry and coordinate space, and the honest latency limit.
   - Status `parking`, Borders (a pending restore is not bordered), and the inactive-workspaces notes (off-screen moves happen only in this case).
4. Native check as in the overview's Verification, with the user's approval right before the launch.

## Acceptance criteria

- [x] Borders scenario: a reveal with a held restore write shows no overlay until the restore is acknowledged, then the border appears. A failed restore stays unbordered.
- [x] The module doc and the feature doc are updated as listed.
- [x] Native check reported: the exposure from the log (unhide to park acknowledged), no blink after Cancel, no corner flash on the switch to `files`, no park on Cmd-Tab, and windows returned after stop.

## Tests

Border model pure tests and one engine scenario. The native check is manual and logged in the report.

- Native check (2026-11-28/29, release build, real desktop): Finder Empty Trash from `terminal` parked Finder's window 43 ms after its activation (`unmanagedFront`), restored it once Finder was hidden again, and never switched workspaces; the switch to `files` showed the windows in place with no corner border; Cmd-Tab to Zed, Ghostty and Device Hub parked nothing. Found and fixed during the check: the clamp tolerance (one axis is enough), parking an activated application whose focus read was still pending, and the late park-failure count. Not observed natively: stopping Tiling while windows were parked (nothing was parked at any restart); covered by the runtime tests only.
