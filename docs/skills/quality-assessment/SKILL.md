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
`just quality assess`. Keep tool telemetry separate from interpretation.

## Purpose

Use for code health, complexity, duplication, debt, deep sweeps, or delta
comparisons. Do not use for diff comment cleanup (`code-hygiene`) or commit
checks (`just lint fast`).

## Prerequisites

- Kithara checkout with `just` and built `xtask` / `kithara-devtools`.
- Codex UI metadata in `agents/openai.yaml`; frontmatter `name` equals dir name.

## Instructions

### 1. Map the request to flags

| Scope or depth | Options |
| --- | --- |
| Standard production report | *(none)* |
| Full workspace (tests and tooling) | `--profile complete` |
| Deep analyzers, CRAP, perf, platforms | `--depth deep` |
| Single crate | `--crate <cargo-package>` |
| Single module subtree | `--module <cargo-package>::<module-path>` |
| Delta vs previous report | `--baseline <assessment.json-or-dir>` |
| Reuse compatible artifacts | `--reuse-existing` |

- Map "full", "deep", or "all tools" to `--depth deep`; add `--profile complete`
  only when tests or tooling are requested.
- Never auto-run workspace `cargo-mutants` (`not-applicable`); run bounded
  scopes only when asked.

### 2. Run and check artifacts

1. Run `just quality assess <OPTIONS>`.
1. Read `manifest.json` first (`complete` means all stages passed; `partial`
  means inspect failed `stages/*.json` and logs).
1. Read `assessment.json` for values and `assessment.md` for summaries.
1. Check tags: `executed`, `reused`, `covered-by`, `not-applicable`,
  `evidence-gap`. Do not claim SHA artifacts cover dirty edits.

Owners: `target/architecture/<revision>/`, `target/similarity/<revision>/`,
`target/health-report.md`, `target/quality-report.md`,
`target/quality-lab/<revision>/`, `stages/`, `logs/`.

### 3. Interpret verdicts

- Workspace refactor threshold: `100` debt units (target `0`); scoped:
  `max(1, ceil(100 * scope_LOC / workspace_LOC))`. Any baseline increase is a
  regression.
- `refactor` needs a hard invariant break, threshold/regression breach, or
  two-tool agreement (`ACI` or similarity alone yields `investigate`).
- Lead with verdict, status, scope, revision, and debt delta; then hotspots,
  contours, smallest boundaries, gaps, and **Agent Interpretation**.

## Examples

- **Trigger - crate deep check**: *"Deep quality assessment on `kithara-hls`
  against last week's report."*
  `just quality assess --crate kithara-hls --depth deep --baseline <prev-assessment.json>`
- **Trigger - complete workspace**: *"Assess code health including tests and
  tooling."* `just quality assess --profile complete`
- **Do NOT trigger**: *"Clean up AI comments in my diff"* -> `code-hygiene`.

## Limitations

- `--reuse-existing` rejects stale digests on source or diff changes.
- Do not edit baselines, refactor code, or commit unasked.

## Troubleshooting

- **`partial` status**: open failed `stages/*.json` and logs; report gaps as
  `evidence-gap`.
- **Missing deep tools (`cargo-geiger`, `lockbud`, `similarity-rs`)**: check
  `.config/ci-pins.toml` and `just tooling`.
- **Stale digest**: drop scratch files or omit `--reuse-existing`.
