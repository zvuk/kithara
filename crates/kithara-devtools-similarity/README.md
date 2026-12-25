<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-similarity.svg)](https://crates.io/crates/kithara-devtools-similarity)
[![docs.rs](https://docs.rs/kithara-devtools-similarity/badge.svg)](https://docs.rs/kithara-devtools-similarity)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-similarity

Duplication and parallel fallback-chain analysis over workspace Rust sources, backing `just lint similarity`.

## Usage

```sh
just lint similarity
just lint similarity crates/kithara-play/src
```

Prints structural twin clusters and parallel fallback-chain candidates ranked by similarity.
