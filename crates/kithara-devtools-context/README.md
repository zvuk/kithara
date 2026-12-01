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

```rust
use anyhow::Result;
use kithara_devtools_context::{Ctx, junit};

fn main() -> Result<()> {
    let ctx = Ctx::load()?;
    assert!(ctx.config.test.lanes.contains_key("workspace"));
    assert!(
        ctx.metadata()?
            .workspace_packages()
            .iter()
            .any(|pkg| pkg.name == "kithara-devtools-context")
    );

    let xml = r#"<testsuites><testsuite name="suite" tests="1"><testcase name="ok" classname="suite" time="0.012"/></testsuite></testsuites>"#;
    let cases = junit::parse_junit(xml)?;
    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0].name, "ok");
    Ok(())
}
```

## Key Types

- `Ctx`: Resolved Cargo workspace root, `ProjectConfig`, and optional metadata.
- `common::project::ProjectConfig`: Typed `.config/xtask.toml` schema loader.
- `common::scope::Scope`: Crate and workspace-path selection filter.
- `lock::FileLock` and `lease::Lease`: Cross-process workspace locks and build-directory leases.
- `junit::parse_junit`: Deterministic JUnit XML reader returning `junit::CaseTiming` entries.
- `verdict::ChildFailure` and `verdict::NotClean`: Structured failure types.
