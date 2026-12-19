# Kithara Coordination Workflow

`AGENTS.md` is the always-on repo contract. Open this file for multi-agent
work, parallel worktrees, or handoffs.

## Reference Routing

- `docs/README.md` maps optional guides (`docs/guides/*`) to triggers. Load only
  what matches the task.
- When a lint fails, open only the reported rule or guide. Do not scan the full
  `ast-grep` or `xtask` tree.
- Cross-domain and state-space boundaries live in `docs/guides/architecture-shape.md`.

## Direct Execution Compared To Written Plan

- Run focused single-owner tasks directly without ceremony.
- Write a short plan in `docs/plans/YYYY-MM-DD-<slug>.md` (from
  `docs/plans/_template.md`) for public API changes, shared-type changes,
  perf/platform trade-offs, or multi-agent work.
- For behavior changes, use a short TDD loop: failing contract test, minimal
  fix, then cleanup. Keep the acceptance goal visible instead of patching
  symptoms.

## When To Split Or Delegate

- Split or delegate only when subtasks need separate context or independent
  write scopes. Do not use mandatory delegation or fixed agent roles.
- Do not split work that shares the same file, shared type, or open design
  boundary.
- Before parallel work starts, agree on shared interfaces, assign owned paths
  and an integrator, and isolate edits with `git worktree`.
- Serialize heavy local Cargo jobs that share build outputs.

## Handoffs And Final Reports

Keep handoffs and final summaries plain, short, and checkable:

- **Handoff:** state what changed, what remains, key decisions or open risks,
  and exact validation run or skipped.
- **Final report:** list changed files, exact validation commands run (with
  unrun or scoped caveats), and remaining risks or follow-ups.
