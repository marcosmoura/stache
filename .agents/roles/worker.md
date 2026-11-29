Stache adds these rules to your role.

- Rust code must pass the workspace Clippy lints (pedantic and nursery) with warnings as errors, and `cargo fmt`, the first time.
- When a part changes config types, socket or Tauri DTOs, regenerate their outputs with `bun run generate-schema` and `bun run generate-bindings`, and say so in your report: the lead runs `bun run check:generated`.
- Planned APIs are not shipped APIs: name an API as existing only when it is in the code.
- Never launch the Stache desktop app, run a native manual gate or touch real devices (audio, power, Music); tests use the fake backends. Never terminate a process by shared executable name (`killall`, `pkill`).
- Update the doc in `docs/` that describes behavior you changed, in the same change.
