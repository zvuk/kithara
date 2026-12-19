# Agent Rule Placement

Keep mandatory context small.
If a review finding repeats, put the rule at the lowest layer that stops the
mistake.
State when the rule applies and why.
Prefer mechanical checks over prose when checks can catch it.

| Location | Put here |
| --- | --- |
| `AGENTS.md` | Repo-wide blockers that must stop a design before code. |
| `docs/workflows/rust-ai.md` | Coordination for parallel splits, multi-agent work, and handoffs. |
| `docs/guides/*` | Expanded red flags, examples, review guidance, and policy details loaded only when needed. |
| Owning crate wiki page | Architecture, cross-file contracts, and decision rationale. `README.md` links to it; issues and the Project track task status. |
| Scoped `AGENTS.md` | Necessary crate-specific prohibitions that agents must know before reading code, when checks do not enforce them and root rules do not cover them. Do not create a mandatory rule file per crate. |
| `ast-grep` / `xtask` | Stable mechanical shapes caught as the last line of defense. |
| Tool hooks or command guards | Repeatable tool misuse, wrong test command, unsafe generated-output edit, or deterministic command mistakes. |

Do not promote a rule upward only because it is true.
Promote it only when agents must see it earlier to save review or validation
time.
Retire prose rules when automated checks or model capabilities make them
redundant.
