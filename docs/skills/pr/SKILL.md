---
name: pr
description: Use when drafting pull request descriptions from branch commits and diffs using docs/workflows/pr-description.md.
metadata:
  author: kithara-team
  version: "1.0.0"
  tags:
    - kithara
    - pr
    - workflow
    - review
---

# PR Description

Write accurate PR descriptions grounded in branch commits, diffs, and observed
validation output.

## Purpose

Use this skill when the user asks to write or update a PR description,
summarize a branch for review, or fill `docs/workflows/pr-description.md`.

Do not use this skill to write commit messages (`commit`) or check code hygiene
(`code-hygiene`).

## Prerequisites

- Git checkout with a known base ref (`main` or upstream tracking branch).
- Canonical template at `docs/workflows/pr-description.md`. Do not invent a
  competing template.

## Instructions

### 1. Inspect branch history and diff

1. Compare `HEAD` to the upstream branch or `main` merge base.
1. Run `git log`, `git diff --stat`, and focused `git diff` commands.
1. If there are no commits ahead of base, inspect `git status --short` and
  working-tree diffs.
1. If both commits and uncommitted edits exist, include uncommitted edits only
  when asked. Offer `commit` first.

### 2. Follow `docs/workflows/pr-description.md`

1. Use the exact English headings: `## Summary`, `## Behavior / scope`,
  `## Validation`, `## Surface impact`, and `## Risks / follow-ups`.
1. Write `## Summary` as short reviewer-focused prose explaining why and impact.
1. Cite only commands observed passing. List skipped checks under `not run:`.
1. Write `none` explicitly when `Public API`, `Platform/runtime`, or
  `Perf-sensitive paths` did not change.

### Formatting guidelines

- Ground every claim in checked commits, diffs, and tool outputs.
- Keep `## Behavior / scope` crisp (`- contract or behavior:` and
  `- affected area:`).
- Do not invent test results, benchmarks, or tickets absent from repo evidence.

## Examples

- **Trigger - committed feature branch**:
  User: *"Draft a PR description for this branch against main."*
  Example output:

```md
## Summary
Align repository skills and thresholds with deterministic Tier 1 validation so schema and style gates run reproducibly offline without blocking vendor-generated OpenSpec skills.

## Behavior / scope
- contract or behavior: Enforce byte limits on owned skills and add deterministic per-skill Tier 1 validation
- affected area: `docs/skills/`, `.config/style/thresholds.toml`

## Validation
- `just fmt check`
- `just lint fast`
- not run: live mobile UI suite (desktop tooling change only)

## Surface impact
- Public API: none
- Platform/runtime: tooling surface
- Perf-sensitive paths: none

## Risks / follow-ups
- Upstream OpenSpec vendor templates remain unmodified until regenerated.
```

- **Trigger - uncommitted local prototype**:
  User: *"Summarize my unstaged changes as PR notes."* -> inspect `git diff` and
  `git diff --cached`, draft notes, and offer `commit` first.
- **Do NOT trigger - creating commits**:
  *"Commit these staged files"* -> use `commit`.

## Limitations

- Cannot check remote CI statuses unless fetched or shown in tool output.
- Inspect large diffs per subsystem instead of trusting `--stat` alone.

## Troubleshooting

- **Detached HEAD or missing upstream branch**: Use
  `git merge-base HEAD main` (or `production/main`). Name that base in the draft.
- **Zero commits ahead of base**: Use the working-tree `git diff`. State that
  edits are uncommitted.
- **Partial or skipped validation**: List exact commands run under
  `## Validation` and skipped suites under `not run:`. Do not claim full CI
  pass.
