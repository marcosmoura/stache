# Agent workflow

Read when you start a task and need to decide how to run it, or when you change the agent setup.

Stache uses the [agent-workflow plugin](https://github.com/marcosmoura/agent-workflow) (Claude Code and OpenCode). The plugin holds the flow, the spec format, the merge gate and the agents (`worker`, `reviewer`, `spec-reviewer`, `explorer`). The session you talk to is the lead: for anything beyond a question or a fix of a line or two, it follows the plugin's `workflow` skill. This repository adds:

- [`.agents/workflow.json`](../.agents/workflow.json): settings (checks, models, one part at a time, one review per branch, worktree setup).
- [`.agents/roles/lead.md`](../.agents/roles/lead.md): the lead's additions (resuming a slug, native-run approvals, identities).
- `.agents/roles/<agent>.md`: Stache's rules for `worker`, `reviewer` and `spec-reviewer`.
- [`specs/TEMPLATE.md`](specs/TEMPLATE.md): the format of a spec and its parts; see [specs/README.md](specs/README.md).

## Harness files

- Claude Code: `.claude/settings.json` enables the plugin and denies the built-in explore agents.
- OpenCode: `.opencode/opencode.jsonc` loads the plugin, sets each agent's model, and disables the built-in `plan`, `explore` and `general` agents, so `build` is the only primary agent.

## Worktrees

- Location: `.worktrees/<slug>` (gitignored, and ignored by oxlint, oxfmt, lint-staged and the Vite watcher).
- Each worktree has its own `node_modules` and `target/`. The first build is slow.
- In a linked worktree, `bun install` runs `scripts/prepare.ts`, which skips Husky so the shared hook configuration stays untouched.
