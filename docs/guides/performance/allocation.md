# Allocation and memory

*Tier legend and index: [performance.md](../performance.md).*

## Pooled buffers

Lease every recurring sample or byte buffer on hot and warm paths from the injected `PoolRegion`.
Do not allocate a fresh `Vec` per block, packet, or segment.
Do not call `shrink_to_fit` on a reused buffer.

- Build the region only at the composition root (`kithara-bufpool`: `OverallBudget`, `Pool`, `PoolConfig`, `PoolSlot`). Components never construct one.
- Size inventory with `PoolConfig::initial_buffers` and `PoolConfig::initial_capacity`. Drop oversized returns with `PoolConfig::max_retained_capacity`. No separate warm-up path exists.
- Call `clear()` to keep guard capacity across passes. Grow with `ensure_len()` or `try_extend_from_slice()` so the region budget runs first.
- Never fall back to a raw `Vec` on a budget rejection. See [realtime.md](realtime.md).
- Keep single-thread parse-and-discard scratch in a `thread_local!` `RefCell` cleared on entry. Use pools for cross-task ownership.

*tier: hot | detector: `perf.prefer-primitive-pool`, `perf.no-component-pool-construction` (ast-grep) | enforced*

## Layout and draw scratch

UI crates (`kithara-ui`, `kithara-app`) own no sample pool, and frame resizes rerun their passes.
`perf.reuse-layout-scratch` covers primitive types there instead of `perf.prefer-primitive-pool`.

- Untyped `collect::<Vec<_>>()` usually collects widgets, brushes, or nodes that no pool owns.
- Returning `Arc<[T]>`, `Rc<[T]>`, or `Box<[T]>` escapes reuse.
- Keep storage in retained widget or tree state. Accept iterator parameters for lists walked once.

*tier: hot | detector: `perf.reuse-layout-scratch` (ast-grep) | enforced*

## Ownership and sharing

- **Media payloads:** Pass across fetch, cache, and decode as `bytes::Bytes`, never deep-copied. Freeze once with `BytesMut::freeze()`. Use `clone()` and `slice()` (O(1)). Do not call `to_vec()` to share a range. *warm | manual | present*
- **Immutable strings:** Share ids and URLs as `Arc<str>` (`kithara-events` passes `item_id` and `src`). Do not add a string-interning crate. Stray copies remain only in cold FFI (symphonia demuxer, Android CSD). *warm | manual | present*
- **`Arc` glue:** Use one owner plus borrows, and snapshots or commands across threads. Use one coarse `Arc` only for real sharing. Per-field `Arc`, `Arc<Atomic*>`, and `Arc<Mutex<Collection>>` fail `arch.no-arc-mutex-godmap` and `arch.no-arc-mutex-collection`. *warm | ast-grep | enforced*
- **Error paths:** Model expected failures as `thiserror` enums or `Option`, not boxed strings. Build context only on the error branch. `snafu` was rejected. *warm | `rust.no-inherent-to-string`, `rust.no-to-string-method` | enforced*
- **Wasm peak:** `memory.grow` is one-way, so a whole-segment collect pins peak memory for process life. Stream through a pooled guard sized at the composition root. Do not use `wee_alloc`. *warm | manual | preventive*
- **Global allocator:** Kithara ships the system allocator, and RT lanes stay allocation-free for all allocators. Swap only at one owner site with a per-target benchmark (p99 decode loop and `phys_footprint`, not RSS). On Apple, MADV_FREE inflates RSS, so `mimalloc` needs `>= 3.1.4` or `MIMALLOC_PURGE_DECOMMITS=1`; `jemalloc` on arm64 needs `lg-page=14` (16K). *cold | manual | no swap present*

## Lint-caught wins

Run `just lint fast` and opt-in `just lint audit-clippy` for collect-iter roundtrips (`perf.no-collect-iter-roundtrip`), needless clones (`clone_from`), unreserved growth, owned-over-borrowed args, `useless_format`, `cmp_owned`, `useless_vec`, `drain_collect`, `large_enum_variant`, `needless_pass_by_value`, and write-only collections.
