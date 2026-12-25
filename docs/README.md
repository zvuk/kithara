# Documentation Layout

`AGENTS.md` is the always-on repo contract. This directory holds optional docs
and reusable agent assets. Load them only when relevant.

- `guides/`: lazy-loaded architecture, Rust style, writing, review, tooling, and
  policy guides. Open only the guide that matches the trigger below.
- `workflows/`: task, planning, handoff, and PR-description workflows.
- `rules/`: tool-neutral entry rules linked from tool adapters.
- `assets/`: images used by README files.
- `agents/`: concrete subagent definitions linked from tool adapters.
- `skills/`: reusable local agent skills.
- `plans/`: dated implementation plans and archived planning files.
- `specs/`: local-by-default specs (gitignored, only the marker is tracked).
- `superpowers/`: symlinks for superpowers tooling.

## Guide Index

| Guide | Open it when |
| --- | --- |
| `guides/writing-style.md` | writing or editing docs, release text, or Rust doc comments |
| `guides/rust-shape.md` | Rust idiom, naming, imports, visibility, file shape, or errors |
| `guides/architecture-shape.md` | owner graphs, shared state, channels, god objects, callbacks, coupling |
| `guides/red-flags.md` | design checks before non-trivial changes or architecture review |
| `guides/rule-placement.md` | deciding where a new rule belongs |
| `guides/test-harness.md` | adding or debugging tests, flakes, stress reports, or test scope |
| `guides/tooling.md` | repo tooling, autofix, lint config, dependency policy, `arch viz`, `quality assess` |
| `guides/lint-policy.md` | lint policy, lint exceptions, or unresolved local lints |
| `guides/performance.md` | hot paths, allocations, or performance regressions |
| `guides/cancel-policy.md` | changing cancellation |
| `guides/agent-hooks.md` | tool adapters, hook behavior, or command routing |
| `guides/review-validation.md` | finalizing a PR, handoff, or validation summary |
| `guides/ci-host.md` | the dedicated CI host and `xtask ci` ownership |
| `guides/ci-host-storage.md` | CI storage budgets, cleanup, leases, or retention |
| `guides/ci-linux-host.md` | Linux native provider profiles, Docker workers, or host deployment |
| `guides/ci-bridge.md` | repo sync, PR check projection, bridge deployment, or CI verdicts |

Tool folders like `.claude/*`, `.cursor/*`, and top-level `CLAUDE.md` /
`GEMINI.md` / `WARP.md` are adapters. Keep canonical content here unless a tool
requires a compatibility path.
