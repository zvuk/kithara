<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-platform.svg)](https://crates.io/crates/kithara-platform)
[![docs.rs](https://docs.rs/kithara-platform/badge.svg)](https://docs.rs/kithara-platform)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-platform

Platform-aware runtime primitives for native and `wasm32` targets. This crate is the portability boundary for synchronization, thread/task spawning, timing helpers, and conditional trait bounds used across the workspace.

## Usage

```rust
use kithara_platform::{CancelGroup, CancelScope, sync::Mutex, tokio::runtime::Builder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let state = Mutex::new(0_u32);
    let root = CancelScope::new(None);
    let child = root.token().child();
    let sibling = CancelScope::new(None);
    let group = CancelGroup::new(vec![child.clone()]);

    sibling.cancel();
    assert!(!child.is_cancelled());
    assert!(!group.is_cancelled());

    root.cancel();
    assert!(child.is_cancelled());
    assert!(group.is_cancelled());

    let rt = Builder::new_current_thread().enable_time().build()?;
    rt.block_on(async {
        child.cancelled().await;
        *state.lock() += 1;
    });
    assert_eq!(*state.lock(), 1);
    Ok(())
}
```

## Key Types

- `Arc<T>` / atomics / `Mutex<T>` / `RwLock<T>` / `Condvar` - synchronization primitives selected from the system, Loom, or wasm backend.
- `atomic::AtomicValue<T, Read, Write>` — independent `bool`, `u32`, `f32`, or `f64` scalar with fixed load/store orderings and Loom-aware storage; relaxed aliases cover common cases.
- `MaybeSend` / `MaybeSync` — conditional trait bounds (`Send`/`Sync` on native, blanket no-op on wasm32).
- `thread::{spawn, spawn_named, is_main_thread, is_worker_thread, assert_main_thread, park_timeout, paced_backoff, unpark}` — thread primitives with thread-affinity helpers.
- `tokio::task::{spawn, spawn_blocking, yield_now}` — runtime task primitives (native `tokio`, worker-aware on wasm).
- `time::{sleep, timeout, Instant, Duration}` — timing helpers; the single timestamp source (`web_time` / `std::time` are banned outside this crate).
- `flash::{real_io, reset}` — flash-only control helpers; inert through `flash::` when the feature is off.
- `CancelToken` — the single workspace cancellation token; `CancelScope`, `CancelGroup`, `CancelToken::{root, never, child}`.
- `flash` — off-by-default, native, test-only cargo feature that swaps the wall clock for a deterministic virtual timeline.

## Features

- `flash` — native test-only virtual clock and flash-aware primitive wrappers.
- `loom` - opt-in native concurrency backend used only by `#[kithara::test(loom)]`; composes independently with `flash`.
- `signal` — forwards `tokio::signal`.
- `tokio-net` — enables native `tokio::net` and async I/O extension traits.
- `tokio-process` - enables native `tokio::process::Command` for build-time media preparation.
- `tokio-rt-multi-thread` — forwards Tokio's multi-thread runtime feature.

## Integration

Foundation crate used across the workspace (`kithara-storage`, `kithara-assets`, `kithara-stream`, `kithara-play`, `kithara-ffi`, and test infrastructure) to keep platform-specific branching isolated in one place.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-platform) for detailed contracts, invariants, and internals.
