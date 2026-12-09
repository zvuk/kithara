# Agent Rule Placement

Keep mandatory context small. When a review finding repeats, put the rule at the
lowest layer that prevents the mistake, state when it applies and why, and prefer
mechanical enforcement over prose instructions whenever checks can catch it.

- `AGENTS.md`: repo-wide blockers that should stop a design before code.
- `docs/workflows/rust-ai.md`: coordination for parallel splits, multi-agent
  work, and handoffs.
- `docs/guides/*`: expanded red flags, examples, review guidance, and policy
  details loaded only when relevant.
- Owning crate wiki page: architecture, cross-file contracts, and decision
  rationale. README links to it; task status belongs in issues and the Project.
- Scoped `AGENTS.md`: only necessary crate-specific prohibitions that must be
  known before reading code and are not enforced by checks or covered by root
  rules. Do not create a mandatory rule file per crate.
- `ast-grep` / `xtask`: stable mechanical shapes caught as the last line of
  defense.
- Tool hooks or command guards: repeatable tool misuse, wrong test command,
  unsafe generated-output edit, or deterministic command mistakes.

Do not promote a rule upward just because it is true. Promote it only when
agents must see it earlier to avoid wasting review or validation time, and retire
prose rules once automated checks or model capabilities make them redundant.
