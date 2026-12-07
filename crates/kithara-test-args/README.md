<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-test-args.svg)](https://crates.io/crates/kithara-test-args)
[![docs.rs](https://docs.rs/kithara-test-args/badge.svg)](https://docs.rs/kithara-test-args)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-test-args

The argument parser used by the Kithara test attribute and its source checks.
It keeps test selection syntax identical in expansion and tooling.

## Usage

```rust
use kithara_test_args::{TestArgs, TestFlags};

let args: TestArgs = syn::parse_str("tokio, serial, flash(false)").expect("valid test args");
assert!(args.flags().contains(TestFlags::TOKIO | TestFlags::SERIAL));
assert_eq!(args.flash(), Some(false));
```

The optional `discovery` feature exposes source-based platform target selection
and Apple cfg discovery for tooling using this attribute syntax.

See the [crate contracts](https://github.com/zvuk/kithara/wiki/Crates).
