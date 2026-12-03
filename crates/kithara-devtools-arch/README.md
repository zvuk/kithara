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

```sh
just lint arch
just lint arch --path crates/kithara-play/src
just lint arch --fix --apply
```

Prints deny/warn/regression counts against `.config/arch/baseline.toml` and exits non-zero on new violations.

## Key Types

- `ArchArgs`: CLI flags for `lint arch`.
- `run`: Executes configured architectural checks against a workspace `Ctx`.
- `redundant_accessor_keys`: Computes redundant public-field accessor keys used across lint checks.
