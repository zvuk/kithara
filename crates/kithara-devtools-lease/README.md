<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-lease.svg)](https://crates.io/crates/kithara-devtools-lease)
[![docs.rs](https://docs.rs/kithara-devtools-lease/badge.svg)](https://docs.rs/kithara-devtools-lease)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-lease

File locks, shared build directory leases, and heartbeat guards for native tools.
This crate serves bootstrap commands without the full devtools dependency graph.

## Usage

Use the same `Protocol` for `hold` and `evict`. Both reject empty prefixes and
prefixes that contain `/`, `\`, or `:`. Keep the `Lease` while a build uses
its directory. An eviction guard blocks new leases during removal or relocation.

```rust,no_run
use std::{io, path::Path};

use kithara_devtools_lease::Protocol;

fn protect_directory(path: &Path) -> io::Result<()> {
    let protocol = Protocol::new(".build");
    let _lease = protocol.hold(path)?;
    assert!(protocol.evict(path)?.is_none());
    Ok(())
}
```

`Protocol::run` holds the lease while a child runs. A heartbeat failure stops
and reaps a running child before the lease drops.

`FileLock::shared` and `FileLock::exclusive` wait without a deadline.
`Protocol::hold` takes a shared lock with a deadline and preserves file contents.
Lease and heartbeat markers must be regular files with one link.
`Protocol::evict` uses `FileLock::try_exclusive` without waiting.
`kithara-devtools-context` re-exports this crate as `lease` and its `lock` module.
