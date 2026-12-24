<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-context.svg)](https://crates.io/crates/kithara-devtools-context)
[![docs.rs](https://docs.rs/kithara-devtools-context/badge.svg)](https://docs.rs/kithara-devtools-context)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-context

Shared workspace context, `.config/xtask.toml` parsing, file locks, build-directory leases, and JUnit XML parsing for `kithara-devtools` and `xtask`.

## Usage

```rust,no_run
use anyhow::Result;
use kithara_devtools_context::{Ctx, junit};

fn failed_cases(lane: &str) -> Result<Vec<String>> {
    let ctx = Ctx::load()?;
    anyhow::ensure!(ctx.config.test.lanes.contains_key(lane), "unknown lane {lane}");
    let packages = ctx.metadata()?.workspace_packages().len();
    tracing::info!(lane, packages, "reading lane report");

    let report = std::fs::read_to_string(ctx.root.join("target/nextest/ci/junit.xml"))?;
    Ok(junit::parse_junit(&report)?
        .into_iter()
        .filter(|case| case.failed)
        .map(|case| format!("{}::{}", case.suite, case.name))
        .collect())
}
```
