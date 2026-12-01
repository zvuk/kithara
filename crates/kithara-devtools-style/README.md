<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-style.svg)](https://crates.io/crates/kithara-devtools-style)
[![docs.rs](https://docs.rs/kithara-devtools-style/badge.svg)](https://docs.rs/kithara-devtools-style)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-style

Workspace style fitness checks covering comment hygiene, doc size, dead doc references, const locality, declaration ordering, and README shape.

## Usage

Invoked by `kithara-devtools` under `lint style` (`just lint style`).

```sh
just lint style
just lint style --check doc_examples
just lint style --fix
```

Prints deny/warn/regression counts across style checks (`doc_examples`, `doc_staleness`, `doc_size`, formatting) against `.config/style/baseline.toml`.

## Key Types

- `StyleArgs`: CLI arguments for `lint style`.
- `run`: Evaluates style rules and optional `--fix` rewrites against a workspace `Ctx`.
