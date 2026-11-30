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

```rust
use kithara_devtools_context::common::project::TestCommandConfig;
use kithara_devtools_test::{LaneChoice, LaneToggles, resolve};

let toggles = LaneToggles { flash: false, no_block: false, load: false };
let choice = LaneChoice { backend: "none", lane: "tooling", toggles };
assert!(resolve(&TestCommandConfig::default(), &choice).is_err());
```

## Key Types

- `TestArgs` and `NextestAction`: CLI arguments and nextest subcommand modes.
- `ResolvedLane` and `resolve`: Lane and toggle resolution from `ProjectConfig`.
- `CensusArgs`: Unit-graph test census generation and comparison.
- `TestId`: Canonical `(binary_id, test_name)` identifier.
