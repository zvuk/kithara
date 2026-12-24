<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-storage.svg)](https://crates.io/crates/kithara-storage)
[![docs.rs](https://docs.rs/kithara-storage/badge.svg)](https://docs.rs/kithara-storage)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-storage

Storage primitives for kithara. Gives a unified `StorageResource` enum (`Mmap` | `Mem`) with random-access `read_at`/`write_at`, blocking `wait_range`, and convenience `read_into`/`write_all`. `MmapResource` is file-backed through `mmap-io`; `MemResource` is fully in-memory. `OpenMode` controls file access for mmap: `Auto` (default), `ReadWrite`, or `ReadOnly`.

## Usage

```rust
use kithara_platform::CancelScope;
use kithara_storage::{MmapOptions, MmapResource, OpenMode, StorageResource, WaitOutcome};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let scope = CancelScope::new(None);
    let mmap = MmapResource::open(scope.token(), MmapOptions::for_path(dir.path().join("seg.bin")).mode(OpenMode::Auto).build())?;
    let resource = StorageResource::from(mmap);
    resource.write_at(0, b"kithara")?;
    resource.commit(Some(7))?;
    assert_eq!(resource.wait_range(0..7)?, WaitOutcome::Ready);
    let mut buf = [0_u8; 7];
    assert_eq!(resource.read_at(0, &mut buf)?, 7);
    assert_eq!(&buf, b"kithara");
    Ok(())
}
```

## Features

- `client-reqwest` / `client-wreq` and `tls-rustls` / `tls-native` - forward network backend selection for standalone test-utils builds.
- `mock` - enables generated mocks for tests.
- `perf` - enables `hotpath` instrumentation.

## Integration

Foundation layer for `kithara-assets`. Higher-level concerns (trees of resources, eviction, leases) are handled by `kithara-assets`.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-storage) for detailed contracts, invariants, and internals.
