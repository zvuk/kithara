# Performance

Lazy-loaded performance reference, split by theme. Open only the sub-file for your task. Each entry shows bad -> good and its detector (ast-grep or clippy lint, opt-in `just lint audit-clippy`, or manual).

*Tiers: hot = audio/decode/resampler/stretch/beat/bufpool; warm = stream/hls/file/net/storage/assets/abr/drm/queue/events/play; cold = platform/app/apple/ffi/encode.*

- [Allocation & memory](performance/allocation.md) - buffers, pools, clones, capacity, arenas.
- [API, iterators & collections](performance/api-iterators.md) - signatures, borrows, iterator fusion, data structures.
- [Real-time callback & locking](performance/realtime.md) - RT-thread rules, lock-free sharing, atomics, ordering.
- [Async & concurrency](performance/async.md) - channels, backpressure, tokio, spawn and blocking rules.
- [DSP math & data layout](performance/dsp-layout.md) - float/FMA/denormals, SIMD, cache, planar layout.
- [Dispatch & build](performance/dispatch-build.md) - `dyn` compared to generics, inline, LTO, opt-level, codegen.
- [Strings, logging, IO & FFI](performance/io-ffi.md) - allocation-free logging, coarse FFI/wasm surface.
- [Benchmarking & methodology](performance/benchmarking.md) - measuring shipping codegen, xruns, repo invariants, backlog.
