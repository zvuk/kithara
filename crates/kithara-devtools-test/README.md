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

Nextest lanes default to `flash` when their resolved Flash toggle is enabled and
to `fast` otherwise. The lane records this default as `NEXTEST_PROFILE`, replacing
an inherited profile; a configured lane environment may supply its own value.
An explicit `--profile` takes precedence, including the stress runner's `stress`.
Process deadlines and scheduling overrides live in
[nextest.toml](../../.config/nextest.toml). They include process startup and teardown
and do not change macro body deadlines. The profile follows the lane toggle,
including tests that opt out of Flash inside that lane.
Flash defaults to one second; the Sync queue PCM captures explicitly retain their
30-second process deadline. Nextest inherits default overrides before applying
profile-level defaults, so deadline exceptions must be explicit in `flash`.

## Key Types

- `TestArgs` and `NextestAction`: CLI arguments and nextest subcommand modes.
- `ResolvedLane` and `resolve`: Lane and toggle resolution from `ProjectConfig`.
- `CensusArgs`: Unit-graph test census generation and comparison.
- `TestId`: Canonical `(binary_id, test_name)` identifier.
