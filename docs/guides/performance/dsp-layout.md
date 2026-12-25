# DSP math and data layout

*Tier legend and index: [performance.md](../performance.md).*

## Float and DSP kernels

- **FMA portability:** `mul_add` lowers to hardware FMA only on aarch64 and Apple. On wasm32 and baseline x86 (SSE2; `+avx2` lacks `+fma`), it calls slower libm `fma`. Use plain FMA-contractable math there or require the feature. Keep `powi(2)` and `hypot` (`backend::Filter`). *hot | manual | present*
- **Float reductions:** Serial `f32` add chains block vectorization. Use `algebraic_add` in offline beat and waveform analysis (`kithara-beat` analyzer). Never use `*_fast` intrinsics or fast-float crates because glitches, divides, and network audio produce NaN or Inf (UB/poison). *hot | manual | present*
- **Denormals:** Set FTZ and DAZ once on RT threads (aarch64 FPCR, x86_64 MXCSR). Clamp or freeze IIR state on silence (`DirectForm1`, `backend::Filter`). Wasm32 lacks FTZ, so prefer algorithmic suppression and measure per target. *hot | manual | present*
- **Branch-free kernels:** Keep logs, allocations, and `format!` out of sample loops. Fold conditions over the block and call one `#[cold]` reporter. Keep silence and bypass early returns. *hot | manual (backlog `audit.tracing-in-loop-hot`) | clean*
- **Indexed loops:** Use `zip` on two-slice loops (clippy `needless_range_loop`, deny). Keep the three-array equalizer loop as-is.
- **Invariant divides:** Hoist loop-invariant reciprocals once and multiply. *manual | followed*
- **Numeric casts:** Replace raw `as` casts in hot loops with `ToPrimitive` conversions such as `to_i16()` and saturating fallback (`cast_lossless`, `cast_possible_truncation`, `cast_sign_loss`, `cast_precision_loss`).
- **Ring modulo:** Use power-of-two capacity and constant mask instead of runtime modulo (backlog `audit.modulo-index`; present in equalizer bypass history).
- **Fixed kernels:** Encode compile-time kernel sizes in the type and destructure `coefficients` once (resampler biquad).
- **Chunking:** Only compile-time widths unroll; runtime lengths stay on `chunks` (timestretch, beat). Split chained iterators that drop `ExactSizeIterator`.
- **Block sizing:** Decouple callback and processing with a ring and size state to a declared maximum (audio worker and sink). *followed*
- **Cross-guide notes:** Boxing and inlining live in [dispatch-build.md](dispatch-build.md); FFI lives in [io-ffi.md](io-ffi.md). Only `kithara-net` uses `#[async_trait]`. The 14 `#[inline(always)]` sites are `no_block` and test markers.

## Cache and data layout

- **Contiguous hot fields:** Use planar per-channel buffers and interleave only at the device boundary (bungee, resampler). Move cold metadata to a side table keyed by `u32` id. Do not chase boxed or locked pointers in inner loops. *hot | manual | present*
- **Tiny closed sets:** Scan `Vec<VariantInfo>` linearly for 3-5 HLS variants instead of hashing. Use `BTreeMap` only for ordered or range access.
- **Pre-touch on `prepare()`:** Force `LazyLock` tables and pre-touch RT buffers off the deadline so the first callback skips init and page faults.
- **`SmallVec`:** Adds spill branches and inline size on moves. Use `ArrayVec` for hard bounds and pooled buffers for scratch ([allocation.md](allocation.md)). `SmallVec<[AudioChunk; 2]>` is a deliberate exception.
- **`get_unchecked`:** Do not skip bounds checks on network-fed decode. Narrow to a sub-slice or fixed array (zero sites today).
