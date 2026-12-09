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

Produce deterministic workspace, crate, or module health assessments via `just quality assess` and separate verified tool telemetry from agent interpretation.

## Purpose

Use this skill when asked for code health, architecture complexity, duplication signals, technical debt status, deep analyzer sweeps, or comparisons against an earlier assessment.

Do not use this skill merely to strip redundant comments in a diff (use `code-hygiene`) or run a quick commit check (`just lint fast`).

## Prerequisites

- Canonical Kithara checkout with `just` and compiled `xtask` / `kithara-devtools`.
- Codex UI metadata in `agents/openai.yaml` displays this skill cleanly in Codex pickers; keep frontmatter `name` synchronized with the directory name.

## Instructions

### 1. Map the request to exact `just quality assess` options

Map the request directly to `just quality assess` flags (no `just --list` needed):

| Scope / depth requested | Options |
|---|---|
| Standard production health report | *(no options)* |
| Full workspace incl. integration tests and tooling | `--profile complete` |
| Deep heavyweight analyzers, CRAP, perf, concurrency, platforms | `--depth deep` |
| Single crate | `--crate <cargo-package>` |
| Single module subtree | `--module <cargo-package>::<module-path>` |
| Delta against previous report | `--baseline <assessment.json-or-dir>` |
| Render from existing compatible artifacts only | `--reuse-existing` |

- Interpret `"full"`, `"deep"`, or `"all tools"` as `--depth deep`; add `--profile complete` only when tests, tooling, or all workspace surfaces are explicitly requested.
- Never auto-run workspace-wide `cargo-mutants` (`not-applicable` by policy; bounded crate/module only if requested).

### 2. Execute and verify artifacts

1. Confirm checkout path/worktree and run `just quality assess <OPTIONS>`.
1. Read `manifest.json` in the printed output directory first:

- `complete`: all required stages succeeded.
- `partial`: report every failing stage in `stages/*.json` + logs; never claim complete health.

1. Read `assessment.json` for exact values and `assessment.md` for summary findings; inspect canonical artifact owners (`target/architecture/<revision>/`, `target/similarity/<revision>/`, `target/health-report.md`, `target/quality-report.md`, `target/quality-lab/<revision>/`, `stages/`, `logs/`).
1. Verify tool coverage classification (`executed`, `reused`, `covered-by`, `not-applicable`, `evidence-gap`) without omitting gaps. Do not claim that a committed SHA artifact covers dirty uncommitted edits—revisions embed a working-tree digest.

### 3. Interpret verdicts strictly

- Workspace refactor threshold: `100` debt units; crate/module threshold: `max(1, ceil(100 * scope_LOC / workspace_LOC))`. Target debt is `0`; any baseline increase is a regression.
- `refactor` requires a hard invariant violation, threshold/regression breach, or independent two-tool corroboration at the same location (`ACI` or similarity alone only yields `investigate`).
- Lead reports with: deterministic verdict & status, scope/revision, debt vs threshold/delta, corroborated hotspots, top architecture contours, smallest refactor boundaries, evidence gaps, and a separate **Agent Interpretation** section.

## Examples

- **Should trigger — single-crate deep health check**:
  User: *"Run a deep quality assessment on `kithara-hls` compared with last week's report."*
  Command: `just quality assess --crate kithara-hls --depth deep --baseline <prev-assessment.json>`
- **Should trigger — complete workspace incl. tests & xtask**:
  User: *"Assess full workspace code health including integration tests and tooling."*
  Command: `just quality assess --profile complete`
- **Should NOT trigger — diff-only comment cleanup**:
  *"Clean up AI comments in my current diff"* -> invoke `code-hygiene`.

## Limitations

- `--reuse-existing` refuses stale or unversioned reports when source or dirty diffs no longer match the artifact digest.
- Do not modify lint baselines, refactor production code, or commit changes unless explicitly asked after presenting the assessment.

## Troubleshooting

- **`manifest.json` reports `partial` status**: Open the failed `stages/*.json` and referenced log files immediately; report the broken stage as an `evidence-gap` rather than extrapolating missing metrics.
- **Missing deep analyzer tools (`cargo-geiger`, `lockbud`, `similarity-rs`)**: Verify pinned versions in `.config/ci-pins.toml` and `just tooling` setup before re-running `--depth deep`.
- **Stale digest on dirty worktree**: Clean unrelated untracked scratch files or omit `--reuse-existing` so `just quality assess` computes a fresh dirty-tree revision digest.
