<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-test.svg)](https://crates.io/crates/kithara-devtools-test)
[![docs.rs](https://docs.rs/kithara-devtools-test/badge.svg)](https://docs.rs/kithara-devtools-test)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-test

Test lane resolution, nextest command construction, unit-graph census, and retried failure detection for `kithara-devtools`.

## Usage

```sh
just test run --lane=tooling
just test census
```

`NEXTEST_PROFILE` defaults to `flash` when Flash is enabled and `fast` otherwise; `--profile` overrides it. Process deadlines live in [nextest.toml](../../.config/nextest.toml), and `flash` exceptions must be explicit.
