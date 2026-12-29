# Kithara Agent Index

Canonical repo contract: invariants that stop wrong designs before code edits.

## Authority

- `AGENTS.md`: invariants and command routing.
- `docs/workflows/rust-ai.md`: splits, multi-agent work, handoffs.
- `docs/guides/*`: lazy guides (`docs/README.md`). `docs/rules/*`: entry rules.
- Precedence: `AGENTS.md` > `docs/*` > crate `README.md` and wiki > adapters.
- `docs/guides/rule-placement.md`: rule placement. Read a crate's `AGENTS.md`
  before editing it; add one only for prohibitions not covered here.

## Sources Of Truth

One owner per fact. Link to it; do not restate it.

| Fact | Owner |
| --- | --- |
| Status, roadmap | [GitHub Projects](https://github.com/users/gerasim13/projects/3) |
| Architecture | [Wiki](https://github.com/zvuk/kithara/wiki/kithara) |
| Crate contracts | [Crates wiki](https://github.com/zvuk/kithara/wiki/Crates) |
| Toolchain, pins | `.config/ci-pins.toml` |
| Lint baselines | `.config/arch/`, `.config/style/`, `.config/idioms/` |
| Commands | `justfile`, `.config/just/` |
| Releases | `CHANGELOG.md` |

## Core Principles

- Minimal magic: predictable, testable, loosely coupled components.
- Code and checks define behavior; wiki holds cross-file contracts/rationale.
- Keep source and doc comments self-contained (no wiki or repo-doc links).
- Use compact ASD-STE100 (`docs/guides/writing-style.md`) across all repo text
  and comments (docs, specs, PR text, skills, `///`, `//!`, and `//`).
- Write contracts and requirements to IEEE 830: unambiguous, testable,
  complete, consistent, necessary, and non-redundant.
- Use the RFC 2119 and RFC 8174 binary subset: `MUST / MUST NOT`, `can`, and
  `cannot` (or lowercase `must` and `must not`). Never write `should`, `may`,
  or `might`; state exact exception conditions with `must`.
- Cut redundant prose and test comments; `doc_ste`, `doc_size`, and
  `comment_hygiene` enforce this.

## Non-Negotiables

- No speculative code: no unused helpers, branches, or abstractions.
- Workspace-first deps: versions in root `Cargo.toml`; reuse existing crates.
- No `[patch.crates-io]` overrides (patches, git, path, vendor, patched CI
  tools). Forks are valid only if publishable and unmaintained by us.
- Name the canonical owner before editing shared state, types, or cross-crate
  contracts (ask if unclear). No parallel mutable truth; stage transfers.
- Place shared types in: stdlib/existing crate, invariant owner, or mechanism
  crate (never `common`, `core`, `utils`). `kithara-stream` owns `AudioCodec`,
  `ContainerFormat`, `MediaInfo`; `kithara-sample` owns scalar PCM and sample
  math; `kithara-signal` owns signal format, layout, and time math.
- Relays forward owner types directly; do not mirror fields per method.
- Avoid `Arc<...>` / `Arc<Atomic*>` glue, globals, god objects, and callback
  spirals (`docs/guides/architecture-shape.md`).
- Keep platform, protocol, surface, and test code in owning layers; use
  generics and composition over duplicate protocol types.
- Prefer standard traits, domain types, config, or builders over ad-hoc APIs
  (`docs/guides/rust-shape.md`).
- No failure-selected fallbacks recomputing the same result
  (`just lint similarity` flags parallel chains); extend the owner algorithm.
- Use typed propagate-down `CancelToken` trees; `root()` / `never()` stay in
  sanctioned sites (`docs/guides/cancel-policy.md`).
- No `unwrap()` / `expect()` without an invariant. Use `tracing`, not
  `println!` or `dbg!`, in production.
- Optimize hot paths (`docs/guides/performance.md`).
- Keep test-only items, branches, and no-op USDT probes out of production.
- Test contracts with synthetic fixtures. Do not copy lane lists, schedules,
  runner tags, flags, or defaults from live config, CI, workflow, or manifest
  files into assertions. Only schema and generated-file drift checks can read
  these files in tests.
- Do not keep backward compatibility unless asked.
- Zero lint suppressions and baseline growth (`docs/guides/lint-policy.md`).
- No destructive git commands without explicit user approval.

More design checks: `docs/guides/red-flags.md`.

## Command Routing

Use `just` recipes, not raw Cargo or formatters.

- Format: `just fmt` / `just fmt check`.
- Check: `just check` / `just check clippy`.
- Lint: `just lint fast` (fmt, clippy, ast-grep, typos, arch, style, fast
  idioms); `just lint gate` (+ `xtask` tests); `just lint static` (CI scans);
  `just lint full` (static + `xtask` tests). Fixers: `docs/guides/tooling.md`.
- Autofix: `just lint fix <path>` (removes excess comments; runs style,
  idioms, ast-grep, typos, and format).
- Tests: `just test`, `just test run <args>`, `just test all` (+ doc-tests),
  `just test ui` / `ui-window`. Raw `cargo test` / `nextest` are probes only.
- Other (`ci`, `arch`, `quality`, `platform`, `perf`, `deps`, `tooling`): see
  `.config/just/` and `docs/guides/tooling.md`.

## Definition Of Done

- Behavior changes have a contract test failing before fix, passing after.
- Run `just lint fix <paths>` on edited files before `just lint fast`, commit,
  or push.
- `just lint fast` passes (zero suppressions, no baseline growth). Run
  `just lint gate` before handoff or merge.
- Acceptance target (`just test` or scoped suite) passes with harness output.
- Update the owning wiki page only on contract changes; track open work in
  GitHub issues.

## Working Rules

- Work directly on single-owner tasks; clarify unclear boundaries first.
- Splits, multi-agent work, handoffs: `docs/workflows/rust-ai.md`.
- Keep adapters thin; keep rules in canonical docs.
- Rule conflicts: discuss first, then update `AGENTS.md` or the wiki bypass.
