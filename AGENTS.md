# Kithara Agent Index

This file is the canonical repo-level contract for coding agents. It carries
only the invariants needed to stop a wrong design before code is written.

## Authority

- `AGENTS.md` owns repo-wide invariants and command routing.
- `docs/workflows/rust-ai.md` owns coordination for parallel splits, multi-agent
  work, and handoffs.
- `docs/guides/*` holds lazy-loaded reference guidance mapped in `docs/README.md`.
- `docs/rules/*` holds thin tool-neutral entry rules.
- On conflict: `AGENTS.md` wins over `docs/*`, which wins over crate `README.md`
  and wiki explanations, which win over tool-specific adapters.
- `docs/guides/rule-placement.md` decides where a new rule belongs.
- Read a crate's scoped `AGENTS.md` before changing it. Add one only for a
  crate-specific pre-code prohibition not covered here or enforced by checks.

## Sources Of Truth

Every fact below has one owner. Link to the owner; do not restate it.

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

- Minimal magic and hidden dependencies: predictability, testability, and
  reproducibility come first, and components stay loosely coupled.
- Code and checks define executable behavior. Wiki pages explain cross-file
  contracts and rationale, not implementation inventories or task status.
- Keep source code and doc comments self-contained: no links to wiki pages or
  repo docs; route readers through `README.md` and agent docs.

## Non-Negotiables

- No speculative code: choose the simplest implementation that meets the
  requirements without unused helpers, branches, or abstractions.
- Workspace-first dependencies: declare versions only in the root workspace and
  reuse existing crates when possible.
- No `[patch.crates-io]` overrides or workarounds (build-time patches, git,
  path, vendored copies, or patched CI tools). Declare publish-compatible
  dependencies directly; a fork is allowed only if it blocks no crates.io
  publishing and this project neither maintains nor publishes it.
- Name the canonical owner before changing shared state, shared types, or
  cross-crate contracts; stop and clarify if unclear. Do not introduce parallel
  mutable sources of truth (stage ownership transfers explicitly).
- Place new shared types by the first rule that matches: reuse stdlib or an
  existing dependency; place it in the crate owning its invariant; or create a
  small mechanism crate named after that mechanism (never `common`, `core`, or
  `utils`). `kithara-stream` owns `AudioCodec`, `ContainerFormat`, and `MediaInfo`;
  `kithara-sample` owns scalar PCM representation, sample-set invariants, and
  domain sample math across float, integer, and extensible types;
  `kithara-signal` owns decoded signal format, layout, and time math.
- Relays forward owner types directly rather than mirroring fields in a
  per-field API, preventing schema drift and duplicate state.
- Avoid `Arc<...>` / `Arc<Atomic*>` as ownership glue, globals, god objects, and
  callback spirals; prefer explicit owners, commands, or snapshots
  (`docs/guides/architecture-shape.md`).
- Keep platform, protocol, surface, and test concerns in their owning layers,
  and prefer generics and composition over near-duplicate protocol types.
- Prefer standard traits, domain types, config, or builders over widening public
  API with ad-hoc shapes (`docs/guides/rust-shape.md`).
- Do not grow the architecture out of fallback paths: extend the owner's
  algorithm instead of adding a failure-selected branch that recomputes the same
  result (`just lint similarity` flags parallel chains). Designed fallbacks (user
  defaults, optional config, degraded mode) belong in the owner's contract.
- Use typed propagate-down `CancelToken` hierarchies; `CancelToken::root()` and
  `CancelToken::never()` are restricted to sanctioned owner sites
  (`docs/guides/cancel-policy.md`).
- Avoid `unwrap()` / `expect()` without an explicit invariant, and use `tracing`
  instead of `println!` / `dbg!` in production code.
- Optimize hot paths (`docs/guides/performance.md`).
- Keep test-only fields, methods, branches, and no-op USDT probe functions out
  of production code.
- Do not preserve backward compatibility unless explicitly requested.
- Keep zero lint suppressions and zero baseline growth; see
  `docs/guides/lint-policy.md` for sanctioned exceptions.
- Do not run destructive git commands without explicit user approval.

For expanded design checks, see `docs/guides/red-flags.md`.

## Command Routing

Use `just` recipes rather than raw Cargo or formatter commands so workspace
flags, lanes, and virtual-clock defaults stay consistent.

- Format: `just fmt` / `just fmt check`
- Compile and Clippy: `just check` / `just check clippy`
- Lint: `just lint fast` (includes `fmt check`, `clippy`, `ast-grep`, `typos`,
  `arch`, `style`, and fast `idioms`); `just lint gate` (adds `xtask` tests for
  reviews); `just lint static` (the scan chain CI runs); `just lint full`
  (static scans plus the `xtask` tooling tests); `--fix` autofixers live in
  `docs/guides/tooling.md`.
- Tests: `just test`, `just test run <args>`, `just test all` (adds doc-tests);
  UI: `just test ui` / `just test ui-window`. Raw `cargo test` and
  `cargo nextest` are scoped probes only, not acceptance claims.
- Specialized recipes (`ci`, `arch`, `quality`, `platform`, `perf`, `deps`,
  `tooling`): check `.config/just/` and `docs/guides/tooling.md` instead of
  running `just --list`.

## Definition Of Done

- Behavior changes have a contract test that fails before the fix and passes
  after it.
- `just lint fast` passes with no new suppressions or baseline entries; run
  `just lint gate` before handing off or merging review-ready work.
- The relevant acceptance target (`just test` or scoped acceptance suite)
  passes, citing harness output rather than only a scoped probe.
- Update the owning wiki page only when its documented contract changes; track
  unfinished work in GitHub issues.

## Working Rules

- Work directly on focused single-owner tasks; clarify ownership before coding
  if shared boundaries are unclear.
- Use `docs/workflows/rust-ai.md` when coordinating parallel splits, multi-agent
  work, or handoffs.
- Keep tool-specific adapters thin and do not restate repo rules outside their
  canonical docs.

## Resolving Rule Conflicts

- If a product requirement conflicts with these rules, discuss the compromise
  first and update `AGENTS.md`, or document a forced bypass briefly on the
  owning crate wiki page.
