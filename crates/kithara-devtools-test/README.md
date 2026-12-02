<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-test.svg)](https://crates.io/crates/kithara-devtools-test)
[![docs.rs](https://docs.rs/kithara-devtools-test/badge.svg)](https://docs.rs/kithara-devtools-test)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-test

Test lane resolution, nextest command construction, unit-graph census analysis, and retried failure detection for `kithara-devtools`.

## Usage

Consumed by `kithara-devtools`, `kithara-devtools-stress`, `kithara-devtools-perf`, and `xtask` test commands.

```sh
just test run --lane=tooling
just test census
```

Resolves configured lane flags and prints nextest execution summaries or the unit-graph test census report.

## Key Types

- `TestArgs` and `NextestAction`: CLI arguments and nextest subcommand modes.
- `ResolvedLane` and `resolve`: Lane and toggle resolution from `ProjectConfig`.
- `CensusArgs`: Unit-graph test census generation and comparison.
- `TestId`: Canonical `(binary_id, test_name)` identifier.
