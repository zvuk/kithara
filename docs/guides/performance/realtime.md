# Real-time callback and locking

*Tier legend and index: [performance.md](../performance.md).*

## RT-audio callback

`process()` runs under a hard sub-millisecond deadline: no blocking, unbounded waits, allocator calls, or OS calls.
Cross the boundary with a wait-free SPSC ring (`ringbuf` `HeapRb` split into `HeapProd`/`HeapCons`) for PCM and commands.
Use atomics or `ArcSwap` for state the callback reads.

- **I1 (no blocking):** Forbid lock guards, `.await`, and channel `recv()`. *`kithara::rtsan_forbid_blocking`, `rtsan` and `no_block` lanes*
- **I4, I5 (no logging, syscall, or I/O):** Use `kithara::probe` (USDT) or a `Relaxed` counter. Keep `warn!` only on lost cold branches such as panic or evict. *`rust.no-debug-prints` covers `println!`/`dbg!`; tracing is manual*
- **I6 (no unbounded work or allocation):** Preallocate to the declared maximum in `prepare()` or `new_stream()`, then index into it. See [allocation.md](allocation.md).
- **I7 (no node channels):** Forbid `std`, `tokio`, and `crossbeam` channels across the boundary. Move preallocated slots over SPSC rings; coalesce or drop when full. *`arch.no-raw-tokio-sync`, enforced*
- **I8 (no deallocation):** Never drop the last `Arc`, `Vec`, or `Box` in `process()`. Return values over a ring to an off-RT collector (`discard_track`).
- **I9 (no pool-miss fallback):** Pre-fill pools to budget at startup and count misses instead of allocating on miss. *`perf.prefer-primitive-pool`, `perf.no-component-pool-construction`*
- **I2 (thread priority):** `cpal`/`firewheel` promote the device callback thread. Keep decode and produce threads ring-decoupled so they degrade on underrun. Feed-thread RT priority and Apple `os_workgroup` are open audit items.

*tier: hot | detector: `rtsan` and `no_block` lanes (mostly manual) | census covers `kithara-play` processor, not the workspace*

Timing, xrun counters, and profiler rules live in [benchmarking.md](benchmarking.md).

## Sync and atomics

- **Read-mostly hot state:** Use `ArcSwap`, not `RwLock::read()`. Writers store a fresh `Arc`; readers take a `Guard` per block (never `load_full()`). Pre-warm the `arc_swap` debt node before playback. Serialize read-modify-write stores behind a small write-side `Mutex`. Poll `snapshot()` (`Relaxed` loads) instead of channel RPCs. *warm | manual | `offsets.rs` migrated*
- **Memory ordering:** Use `Relaxed` for stats, `Release`/`Acquire` to publish data, and `SeqCst` only for documented total-order protocols (play/seek flags). Gate any `SeqCst` downgrade on benchmarks. Seqlock uses `AcqRel`/`Release` plus fence (`crates/kithara-hls/src/variant/flow/seqlock.rs`). *hot | manual | present*
- **Approved lock:** Use `kithara_platform::sync::Mutex` (wraps `parking_lot` natively, supports wasm). Keep it off RT-contended paths because `parking_lot` lacks priority inheritance on Apple. *hot | `arch.no-std-sync-mutex`, `platform_layer_hygiene` | enforced*
- **Priority inversion:** Pull a pre-filled ring on RT and degrade on underrun (`block_on_underrun` is offline opt-in only). Set explicit QoS on waiting producer threads. *warm | manual | present*
- **Wakeups:** Avoid `notify_waiters`, broadcast, and condition polling. Shard per loader lane; use `notify_one` or `Semaphore` for bounded waiters, `mpsc` for item queues, and `watch` for latest values. *warm | manual | present*
- **Latest-wins state:** Store gain or playhead in atomics, `watch`, triple buffers, or `ArcSwap`, not queues. Keep queues for event streams (`kithara-events` broadcast). *warm | manual | present*
