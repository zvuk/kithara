<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-arch.svg)](https://crates.io/crates/kithara-devtools-arch)
[![docs.rs](https://docs.rs/kithara-devtools-arch/badge.svg)](https://docs.rs/kithara-devtools-arch)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-arch

Declarative architectural fitness checks for workspace layering, module density, canonical types, and dependency direction.

## Usage

Invoked by `kithara-devtools` under `lint arch` (`just lint arch`).

```rust,no_run
use kithara_devtools_arch::{ArchArgs, run};
use kithara_devtools_context::Ctx;

let ctx = Ctx::load()?;
let args = ArchArgs::default();
run(&args, &ctx)?;
# Ok::<(), anyhow::Error>(())
```

## Key Types

- `ArchArgs`: CLI flags for `lint arch`.
- `run`: Executes configured architectural checks against a workspace `Ctx`.
- `redundant_accessor_keys`: Computes redundant public-field accessor keys used across lint checks.
