# API, iterators & collections

*Tiers: hot = audio/decode/resampler/stretch/beat/bufpool; warm = stream/hls/file/net/storage/assets/abr/drm/queue/events/play; cold = platform/app/apple/ffi/encode.*

## Ownership & API signatures

**Reference param over a smart-pointer type.** `ptr_arg=deny` keeps this clean.

```text
// bad
fn open(s: &String, b: &Vec<u8>, p: &PathBuf) { ... }
// good
fn open(s: &str, b: &[u8], p: &Path) { ... }
```

*tier: warm | detector: clippy `ptr_arg` (deny) | already-enforced*

**By-value param the body only reads.**

```text
// bad
fn score(cfg: DecodeConfig) -> f32 { cfg.gain * 2.0 }
// good
fn score(cfg: &DecodeConfig) -> f32 { cfg.gain * 2.0 }   // take by value only to move/store/consume
```

*tier: warm | detector: clippy `needless_pass_by_value` (warn) | already-enforced*

**`&mut` that never mutates.**

```text
// bad
fn depth(buf: &mut RingCons) -> usize { buf.len() }
// good
fn depth(buf: &RingCons) -> usize { buf.len() }
```

*tier: warm | detector: opt-in `just lint audit-clippy` (`needless_pass_by_ref_mut`) | preventive*

**Allocate an owned return to satisfy the borrow checker.**

```text
// bad
fn codec_name(&self) -> String { self.name.to_string() }
// good
fn codec_name(&self) -> &str { &self.name }          // Cow<'_, str> when sometimes-owned
```

Allocate only for genuinely new data; hand back a borrow otherwise.
*tier: warm | detector: manual (overlaps clippy `unnecessary_to_owned`) | preventive*

**`&T` for a small `Copy` type.**

```text
// bad
fn seek(pos: &u64, idx: &SegmentIdx) { ... }
// good
fn seek(pos: u64, idx: SegmentIdx) { ... }
```

*tier: warm | detector: clippy `trivially_copy_pass_by_ref` (warn) | already-enforced*

## Iterators & collections

**Unfused adapters (`map().flatten()`, `filter().map()`).**

```text
// bad
segs.iter().map(|s| s.key.parse().ok())        // -> Iterator<Option<T>>
    .filter(Option::is_some).map(Option::unwrap)
segs.iter().map(load_keys).flatten()
// good
segs.iter().filter_map(|s| s.key.parse().ok())
segs.iter().flat_map(load_keys)
```

*tier: warm | detector: clippy `manual_filter_map`/`map_flatten`/`flat_map_option` | already-enforced*

**Clone before you narrow.**

```text
// bad
frames.iter().cloned().filter(|f| f.voiced).take(8)
// good
frames.iter().filter(|f| f.voiced).take(8).cloned()   // clone only the survivors
```

*tier: hot | detector: opt-in `just lint audit-clippy` (`iter_overeager_cloned`) | preventive*

**`.map(|x| x.clone())` instead of `.cloned()`/`.copied()`.**
Watch for: `iter.map(|x| x.clone())` - `.copied()` for `Copy`, `.cloned()` otherwise.
*tier: hot | detector: ast-grep `perf.prefer-cloned` + clippy `cloned_instead_of_copied` (deny) | already-enforced*

**`iter().count()` where a length exists.**
Watch for: `slice.iter().count()` / `s.chars()...count()` when `.len()` is O(1) - use `slice.len()`.
*tier: warm | detector: ast-grep `perf.no-iter-count` | already-enforced*

**Stable `sort_by` on floats/primitives.** Stability is meaningless under `total_cmp`; the stable sort still pays for an O(n) scratch buffer.

```rust
# let mut onsets = [3.0_f32, 1.0, 2.0];
// bad
onsets.sort_by(f32::total_cmp);
// good
onsets.sort_unstable_by(f32::total_cmp);
# assert_eq!(onsets, [1.0, 2.0, 3.0]);
```

Live sites: `analysis/beat/grid.rs`, `analysis/beat/analyzer.rs`, `kithara-beat/src/postprocess.rs`.
*tier: hot | detector: proposed ast-grep `perf.no-stable-sort-total-cmp` (M3); today manual | present in kithara*

**Full sort for top-k / median.**
Watch for: `v.sort(); &v[..k]` - use `v.select_nth_unstable_by(k, cmp)`. Not currently present.
*tier: n/a | detector: manual | preventive*

**`for ... { out.push(x) }` over an iterator.**

```rust
# let segs = [(0_usize, "init"), (1, "media")];
// bad
let mut out = Vec::new();
for s in segs.iter() { out.push(s.0); }
// good
let out: Vec<_> = segs.iter().map(|s| s.0).collect();   // or out.extend(segs.iter().map(|s| s.0))
# assert_eq!(out, vec![0, 1]);
```

*tier: warm | detector: clippy `needless_for_each` + AGENTS red-flags | already-enforced*

**Manual index loop with bounds checks over one slice.**
Watch for: `for i in 0..slice.len() { slice[i] }` - use `.iter().enumerate()` / `chunks_exact(N)`; already applied to the trimmer in W1.
*tier: hot | detector: clippy `needless_range_loop` (deny) | already-enforced*

## Data-structure choice

**Linear membership scan in a loop (O(n|m))**

```text
// bad: retain re-scans a Vec for every key (kithara-assets flush/core.rs:155)
let alive: Vec<usize> = live_keys().collect();
self.non_durable.retain(|k| alive.contains(k));
// good: build the set once, membership is O(1)
let alive: HashSet<usize> = live_keys().collect();
self.non_durable.retain(|k| alive.contains(k));
```

Most kithara membership already uses `&HashSet` (assets LRU/pin); the flush retain is the live exception.
*tier: warm | detector: manual (backlog `.audit/rules/audit.linear-scan-in-loop.yml`) | present in kithara*

**contains_key + insert double lookup**

```rust
# use std::collections::HashMap;
# let mut map: HashMap<u32, u32> = HashMap::new();
# let k = 1;
# let make = || 42;
// bad: hashes and probes k twice
if !map.contains_key(&k) { map.insert(k, make()); }
// good: one lookup, value built only on vacancy
map.entry(k).or_insert_with(make);
# assert_eq!(map[&1], 42);
```

*tier: warm | detector: clippy `map_entry` (default-on) | already-enforced (no occurrence)*

**HashMap + post-sort instead of BTreeMap**

```rust
# use std::collections::{BTreeMap, HashMap};
# let map = HashMap::from([(2_u32, 20_u32), (1, 10)]);
# let ordered = BTreeMap::from([(1_u32, 10_u32), (2, 20)]);
// bad: hash map re-sorted every time you need ordered output
let mut out: Vec<_> = map.iter().collect();
out.sort_by_key(|(k, _)| *k);
// good: BTreeMap yields keys in order for free
let ordered_keys: Vec<_> = ordered.keys().copied().collect();
# assert_eq!(out, vec![(&1, &10), (&2, &20)]);
# assert_eq!(ordered_keys, vec![1, 2]);
```

Only switch when you *repeatedly* iterate in key order; a one-shot sort of a small Vec (abr candidates) is fine, don't over-rotate to BTreeMap.
*tier: warm | detector: manual | preventive (not present)*

**Vec::remove(0) / insert(0,..) as a FIFO (O(n) shift)**

```rust
# {
# let mut queue = vec![1_u32, 2];
// bad: remove(0) shifts every remaining element on each pop
let next = queue.remove(0);
# assert_eq!(next, 1);
# }
# {
# let mut queue = std::collections::VecDeque::from([1_u32, 2]);
// good: VecDeque, O(1) at both ends
let next = queue.pop_front();   // queue.push_back(item)
# assert_eq!(next, Some(1));
# }
```

The hot gapless trimmer queue was moved off `remove(0)` in W1; remaining `remove(0)` lives only in cold sim waker lists (`kithara-platform/src/flash/tokio/mpsc.rs`).
*tier: hot | detector: manual (backlog ast-grep `audit.vec-as-queue`, promotable) | hot instance already fixed*

**ZST map values** - watch for `HashMap<K, ()>` used as a set; use `HashSet<K>`. Absent today (sets are declared `HashSet`); would surface via the opt-in pedantic sweep if introduced. *tier: n/a | detector: clippy `zero_sized_map_values` (pedantic, opt-in) | preventive*
