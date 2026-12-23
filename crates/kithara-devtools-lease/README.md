# kithara-devtools-lease

File locks, shared build directory leases, and heartbeat guards for native tools.
This crate serves bootstrap commands without the full devtools dependency graph.

## Usage

Use `Protocol` to select the lease filename prefix. Hold the returned `Lease`
while a build uses its directory. Use the same protocol for `evict`.
An eviction guard excludes holders while the caller moves or removes the directory.

```rust,no_run
use std::{io, path::Path};

use kithara_devtools_lease::Protocol;

fn build_directory(path: &Path) -> io::Result<()> {
    let protocol = Protocol::new(".build");
    let _lease = protocol.hold(path)?;
    // Build into path while the lease remains held.
    Ok(())
}
```

`Protocol::run` holds the lease while a child runs. A heartbeat failure stops
and reaps a running child before the lease drops.

The `lock` module supplies shared and exclusive file locks with bounded waits.
Devtools context re-exports these owner types for other tooling crates.
