# Native decode measurement provider

## Goal

Implement Groups 1-2 of `qualify-external-native-decode-cost`: a declared native
comparison mode and shared one-shot workloads, ready for a separate campaign.

## Success Signal

- [ ] Native compile-only and untimed admission use the existing perf entrypoint.
- [ ] Frozen paired controls reject incomplete, unsafe and uncertain evidence.
- [ ] Ordinary Metabench and CI preflight retain their behavior.

## Affected Paths

`crates/kithara-devtools-perf/src/bench/`, `tests/benches/`, `tests/Cargo.toml`,
`docs/guides/tooling.md`.

## Required Reads

The OpenSpec proposal, design, tasks and native-decode-comparison delta;
`AGENTS.md`; tooling, performance, cancellation, lint and test-harness guides.

## Validation Scope

`just test run --lane tooling --narrow 'package(kithara-devtools-perf)'
-p kithara-devtools-perf`; native companion build and untimed
preflight through `just perf bench`; `just fmt check`; commit hook lint.

## Split Map

- Integrator: mode routing, declaration, native admission and retained observations.
- Companion owner: `tests/benches/` and `tests/Cargo.toml`.
- Analysis owner: native `analysis.rs` and its unit tests.

## Sequencing Dependencies

Freeze the one-shot JSON interface before integration. Serialize builds. Reuse
`xtask::measure_child` for supervised process lifetime observations; snapshots
inside the companion describe only the Open-to-EOF phase.

## Integrator

This worktree's agent owns integration and validation.

## Risks And Non-Goals

Constraints: preserve existing owners, kache ON, no lint suppressions or new
dependency versions, fewer than 2500 changed lines, no edits in the specs store.
External SDK absence is unavailable. Prepared independent truth is mandatory.
Non-goals: Group 3 campaign/competitive acceptance, Group 4 integration,
backend policy changes, CI timing admission, SDK downloads and PR creation.
