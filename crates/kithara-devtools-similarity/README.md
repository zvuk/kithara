<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-similarity.svg)](https://crates.io/crates/kithara-devtools-similarity)
[![docs.rs](https://docs.rs/kithara-devtools-similarity/badge.svg)](https://docs.rs/kithara-devtools-similarity)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-similarity

Duplication and parallel-chain analysis over workspace Rust sources, backing `just lint similarity`.

## Usage

Consumed by `kithara-devtools` to run structural twin and fallback-chain detection.

```rust
use kithara_devtools_similarity::{Profile, SimilarityArgs};

let args = SimilarityArgs {
    gate: true,
    profile: Profile::Audit,
    paths: Vec::new(),
    include_default_excluded: false,
};
assert!(args.gate);
```

## Key Types

- `SimilarityArgs`: CLI arguments controlling scan profile and report outputs.
- `Profile`: Analysis strictness level (`Audit`, `Advisory`, `Strict`).
- `run`: Executes similarity checks against a workspace `Ctx`.
