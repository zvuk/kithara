# Kithara Coordination Workflow

`AGENTS.md` is the always-on repo contract. Open this file when coordinating
multi-agent execution, parallel worktrees, or handoffs.

## Reference Routing

- `docs/README.md` maps optional guides (`docs/guides/*`) to the situations
  where they apply; load only what matches the current task.
- When a lint fails, open only the reported rule or matching guide rather than
  scanning the full `ast-grep` or `xtask` tree.
- Cross-domain and state-space architecture boundaries live in
  `docs/guides/architecture-shape.md`.

## Direct Execution Vs. Written Plan

- Execute focused single-owner tasks directly without ceremony.
- Write a short plan under `docs/plans/YYYY-MM-DD-<slug>.md` (optionally using
  `docs/plans/_template.md`) when aligning on public API or shared-type
  changes, subtle perf/platform trade-offs, or multi-agent work.
- For behavior changes, prefer a small TDD loop: failing contract test, minimal
  fix, then cleanup. Keep the top-level acceptance goal visible rather than
  patching symptoms.

## When To Split Or Delegate

- Delegate or split only when subtasks need genuinely separate context or have
  independent write scopes. Avoid mandatory delegation and fixed org-chart
  subagent roles.
- Do not split work that contends on the same file, shared type, or unresolved
  design boundary.
- Before parallel work starts, agree on shared interfaces, assign explicit
  owned paths and an integrator, and isolate concurrent edits with `git worktree`.
- Serialize heavy local Cargo jobs when they target the same build outputs.

## Handoffs And Final Reports

Keep handoffs and final summaries plain, concise, and verifiable:

- **Handoff:** state what changed, what remains, key decisions or open risks,
  and exact validation run or skipped.
- **Final report:** list changed files, exact validation commands run (and any
  unrun or scoped caveats), and remaining risks or follow-ups.
