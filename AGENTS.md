# Kithara Agent Index

Canonical repo contract for coding agents. Only invariants that stop a wrong
design before code changes.

## Authority

- `AGENTS.md` owns repo-wide invariants and command routing.
- `docs/workflows/rust-ai.md` owns parallel splits, multi-agent work, and handoffs.
- `docs/guides/*` holds lazy-loaded guides mapped in `docs/README.md`.
- `docs/rules/*` holds thin tool-neutral entry rules.
- Precedence: `AGENTS.md` > `docs/*` > crate `README.md` and wiki > tool adapters.
- `docs/guides/rule-placement.md` decides where a new rule belongs.
- Read a crate's scoped `AGENTS.md` before you edit it. Add one only for a
  pre-code prohibition not covered here or by checks.

## Sources Of Truth

Each fact has one owner. Link to the owner; do not restate it.

| Fact | Owner |
| --- | --- |
| Capability status, roadmap, blockers | [GitHub Projects board](https://github.com/users/gerasim13/projects/3) |
| Project architecture | [Wiki architecture](https://github.com/zvuk/kithara/wiki/kithara) |
| Crate contracts, invariants, lifecycle | [Owning crate wiki page](https://github.com/zvuk/kithara/wiki/Crates) |
| Toolchain, image, and tool versions | `.config/ci-pins.toml` |
| Lint thresholds and baselines | `.config/arch/`, `.config/style/`, `.config/idioms/` |
| Command surface | `justfile` and `.config/just/` |
| Released behavior | `CHANGELOG.md` |

## Core Principles

- Minimal magic and hidden dependencies: keep components predictable, testable,
  reproducible, and loosely coupled.
- Code and checks define behavior. Wiki pages explain cross-file contracts and
  rationale, not inventories or status.
- Keep source and doc comments self-contained: no wiki or repo-doc links.
  Route readers through `README.md` and agent docs.
- Write docs and doc comments in compact ASD-STE100 (`docs/guides/writing-style.md`).
  `doc_ste` and `doc_size` enforce this.

## Non-Negotiables

- No speculative code: build the simplest design that meets the need, without
  unused helpers, branches, or abstractions.
- Workspace-first dependencies: declare versions only in the root `Cargo.toml`
  and reuse existing crates first.
- No `[patch.crates-io]` overrides or workarounds (build patches, git, path,
  vendored copies, patched CI tools). Use publish-compatible crates directly.
  A fork is valid only if it blocks no crates.io publishing and this project
  neither maintains nor publishes it.
- Name the canonical owner before editing shared state, shared types, or
  cross-crate contracts. Ask if unclear. Never add parallel mutable sources of
  truth; stage ownership transfers explicitly.
- Place shared types in the first match: stdlib or an existing crate, the
  invariant owner, or a mechanism crate (never `common`, `core`, or `utils`).
  `kithara-stream` owns `AudioCodec`, `ContainerFormat`, and
  `MediaInfo`. `kithara-sample` owns scalar PCM and sample math. `kithara-signal`
  owns decoded signal format, layout, and time math.
- Relays forward owner types directly; do not mirror fields per method.
- Avoid `Arc<...>` / `Arc<Atomic*>` ownership glue, globals, god objects, and
  callback spirals (`docs/guides/architecture-shape.md`).
- Keep platform, protocol, surface, and test code in owning layers. Prefer
  generics and composition over duplicate protocol types.
- Prefer standard traits, domain types, config, or builders over ad-hoc public
  APIs (`docs/guides/rust-shape.md`).
- No failure-selected fallbacks that recompute the same result
  (`just lint similarity` flags parallel chains). Extend the owner algorithm.
  Designed fallbacks live in the owner contract.
- Use typed propagate-down `CancelToken` trees. `CancelToken::root()` and
  `CancelToken::never()` stay in sanctioned owner sites (`docs/guides/cancel-policy.md`).
- Avoid `unwrap()` / `expect()` without an invariant. Use `tracing`, not
  `println!` or `dbg!`, in production.
- Optimize hot paths (`docs/guides/performance.md`).
- Keep test-only fields, methods, branches, and no-op USDT probes out of
  production code.
- Do not keep backward compatibility unless asked.
- Keep zero lint suppressions and baseline growth (`docs/guides/lint-policy.md`).
- Do not run destructive git commands without explicit user approval.

For expanded design checks, see `docs/guides/red-flags.md`.

## Command Routing

Use `just` recipes, not raw Cargo or formatter commands, so workspace flags,
lanes, and virtual-clock defaults stay consistent.

- Format: `just fmt` / `just fmt check`
- Check: `just check` / `just check clippy`
- Lint: `just lint fast` (fmt, clippy, ast-grep, typos, arch, style, fast
  idioms); `just lint gate` (adds `xtask` tests); `just lint static` (CI scan
  chain); `just lint full` (static + `xtask` tests). Autofixers:
  `docs/guides/tooling.md`.
- Tests: `just test`, `just test run <args>`, `just test all` (adds doc-tests).
  UI: `just test ui` / `just test ui-window`. Raw `cargo test` and
  `cargo nextest` are scoped probes only, not acceptance claims.
- Other recipes (`ci`, `arch`, `quality`, `platform`, `perf`, `deps`, `tooling`):
  read `.config/just/` and `docs/guides/tooling.md` instead of `just --list`.

## Definition Of Done

- If code behavior changes, add a contract test that fails before the fix and
  passes after.
- CI tests check behavior and policy. Do not copy fleet values, command text,
  or YAML order into tests. A valid deployment setting must not require a
  change to the test source. Check deployment changes on the target runner.
  See [CI checks](docs/guides/ci-checks.md).
- `just lint fast` passes with zero suppressions or baseline growth. Run
  `just lint gate` before handoff or merge.
- The relevant acceptance target (`just test` or scoped suite) passes and cites
  harness output, not only a scoped probe.
- Update the owning wiki page only when its contract changes. Track unfinished
  work in GitHub issues.

## Working Rules

- Work directly on focused single-owner tasks. Clarify unclear shared boundaries
  before coding.
- Use `docs/workflows/rust-ai.md` for parallel splits, multi-agent work, or
  handoffs.
- Keep tool adapters thin. Do not restate repo rules outside canonical docs.

## Resolving Rule Conflicts

- If a product need conflicts with these rules, discuss it first. Update
  `AGENTS.md` or note the bypass briefly on the owning wiki page.
