---
status: draft
---

# 03 — Borders, docs and native check

## Scope

This part adds the reserved `parked` input to the border model, documents the behaviour, and runs the native check. It depends on 02. Files: `borders/model.rs` (`border_model` input, module doc), `borders/engine.rs` if batching needs it, the borders scenario tests, and `docs/features/tiling.md`.

## Requirements

1. `border_model` takes `parked: &BTreeSet<WindowInstance>`, which holds parked windows and windows whose restore has not been acknowledged. Those windows are never bordered. An existing overlay is removed in the batch of the park.
2. Update the "Reserved: parked windows" module doc: the input exists, and the snapshot-animation spec reuses it.
3. `docs/features/tiling.md` covers the dialog rule (parking while forced visible), the trigger and end conditions, the geometry, the honest latency limit, Status (`parking`), Borders (parked windows are not bordered) and the inactive-workspaces notes (off-screen moves happen only in this case).
4. Native check as in the overview's Verification, with the user's approval right before the launch.

## Acceptance criteria

- [ ] Borders scenario: a bordered window that gets parked loses its overlay in the park's batch, and none is created while it is parked or its restore is pending. After the restore is acknowledged, the border returns.
- [ ] The module doc and the feature doc are updated as listed.
- [ ] Native check reported: the exposure time from the log (unhide to park acknowledged), no blink after Cancel, and no corner flash on the switch to `files`.

## Tests

Border model pure tests and one engine scenario. The native check is manual and logged in the report.

## Notes

- If the snapshot-animation spec lands first with its own `parked` input, reuse it and union the two sets.
