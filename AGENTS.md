# AGENTS.md

**Stache** is a macOS 26+ Tauri 2 tray-only skeleton. Typed configuration,
the standalone CLI and the control-socket foundation ship; runtime modules do not.
New sources live in `src/crates/` and `src/ui/`; root configs/scripts/docs remain at repository root.

## Essentials

- Package manager: Bun 1.4.4.
- Rust: retained nightly/rustfmt, workspace Clippy pedantic + nursery, warnings as errors.
- UI: React + TypeScript + StyleX + React Compiler/Vite; TanStack Query, zustand, Motion, Hugeicons.
- UI tests: Vitest browser mode + Playwright Test e2e, both WebKit, not Bun's test runner.

```sh
bun run tauri:dev   # development identity: Stache Next, com.marcosmoura.stache.next
bun run lint
bun run format:check
bun run test        # test:ui + test:e2e + test:scripts + test:native
bun run test:ui:coverage
bun run release     # ad-hoc DMG/zip/SHA256SUMS in target/release-artifacts
bun run release:publish   # draft GitHub release of a --self-sign build; never publishes
bun run generate-schema
cargo run -q -p stache-app --bin stache -- schema   # one binary, CLI mode
bun run format # explicit mutation
```

Start at [docs/index.md](docs/index.md), then read only task-relevant docs.
Root checks exclude build/generated/worktree inputs.

## Workflow

This repository uses the agent-workflow plugin (Claude Code and OpenCode). Its settings are in
`.agents/workflow.json`. The session the user talks to is the lead: for anything beyond a question
or a fix of a line or two, it follows the plugin's `workflow` skill, with Stache's additions in
[.agents/roles/lead.md](.agents/roles/lead.md). See [docs/workflow.md](docs/workflow.md).

## Hard rules

- Ask approval of the spec before implementing it; planned APIs are not shipped APIs.
- Update behavior docs in the same change. Preserve archived historical instructions.
- Never set git identity. Linked-worktree prepare must not change shared hook configuration.
- Release builds are `Stache` / `com.marcosmoura.stache`; debug builds and `tauri:dev` are `Stache Next` /
  `com.marcosmoura.stache.next` with their own lock, socket and cache. Never terminate a process by shared executable name.
