<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-idioms.svg)](https://crates.io/crates/kithara-devtools-idioms)
[![docs.rs](https://docs.rs/kithara-devtools-idioms/badge.svg)](https://docs.rs/kithara-devtools-idioms)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-idioms

Idiomatic Rust AST checks and comment-preserving autofixes (`derivable_*`, guard cascades, loop accumulators, and concurrency idioms).

## Usage

Invoked by `kithara-devtools` under `lint idioms` (`just lint idioms`).

```sh
just lint idioms
just lint idioms --fix
```

Prints AST idiom findings against `.config/idioms/baseline.toml`, or applies comment-preserving rewrites under `--fix`.

## Key Types

- `IdiomsArgs`: CLI arguments controlling check selection, baselines, and `--fix`.
- `RedundantAccessorsLookup`: Callback signature injected for cross-file accessor exclusion.
- `run`: Executes idiomatic checks against a workspace `Ctx`.
