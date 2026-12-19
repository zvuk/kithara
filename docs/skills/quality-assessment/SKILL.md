---
name: quality-assessment
description: Use when building or interpreting repository quality assessments with just quality assess for crates or modules.
metadata:
  author: kithara-team
  version: "1.0.0"
  tags:
    - kithara
    - quality
    - architecture
    - assessment
---

# Quality Assessment

Build deterministic workspace, crate, or module health assessments with
`just quality assess`. Keep tool telemetry separate from agent interpretation.

## Purpose

Use this skill for code health, complexity, duplication, technical debt, deep
analyzer sweeps, or comparisons against an earlier assessment.

Do not use this skill to strip comments in a diff (`code-hygiene`) or run a
quick commit check (`just lint fast`).

## Prerequisites

- Kithara checkout with `just` and built `xtask` / `kithara-devtools`.
- Codex UI metadata in `agents/openai.yaml`. Keep frontmatter `name` equal to
  the directory name.

## Instructions

### 1. Map the request to `just quality assess` flags

Use these flags directly (do not run `just --list`):

| Scope or depth | Options |
| --- | --- |
| Standard production health report | *(no options)* |
| Full workspace including tests and tooling | `--profile complete` |
| Deep analyzers, CRAP, perf, concurrency, platforms | `--depth deep` |
| Single crate | `--crate <cargo-package>` |
| Single module subtree | `--module <cargo-package>::<module-path>` |
| Delta against previous report | `--baseline <assessment.json-or-dir>` |
| Render from compatible existing artifacts | `--reuse-existing` |

- Map `"full"`, `"deep"`, or `"all tools"` to `--depth deep`. Add
  `--profile complete` only when tests, tooling, or all surfaces are requested.
- Never auto-run workspace `cargo-mutants` (`not-applicable` by policy). Run it
  on a bounded crate or module only when requested.

### 2. Run and check artifacts

1. Confirm the checkout path and run `just quality assess <OPTIONS>`.
1. Read `manifest.json` in the output directory first.
1. Status `complete` means all required stages passed.
1. Status `partial` means report failed `stages/*.json` and logs. Never claim
  complete health.
1. Read `assessment.json` for exact values and `assessment.md` for summaries.
1. Check coverage tags: `executed`, `reused`, `covered-by`, `not-applicable`,
  `evidence-gap`. Do not claim a SHA artifact covers dirty edits.

Canonical artifact owners: `target/architecture/<revision>/`,
`target/similarity/<revision>/`, `target/health-report.md`,
`target/quality-report.md`, `target/quality-lab/<revision>/`, `stages/`, and
`logs/`.

### 3. Interpret verdicts strictly

- Workspace refactor threshold: `100` debt units. Crate or module threshold:
  `max(1, ceil(100 * scope_LOC / workspace_LOC))`. Target debt is `0`. Any
  baseline increase is a regression.
- `refactor` needs a hard invariant break, threshold or regression breach, or
  two-tool agreement at the same site (`ACI` or similarity alone yields
  `investigate`).
- Lead reports with verdict, status, scope, revision, and debt delta. Then list
  hotspots, top contours, smallest refactor boundaries, evidence gaps, and a
  separate **Agent Interpretation** section.

## Examples

- **Trigger - single-crate deep health check**:
  User: *"Run a deep quality assessment on `kithara-hls` compared with last week's report."*
  Command: `just quality assess --crate kithara-hls --depth deep --baseline <prev-assessment.json>`
- **Trigger - complete workspace including tests and xtask**:
  User: *"Assess full workspace code health including integration tests and tooling."*
  Command: `just quality assess --profile complete`
- **Do NOT trigger - diff-only comment cleanup**:
  *"Clean up AI comments in my current diff"* -> call `code-hygiene`.

## Limitations

- `--reuse-existing` rejects stale reports when source or dirty diffs no longer
  match the artifact digest.
- Do not edit lint baselines, refactor production code, or commit changes
  unless asked after presenting the assessment.

## Troubleshooting

- **`manifest.json` reports `partial`**: Open failed `stages/*.json` and log
  files. Report broken stages as `evidence-gap` instead of guessing metrics.
- **Missing deep tools (`cargo-geiger`, `lockbud`, `similarity-rs`)**: Check
  pinned versions in `.config/ci-pins.toml` and `just tooling` before rerunning
  `--depth deep`.
- **Stale digest on dirty worktree**: Remove unrelated scratch files or omit
  `--reuse-existing` so `just quality assess` builds a fresh digest.
