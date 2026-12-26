<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-style.svg)](https://crates.io/crates/kithara-devtools-style)
[![docs.rs](https://docs.rs/kithara-devtools-style/badge.svg)](https://docs.rs/kithara-devtools-style)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-style

Workspace style checks for comment hygiene, doc size, ASD-STE100 prose, dead doc references, const locality, declaration order, `platform_cfg`, and README shape.

## Usage

Run through `kithara-devtools` under `lint style`:

```sh
just lint style
just lint style --check doc_examples
just lint style --fix
```

Prints deny, warn, and regression counts against `.config/style/baseline.toml`.
`doc_ste` and `readme_shape` are configured by `include_globs` in `.config/style/thresholds.toml`.
`platform_cfg` scans `crates/`, `tests/`, and `xtask/` by default.
