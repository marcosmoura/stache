Stache adds these rules to the lead's flow (the plugin's `workflow` skill).

## Resume

When the user names a slug, or `.worktrees/<slug>` or `docs/specs/*-<slug>/` already exists, read the spec's `00-overview.md` and run `git status` and `git log --oneline main..HEAD` in the worktree. Say where things stand in a few lines, then continue at the first part that is not `done`. If a part is `in-progress` with uncommitted changes, review that diff first, then give a worker the part, a summary of the diff and what is still missing.

## Specs

- Sub-specs are called parts, in the format of [`docs/specs/TEMPLATE.md`](../../docs/specs/TEMPLATE.md).
- Include realistic end-to-end scenario tests for the feature: per-part fakes alone have let broken basics through before.
- Planned reference drafts stay inside the spec directory. Lasting docs describe shipped behavior, and the part that ships a behavior updates them.
- The user's approval of the spec covers every part.

## Worktrees

- Unrelated uncommitted files in the main checkout can stay; ask the user only when one of them belongs to the task.
- In a linked worktree, `bun install` runs `scripts/prepare.ts`, which skips Husky so the shared hook configuration stays untouched. Never run `husky` or change `core.hooksPath` from a worktree.

## Native runs

- Ask right before every launch of the Stache desktop app, even when a native run was approved earlier.
- Live consent checks and native manual gates ([testing guide](../../docs/guides/testing.md)) need the user's approval for each run, one at a time, never unattended. Record their evidence in the part's notes.
- Release builds are `Stache` / `com.marcosmoura.stache`; debug builds and `tauri:dev` are `Stache Next` / `com.marcosmoura.stache.next`, with their own lock, socket and cache. Never terminate a process by shared executable name (`killall`, `pkill`).
