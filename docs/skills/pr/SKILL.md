---
name: pr
description: Use when drafting pull request descriptions from branch commits and diffs via docs/workflows/pr-description.md.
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

Generate accurate, reviewer-oriented pull request descriptions strictly grounded in branch commits, diffs, and observed validation evidence.

## Purpose

Use this skill when the user asks to write or update a PR description, summarize a branch for code review, or populate `docs/workflows/pr-description.md`.

Do not use this skill to write commit messages (use `commit`) or to audit code hygiene (use `code-hygiene`).

## Prerequisites

- Git checkout with an identifiable base ref (`main` or upstream tracking branch).
- Canonical template available in `docs/workflows/pr-description.md` (single source of truth—never invent a competing PR template).

## Instructions

1. **Resolve the merge base** cleanly using bounded Git commands:

```bash
base_ref=$(git rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' 2>/dev/null || echo main)
merge_base=$(git merge-base HEAD "$base_ref")
```

1. **Inspect committed history and bounded diff stats**:

```bash
git log --oneline "${merge_base}..HEAD"
git diff --stat "${merge_base}..HEAD"
git diff "${merge_base}..HEAD"
```

1. **Inspect uncommitted changes cleanly**:

- If `${merge_base}..HEAD` has no commits, inspect `git status --short`, `git diff`, and `git diff --cached` and draft from those working-tree changes.
- If commits already exist AND staged/unstaged edits are present, include uncommitted edits only if requested, and offer to commit them first before finalizing the PR description.

1. **Follow `docs/workflows/pr-description.md` structure**:

- Write in English matching the canonical headings (`## Summary`, `## Behavior / scope`, `## Validation`, `## Surface impact`, `## Risks / follow-ups`).
- Write `## Summary` as concise reviewer-focused prose explaining motivation and impact rather than a mechanical bullet dump.
- Cite only commands actually observed passing or explicitly note unexecuted checks under `not run:`.
- Never leave impact fields implicit: state `none` when `Public API`, `Platform/runtime`, or `Perf-sensitive paths` are unchanged.

### Formatting guidelines

- Derive every claim exclusively from verified commits, diffs, and tool outputs.
- Keep `## Behavior / scope` crisp (`- contract or behavior:` and `- affected area:`).
- Do not fabricate test results, benchmarks, or follow-up tickets not present in repository evidence.

## Examples

- **Should trigger — committed feature branch**:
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

- **Should trigger — uncommitted local prototype**:
  User: *"Summarize my unstaged changes as PR notes."* -> inspects `git diff` + `git diff --cached`, drafts notes, offers `commit` first.
- **Should NOT trigger — creating commits**:
  *"Commit these staged files"* -> handle via `commit`.

## Limitations

- Cannot verify remote CI check statuses unless fetched explicitly or observed in tool output.
- Very large diffs should be inspected per subsystem rather than summarized blindly from `--stat` alone.

## Troubleshooting

- **Detached HEAD or missing upstream tracking branch**: Fall back explicitly to `git merge-base HEAD main` (or `production/main`) and note the comparison base in the draft.
- **Branch has zero commits ahead of base**: Do not report an empty PR; fall back to working-tree diff (`git diff`) and note that changes are uncommitted.
- **Validation was partial or skipped**: Record exact subset commands under `## Validation` and list unverified suites under `not run:` rather than claiming full CI pass.
