# Spec template

Read when you write a spec or one of its parts.

## `00-overview.md`

```markdown
---
branch: feat/<slug>
---

# <Title>

## Goal

## Non-goals

## Decisions

## Parts

| Part               | Summary | Status |
| ------------------ | ------- | ------ |
| [01](01-<part>.md) | …       | draft  |

## Affected docs
```

## Part file (`NN-<part>.md`)

```markdown
---
status: draft # draft | in-progress | done | skipped
---

# NN — <Part title>

## Scope

## Requirements

## Acceptance criteria

- [ ] …

## Tests

## Notes
```
