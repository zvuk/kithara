<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-context.svg)](https://crates.io/crates/kithara-devtools-context)
[![docs.rs](https://docs.rs/kithara-devtools-context/badge.svg)](https://docs.rs/kithara-devtools-context)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-context

Shared workspace execution context, configuration parsing, file locking, lease management, bounded artifact reading, and JUnit report parsing for `kithara-devtools`.

## Usage

Consumed as a foundation layer by sibling `kithara-devtools-*` crates and `xtask`.

A check loads the context once, reads the lanes and packages it acts on, and
reads the JUnit report a lane wrote:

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

## Key Types

- `Ctx`: Resolved Cargo workspace root, `ProjectConfig`, and optional metadata.
- `common::project::ProjectConfig`: Typed `.config/xtask.toml` schema loader.
- `common::scope::Scope`: Crate and workspace-path selection filter.
- `lock::FileLock` and `lease::Lease`: Cross-process workspace locks and build-directory leases.
- `junit::parse_junit`: Deterministic JUnit XML reader returning `junit::CaseTiming` entries.
- `verdict::ChildFailure` and `verdict::NotClean`: Structured failure types.
