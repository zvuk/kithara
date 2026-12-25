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

Runs through `kithara-devtools` under `lint arch`. Checks against `.config/arch/thresholds.toml` and `.config/arch/baseline.toml`, and exits non-zero on new violations.

```sh
just lint arch
just lint arch --path crates/kithara-play/src
just lint arch --fix --apply
```
