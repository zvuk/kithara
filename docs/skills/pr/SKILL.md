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

Use when drafting or updating a PR description, summarizing a branch, or
filling `docs/workflows/pr-description.md`. Do not use for commits (`commit`)
or code hygiene (`code-hygiene`).

## Prerequisites

- Git checkout with a known base ref (`main` or upstream tracking branch).
- Canonical template at `docs/workflows/pr-description.md`.

## Instructions

### 1. Inspect branch history and diff

1. Compare `HEAD` to upstream or `git merge-base HEAD main`.
1. Run `git log`, `git diff --stat`, and focused `git diff` commands.
1. With zero commits ahead, inspect `git status --short` and working diffs.
1. With commits and uncommitted edits, include uncommitted edits only if asked
  (offer `commit` first).

### 2. Follow `docs/workflows/pr-description.md`

1. Use exact headings: `## Summary`, `## Behavior / scope`, `## Validation`,
  `## Surface impact`, and `## Risks / follow-ups`.
1. Write `## Summary` as short prose explaining why and impact.
1. Cite only observed passing commands; list skipped checks under `not run:`.
1. Write `none` for unchanged `Public API`, `Platform/runtime`, or
  `Perf-sensitive paths`.

### Formatting guidelines

- Ground every claim in checked commits, diffs, and outputs.
- Keep `## Behavior / scope` crisp (`- contract or behavior:`,
  `- affected area:`).
- Never invent test results, benchmarks, or tickets.

## Examples

- **Trigger - committed branch**: *"Draft a PR description against main."*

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

- **Trigger - uncommitted edits**: inspect `git diff` / `git diff --cached`,
  draft notes, and offer `commit` first.
- **Do NOT trigger**: *"Commit these staged files"* -> use `commit`.

## Limitations

- Cannot check remote CI status unless fetched or shown in output.
- Inspect large diffs per subsystem instead of trusting `--stat` alone.

## Troubleshooting

- **Detached HEAD or missing upstream**: use `git merge-base HEAD main` (or
  `production/main`) and name that base.
- **Zero commits ahead**: use working-tree `git diff` and note edits are
  uncommitted.
- **Partial validation**: list run commands under `## Validation` and skipped
  suites under `not run:`.
