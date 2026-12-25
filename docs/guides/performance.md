# Performance

Lazy-loaded performance reference, split by theme. Open only the sub-file for your task.
Each entry states the rule, tier, detector, and live status.

*Tiers: hot = audio/decode/resampler/stretch/beat/bufpool; warm = stream/hls/file/net/storage/assets/abr/drm/queue/events/play; cold = platform/app/apple/ffi/encode.*

- [Allocation and memory](performance/allocation.md) - pooled buffers, scratch, sharing, allocators.
- [API, iterators, and collections](performance/api-iterators.md) - signatures, borrows, iterator fusion, data structures.
- [Real-time callback and locking](performance/realtime.md) - RT rules, lock-free sharing, atomics, ordering.
- [Async and concurrency](performance/async.md) - locks, channels, backpressure, tokio workers.
- [DSP math and data layout](performance/dsp-layout.md) - float math, FMA, denormals, cache, planar layout.
- [Dispatch and build](performance/dispatch-build.md) - `dyn` and generics, LTO, opt-level, codegen.
- [Strings, logging, IO, and FFI](performance/io-ffi.md) - allocation-free tracing, coarse FFI and wasm boundaries.
- [Benchmarking and methodology](performance/benchmarking.md) - shipping codegen, xruns, invariants, backlog.
