# DSP math & data layout

*Tier legend and the rest of the family: [performance.md](../performance.md).*

## Float & DSP kernels

**`mul_add` is not portably an FMA.** It lowers to hardware fused multiply-add
only on aarch64 and Apple. On wasm32 (no scalar FMA opcode) and baseline x86
(SSE2; `+avx2` does not imply `+fma`), it calls libm fma, which is slower. Keep
`mul_add` on aarch64. Write plain FMA-contractable math on scalar wasm and x86,
or guarantee the target feature. `powf(2.0)` -> `powi(2)` and `hypot` are already
used right.

*tier: hot | detector: manual (clippy flop lints are nursery, not enabled) |
present in kithara (`backend::Filter`)*

**A serial float reduction will not vectorize; the fast-math escape is UB.**
LLVM cannot reassociate an `f32` add chain, so a naive sum stays scalar. The
algebraic operators allow reassociation, FMA contraction, and reciprocals with
only rounding differences. The `*_fast` intrinsics and fast-float crates cause
poison (UB) on NaN or Inf. Real audio hits NaN and Inf from codec glitches,
envelope divides, and unvalidated network streams.

```rust
let samples = [1.0_f32, -2.0, 0.5];
// Prefer algebraic_add over a serial sum() chain; never reach for fadd_fast.
let energy = samples.iter().fold(0.0_f32, |a, &s| a.algebraic_add(s * s));
assert!((energy - 5.25).abs() < 1e-6);
```

Runs in offline beat and waveform analysis, not in the RT callback.
*tier: hot | detector: manual (a `*_fast` ban is a trivial ast-grep candidate) |
present in kithara (beat analyzer)*

**IIR feedback needs a denormal story.** A biquad tail rings down into subnormals
on silent input, and every subnormal op stalls. Set FTZ and DAZ once on the RT
thread (aarch64 FPCR, x86_64 MXCSR). Clamp state below a threshold, or freeze
state on the silence fast path. wasm32 has no FTZ mechanism, and Apple aarch64
handles subnormals better. Measure per target and prefer algorithmic
suppression.

*tier: hot | detector: manual | present in kithara (`DirectForm1`, `backend::Filter` state)*

**Keep the kernel body branch-free and side-effect-free.** A log, allocation, or
inline `format!` mid-kernel blocks autovectorization and can allocate on RT.
Fold the condition over the block, then call one outlined `#[cold]` reporter.
LLVM cold-outlines error construction only on a rare branch. An early return for
silence or bypass is right (it avoids denormals); keep it intact. *tier: hot |
detector: manual (backlog `audit.tracing-in-loop-hot`) | present in kithara
(clean; the timestretch warning is block-level)*

- **Bounds-checked index in a sample loop** - `zip` the two slices, as in the
  biquad. The parallel three-array loop in the equalizer stays as-is because no
  clean iterator replaces it. *clippy `needless_range_loop`=deny*
- **Per-sample divide by a loop invariant** - hoist the reciprocal once and
  multiply. *manual; universally followed*
- **Raw `as` float/int cast in a hot loop** - risks silent truncation or sign
  loss per sample. Kithara uses `to_i16()` and other `ToPrimitive` conversions
  with explicit saturating fallback. *clippy `cast_lossless`,
  `cast_possible_truncation`, `cast_sign_loss`, `cast_precision_loss`*
- **Modulo over a runtime length in a ring index** - emits an integer divide per
  sample because the compiler cannot prove the length. Use a power-of-two
  capacity and mask a compile-time constant. *manual (backlog
  `audit.modulo-index` misses a hoisted modulo); present in equalizer bypass
  history*
- **Runtime-length loop over a compile-time-fixed kernel** - runtime slices add
  bounds checks and block unrolling. Put the size in the type and destructure
  `coefficients` once so it stays in registers. *present in kithara (resampler
  biquad)*
- **Expecting a runtime-sized chunk to unroll** - only a compile-time chunk
  width unrolls; runtime lengths stay on `chunks`. An adapter that drops
  `ExactSizeIterator` in a sample loop blocks fusion, so split chained iterators
  into two loops. Kithara's timestretch and beat blocks are runtime-length; its
  one chained iterator is a cold once-per-open cookie build.
- **DSP sized to a baked-in callback block** - a fixed array breaks on a smaller
  or odd device period. Decouple callback and processing with a ring. Size state
  to a declared maximum, as the audio worker and its sink do. *already-followed*

Watch for **runtime SIMD feature dispatch inside the inner loop** and a
**horizontal reduce inside the loop** (accumulate vertically, reduce once after
it). Neither occurs today: kithara delegates SIMD to Accelerate/vDSP, rten-simd,
and bungee, with no explicit SIMD of its own.

Boxing and inlining belong to [dispatch-build.md](dispatch-build.md). The FFI
surface belongs to [io-ffi.md](io-ffi.md). Two related kithara facts: the only
`#[async_trait]` is in kithara-net, where the per-request box is negligible next
to I/O. The 14 `#[inline(always)]` sites are inert no_block and test markers
that must inline, an exception to trusting fat LTO.

## Cache & data layout

**Array-of-structs scanned for one field.** Dragging a whole struct through L1
for one field (worse with an inline `String` or path) is the default layout
mistake. Keep hot fields contiguous and move cold metadata to a side table keyed
by a `u32` id. For DSP, use planar per-channel buffers iterated one channel at a
time. Interleave only at the device boundary, as bungee and the resampler do.
Never chase a `Box`ed or locked pointer chain in an inner loop.

*tier: hot | detector: manual | present in kithara (planar buffers, `u32` ids)*

- **Default SipHash for trusted internal keys** - DoS-hardened hashing adds no
  value for internal ids. Fx or aHash suits trusted keys; keep SipHash for
  untrusted external input. Profile first (string keys can stay cold). Justify
  any new hasher dependency at workspace level. *backlog
  `audit.default-hashmap-hot`; preventive*
- **`HashMap` for a tiny or ordered closed set** - linear scan of three to five
  HLS variants beats hashing and pointer chasing. Kithara keeps `VariantInfo` in
  a `Vec`. Use `BTreeMap` only for real range or ordered access.
- **False sharing of independently written hot atomics** - adjacent writes
  thrash one cache line. Pad each hot field to its own line, or keep separate
  allocations as kithara does. Confirm with a cache-to-cache profile before
  restructuring. *preventive: no packed site exists*
- **Lazy init and cold pages faulted on the first callback** - otherwise the
  first RT callback pays `LazyLock` init and a page fault. Force the table and
  pre-touch RT buffers during `prepare()`, off the deadline.
- **`SmallVec` as the default "fast `Vec`"** - adds a spill branch and fat
  inline storage to every move. Use `ArrayVec` for hard bounds and pooled
  buffers for reusable scratch. Use `SmallVec` only on profiled churn. Kithara's
  `SmallVec<[AudioChunk; 2]>` for zero-to-two returns is a deliberate exception.
  *see [allocation.md](allocation.md) for pooled scratch*

Watch for these three patterns:

- **Hand-zoned cache fields defeated by default representation** - pin field
  order with explicit `repr` and alignment so the compiler does not reorder it.
- **`get_unchecked` used to skip bounds checks** - never use it on network-fed
  decode paths. Narrow to a sub-slice or convert to a fixed array instead (zero
  sites today).
- **Manual prefetch on linear or strided access** - hardware prefetchers cover
  stride-1. Prefetch only irregular access at a measured distance.
