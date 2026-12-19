# Allocation & memory

*Tier legend and the rest of the family: [performance.md](../performance.md).*

## Pooled buffers (flagship)

Every recurring decoded-sample or byte buffer on a hot or warm path leases from
the injected `PoolRegion`. A fresh `Vec` per block, packet, or segment churns the
long-lived heap. Calling `shrink_to_fit` on a reused buffer returns its pages
immediately.

```rust
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolError, PoolSlot};

#[derive(Pool)]
struct AudioPools {
    samples: PoolSlot<f32>,
}

fn main() -> Result<(), PoolError> {
    let pools = AudioPools::builder(OverallBudget(1024 * 1024))
        .samples(
            PoolConfig::builder()
                .max_buffers(8)
                .initial_capacity(128)
                .build(),
        )
        .build()?;
    let mut buf = pools.get::<f32>(); // guard recycles on drop
    buf.ensure_len(4 * 2)?;
    let mut total_samples = 0;
    for packet in [&[0.25_f32, -0.25][..], &[0.5, -0.5][..]] {
        buf.clear();
        buf.try_extend_from_slice(packet)?;
        total_samples += buf.len();
    }
    assert_eq!(total_samples, 4);
    Ok(())
}
```

- The composition root injects the region; components never build one.
  `PoolConfig::initial_buffers` and `initial_capacity` size inventory there.
  `PoolConfig::max_retained_capacity` drops oversized returns at the boundary.
  No separate warm-up path exists.
- `clear()` keeps the guard's capacity for the next pass. `ensure_len()` and
  `try_extend_from_slice()` grow only after checking the region budget.
- Never escape a budget rejection into a raw `Vec`. That hides a broken budget
  contract. See [realtime.md](realtime.md).
- Parse-and-discard scratch that stays on one thread can live in a
  `thread_local!` `RefCell` cleared on entry. Pools handle cross-task ownership.
  Keep both kinds of churn off long-lived caches.

*tier: hot | detector: `perf.prefer-primitive-pool` + `perf.no-component-pool-construction` (ast-grep) | already-enforced*

## Layout and draw scratch

UI crates own no sample pool, and frame resizes rerun their passes.
`perf.reuse-layout-scratch` covers `kithara-ui` and `kithara-app` instead of
`perf.prefer-primitive-pool`. It checks primitive types only. An untyped
`collect::<Vec<_>>()` usually collects widgets, brushes, or nodes that no pool
owns. A buffer leaving as `Arc<[T]>`, `Rc<[T]>`, or `Box<[T]>` has escaped.

The retained widget or tree state owns storage. A list walked once must be an
iterator parameter, not a collection.

*tier: hot | detector: `perf.reuse-layout-scratch` (ast-grep) | already-enforced*

## Ownership & sharing

**Media payloads are ref-counted, never deep-copied.** Pass them across
fetch -> cache -> decode as `bytes::Bytes`. `clone()` bumps a refcount, and
`slice()` is an O(1) alloc-free view. Producers freeze once with
`BytesMut::freeze()`. Never call `to_vec()` on a range to share it.

Share immutable ids and URLs as `Arc<str>` (kithara-events passes `item_id` and `src`
this way); no string-interning crate is needed. Stray copies remain only in
cold FFI spots (symphonia demuxer, android CSD).

*tier: warm | detector: manual | present*

**`Arc` is not ownership glue.** Use one owner plus borrows, and snapshots or
commands across threads. Use one coarse `Arc` only for real sharing. Per-field
`Arc`, `Arc<Atomic*>` glue, and `Arc<Mutex<Collection>>` god-maps fail the
AGENTS.md red-flag gate, `arch.no-arc-mutex-godmap`, and
`arch.no-arc-mutex-collection`.

*tier: warm | detector: ast-grep | already-enforced*

**Error paths do not allocate eagerly.** Model expected conditions as thiserror
enum variants or `Option`, not boxed strings. Build context lazily on the error
branch only. snafu was rejected.

*tier: warm | detector: `rust.no-inherent-to-string` + `rust.no-to-string-method` | already-enforced*

**A wasm transient peak is permanent.** `memory.grow` is one-way. A
whole-segment collect pins its peak for the process lifetime. Stream through a
pooled guard sized at the composition root. Never use wee_alloc.

*tier: warm | detector: manual | preventive (kithara ships a wasm build)*

**Global allocator.** Kithara ships the system allocator. RT lanes stay
allocation-free for every allocator choice. A swap needs a per-target benchmark
(p99 decode loop and `phys_footprint`, not RSS) and one owner site. If mimalloc
is adopted on Apple, MADV_FREE inflates RSS: pin >= 3.1.4 or set
`MIMALLOC_PURGE_DECOMMITS=1`. jemalloc on arm64 needs `lg-page=14` (16K).

*tier: cold | detector: manual | no swap present*

## Cheap wins, each already caught by a lint

- **Collect-then-iterate roundtrip** - sum or fold the iterator. Do not
  materialize a `Vec` to walk it once. *`perf.no-collect-iter-roundtrip`*
- **Needless clone / clone-assign** - `clone_from` reuses the destination's
  allocation in a reuse loop. Borrowed downstream values need no clone.
  *opt-in `just lint audit-clippy`*
- **Grow without reserve** - call `Vec::with_capacity` and `extend` when the
  length is known. The beat analyzer reserves `frames * 2`. *manual, red-flags*
- **Owned where borrowed fits** - take `&str` and `&[u8]` when the body only
  reads. Use `Arc<str>` and `Arc<[u8]>` instead of `Arc<String>` and
  `Arc<Vec<u8>>`. *clippy `unnecessary_to_owned`, `ptr_arg`=deny,
  `redundant_allocation`, `box_collection`*
- **`format!` for concatenation, or comparing an owned string** - push onto an
  owned `String`. Compare the typed value instead of its rendering. *clippy
  `useless_format` / `cmp_owned`*
- **`vec!` for fixed data** - iterate the array literal. *clippy `useless_vec`*
- **drain-collect** - use `mem::take` for the whole buffer. Feed `drain(..)`
  into `extend` or `for_each` when the tail survives. *clippy `drain_collect`*
- **Fat enum variant / by-value parameter** - an unboxed fat variant sizes the
  whole enum to its largest arm. Box the payload and pass `&AudioChunk`.
  *clippy `large_enum_variant` / `needless_pass_by_value`*
- **Write-only collection** - delete the collection and the loop that fills it.
  *opt-in `just lint audit-clippy`*

## Watch-for (no such shape in kithara today)

- **Boxed node graph instead of an arena** - avoid per-node `Box`/`Rc` trees.
  Use phase-scoped `bumpalo` (Copy/POD) or `typed-arena` (runs Drop).
- **`Rc<RefCell<_>>` or `Arc<RwLock<_>>` pointer web** - use slotmap index
  handles or an owner plus ids. Only config-level `Arc<RwLock<_>>` exists,
  governed by `arch.no-arc-mutex-godmap`.
- **serde owned `String`/`Vec` for borrowable input** - deserialize borrowed and
  keep source `Bytes` alive. Kithara uses rkyv and a hand-written HLS parser, so
  no serde-borrow path exists.
- **Manual zeroing loop** - `vec![0.0f32; n]` lowers to `alloc_zeroed` for a
  fresh buffer. `fill()` on a live slice reuses an RT buffer. Never hand-roll
  the loop. Existing single-element `push` sites are padding, not zero-fills.
- **dhat heap-count assertions in parallel libtest** - libtest runs tests in
  parallel. Put no-alloc RT contract assertions in a dedicated integration-test
  file (separate process).
