<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-quality.svg)](https://crates.io/crates/kithara-devtools-quality)
[![docs.rs](https://docs.rs/kithara-devtools-quality/badge.svg)](https://docs.rs/kithara-devtools-quality)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-quality

Quality assessment synthesis, Quality Lab analyzers, LCOM4 cohesion metrics, and CI report rendering for `kithara-devtools`.

## Usage

```sh
just quality assess
just quality lab list
just quality lab run audio-callback-tails
just ci report --artifacts target/ci-artifacts
```

On macOS, `audio-callback-tails` runs the USDT/DTrace collector and fails non-zero on findings or missing collection.
