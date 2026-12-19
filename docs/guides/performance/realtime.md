# Real-time callback & locking

*Tier legend and the rest of the family: [performance.md](../performance.md).*

## RT-audio callback

The device callback runs under a hard sub-millisecond deadline. One invariant
governs everything reached from `process()`: no blocking, no unbounded waits, no
allocator calls, and no OS calls. Cross the boundary with a wait-free SPSC ring
for PCM and commands. Use atomics or `ArcSwap` for state the callback reads.

```rust
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use kithara_test_utils::kithara;
use ringbuf::{
    HeapCons, HeapRb,
    traits::{Consumer as _, Producer as _, Split as _},
};

struct Shared {
    playing: AtomicBool,
}

struct Processor {
    cons: HeapCons<f32>,
    shared: Shared,
}

impl Processor {
    #[kithara::rtsan_forbid_blocking]
    fn process(&mut self, out: &mut [f32]) {
        for slot in out.iter_mut() {
            *slot = self.cons.try_pop().unwrap_or(0.0); // preallocated ring slots
        }
        if self.shared.playing.load(Relaxed) {
            // Atomic read only; no locks or allocations.
        }
    }
}

fn main() {
    let (mut prod, cons) = HeapRb::new(8).split();
    assert!(prod.try_push(0.5).is_ok());
    let mut processor = Processor {
        cons,
        shared: Shared {
            playing: AtomicBool::new(true),
        },
    };
    let mut out = [0.0_f32; 2];
    processor.process(&mut out);
    assert_eq!(out, [0.5, 0.0]);
}
```

- **No blocking primitive** (I1). No lock guard, no `.await`, no channel `recv()`
  in the body. Each can preempt or wait unboundedly and cause an xrun.
  *detector: `kithara::rtsan_forbid_blocking` plus the rtsan and no_block lanes*
- **No logging, syscall, or I/O** (I4, I5). A subscriber formats, allocates, and
  locks on the emitting thread. `kithara::probe` (USDT) is the approved RT-safe
  trace; otherwise bump a `Relaxed` counter for the UI. A `warn!` is allowed
  only on a lost cold branch such as panic or evict. *detector:
  `rust.no-debug-prints` covers `println!` and `dbg!`; tracing is manual*
- **No unbounded work or allocation** (I6). Preallocate to the declared maximum
  in `prepare()` or `new_stream()` and reuse storage. The body indexes into it:
  no `Vec::new`, `Box`, `format!`, or map growth. See
  [allocation.md](allocation.md).
- **No std, tokio, or crossbeam channel across the boundary** (I7). mpsc
  allocates nodes and can park. Use a fixed-capacity `ringbuf` SPSC (`HeapRb`
  split into `HeapProd`/`HeapCons`). Move preallocated slots; coalesce or drop
  when full. *detector: `arch.no-raw-tokio-sync` (ast-grep), already-enforced*
- **No deallocation** (I8). Never drop the last `Arc`, `Vec`, or `Box` inside
  `process()`, or `free()` runs on the callback. Return the value over a ring to
  an off-RT collector (`discard_track`).
- **No pool-miss fallback** (I9). Pre-fill the pool to a computed budget at
  startup and size inventory with buffer-pool benchmarks. Get the checked guard
  during preparation and count misses to fix the budget. Silent alloc-on-miss
  hides a broken budget contract; keep fallbacks off the rtsan produce core.
  *detector: `perf.prefer-primitive-pool` + `perf.no-component-pool-construction`*
- **Thread priority** (I2). cpal/firewheel create and QoS-promote the device
  callback thread, not kithara. Decode and produce threads stay ring-decoupled
  from the callback deadline and degrade on underrun. Promoting feed threads to
  RT priority and joining Apple os_workgroup is an open audit item, not current
  behavior. Keep the RT thread count small and fixed.

*tier: hot | detector: rtsan and no_block lanes (mostly manual) | present in
kithara: SPSC rings instead of tokio or crossbeam mpsc, and tracing-free DSP
crates. The manual census covers the kithara-play processor, not a workspace
sweep.*

Measuring worst-case duration, xrun counters, and profiler perturbation belongs
to [benchmarking.md](benchmarking.md).

## Sync & atomics

**Read-mostly hot state uses `ArcSwap`, not a `RwLock` read.** `load()` is
wait-free, whereas `read()` CASes a shared cacheline under contention. Writers
RCU by storing a fresh `Arc`. Never call `load_full()` per block, since it bumps
the atomic refcount each callback. Clone the `Arc` once at setup and take a
`Guard` per block. Pre-warm the arc_swap debt node before playback so the first
store does not allocate on RT.

Serialize concurrent writers behind a small write-side `Mutex` only when
load-mutate-store must not race. Readers poll a `snapshot()` (Relaxed loads of
position, duration, frontier) instead of a channel round-trip. Channels carry
commands and ownership transfer, not status queries. *tier: warm | detector:
manual | present (offsets.rs migrated RwLock -> ArcSwap)*

**Weakest ordering that carries the invariant, never reflexive `SeqCst`.**
`SeqCst` is a full barrier on ARM; independent counters need none. Use `Relaxed`
for stats. Pair a `Release` store with an `Acquire` load to publish and consume
data. Keep `SeqCst` only for real total-order protocols (kithara uses it on seek
and play flags) and document why. Downgrading `SeqCst` is bench-gated and
correctness-sensitive, never a blanket rewrite.

*tier: hot | detector: manual | present (play/seek `SeqCst`, stats `Relaxed`,
seqlock `AcqRel`/`Release` plus fence)*

**One approved lock: `kithara_platform::sync::Mutex`.** It wraps parking_lot
natively, implements wasm, and centralizes poison and hang handling. parking_lot
lacks priority inheritance on Apple. Keep it off locks that an RT or high-QoS
thread can contend; use atomics or SPSC there. The std-versus-parking_lot choice
is settled workspace-wide. *tier: hot | detector: `arch.no-std-sync-mutex`
(ast-grep) + devtools platform_layer_hygiene | already-enforced*

**No priority inversion.** Without priority inheritance, an RT thread parked on
a low-priority lock stalls behind it. The RT side pulls a pre-filled ring and
degrades on underrun (`block_on_underrun` is offline opt-in only). Where waiting
is valid, use the platform `Mutex` and set explicit QoS on the producer thread.
*tier: warm | detector: manual | present (ring-decoupled produce)*

**No thundering-herd wakeups.** `notify_waiters`, broadcast, and condition
polling wake N threads to fight over one slot. Shard per loader lane so each item
goes to one receiver. `notify_one` and `Semaphore` wake bounded waiters. Use
mpsc for one worker per item and watch for latest-value fan-out. *tier: warm |
detector: manual | present (loader lanes isolated per track)*

**Latest-wins state does not belong in a queue.** Pushing gain or playhead
through mpsc builds a stale backlog. Store latest-wins state in an atomic, a
watch channel, a triple buffer, or `ArcSwap`. Keep queues for event streams where
every item must run (kithara-events broadcast). *tier: warm | detector: manual |
present*

## Watch-for (absent in kithara)

- **Non-lock-free AtomicCell** - crossbeam silently falls back to an internal
  spinlock for oversized payloads. If introduced, static-assert lock-freedom or
  pack state into a `u64`. Today small state uses plain atomics or `ArcSwap`.
- **Naive spin-lock on the RT thread** - avoid hand-rolled `try_lock` loops or
  spin busy-waits on the audio thread. RT sharing uses lock-free
  ring/atomics/seqlock; non-RT uses platform `Mutex`. Existing `spin_loop()` is
  a bounded seqlock retry, and `compare_exchange()` sites are bounded CAS in
  bufpool budget accounting.
- **Naive seqlock** - plain non-atomic payload reads are UB even on discarded
  retries. Read per-word atomics `Relaxed`, then `fence()` with `Acquire` before
  rechecking the version. `SeqAnchorCell` in
  crates/kithara-hls/src/variant/flow/seqlock.rs is the reference form.
- **One global hot atomic counter** - many-thread `fetch_add` contends one
  cacheline. Shard it with cache padding, or accumulate per block and flush once
  with `Relaxed` add. Kithara's static atomics are rare id generators (one bump
  per worker or bus), not contended.
