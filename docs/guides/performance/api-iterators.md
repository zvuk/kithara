# API, iterators, and collections

*Tier legend and index: [performance.md](../performance.md).*

## Ownership and API signatures

| Rule | Tier | Detector | Status |
| --- | --- | --- | --- |
| Take `&str`, `&[u8]`, `&Path`, not `&String`, `&Vec<u8>`, `&PathBuf`. | warm | clippy `ptr_arg` (deny) | enforced |
| Borrow read-only params as `&T`. Take by value only to move, store, or consume. | warm | clippy `needless_pass_by_value` (warn) | enforced |
| Take `&T` when `&mut T` never mutates. | warm | `just lint audit-clippy` (`needless_pass_by_ref_mut`) | preventive |
| Return `&str` or `Cow<'_, str>` instead of allocating to satisfy borrows. | warm | manual (`unnecessary_to_owned`) | preventive |
| Pass small `Copy` types (`u64`, `usize`) by value, not `&T`. | warm | clippy `trivially_copy_pass_by_ref` (warn) | enforced |

## Iterators and collections

| Rule | Tier | Detector | Status |
| --- | --- | --- | --- |
| Fuse `map().filter().map()` into `filter_map` and `map().flatten()` into `flat_map`. | warm | clippy `manual_filter_map`, `map_flatten`, `flat_map_option` | enforced |
| Put `.cloned()` after `.filter()` and `.take()` so only survivors clone. | hot | `just lint audit-clippy` (`iter_overeager_cloned`) | preventive |
| Use `.copied()` for `Copy` items or `.cloned()` instead of `.map(\|x\| x.clone())`. | hot | `perf.prefer-cloned`, clippy `cloned_instead_of_copied` (deny) | enforced |
| Call `.len()` on slices and strings instead of `iter().count()` or `chars().count()`. | warm | `perf.no-iter-count` | enforced |
| Use `sort_unstable_by(f32::total_cmp)` to skip O(n) scratch on floats and primitives. | hot | manual (proposed `perf.no-stable-sort-total-cmp`) | `crates/kithara-analysis/src/beat/grid/core.rs`, `crates/kithara-analysis/src/slots/loudness/meter.rs`, `crates/kithara-beat/src/dsp/period.rs`, `crates/kithara-beat/src/dsp/tracker.rs` |
| Replace `for` push loops over iterators with `.collect()` or `.extend()`. | warm | clippy `needless_for_each` | enforced |
| Replace single-slice index loops with `.iter().enumerate()` or `chunks_exact(N)`. | hot | clippy `needless_range_loop` (deny) | enforced |

## Data structures

| Rule | Tier | Detector | Status |
| --- | --- | --- | --- |
| Build a `HashSet` once instead of calling `Vec::contains` inside `retain` or a loop. | warm | manual (backlog `audit.linear-scan-in-loop`) | `kithara-assets` LRU/pin use `&HashSet` |
| Use `map.entry(k).or_insert_with(make)` instead of `contains_key` followed by `insert`. | warm | clippy `map_entry` | enforced (clean) |
| Use `VecDeque` (`pop_front`/`push_back`) for FIFO queues instead of `Vec::remove(0)` or `insert(0, ..)`. | hot | manual (backlog `audit.vec-as-queue`) | trimmer fixed; cold sim waker list in `kithara-platform/src/flash/tokio/mpsc.rs` |
