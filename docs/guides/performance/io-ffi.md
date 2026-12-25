# Strings, logging, IO, and FFI

*Tier legend and index: [performance.md](../performance.md).*

## Strings, logging, and IO

- **Tracing fields:** Gate expensive `?` and `%` fields with `if tracing::enabled!(Level::TRACE)` because args evaluate even when `TRACE` is off. Fold per-frame stats into a `Relaxed` atomic counter. *warm | manual | present*
- **Deferred events:** Send typed `Copy` structs through the bounded deferred `EventBus` (enqueue/flush, drop-oldest on full). Do not emit `format!` strings or cloned `Vec` payloads per decoded chunk. *warm | manual | present*
- **Ship log floor:** Set tracing `release_max_level_info` when verbosity floors are needed in ship builds (not set in any `Cargo.toml` today). *warm | manual | unset*
- **Control-rate formatting:** Keep `fmt::Display` for control-rate headers (`RangeSpec`). Reserve `itoa` or `ryu` for per-frame numeric IO (none exists). *warm | `rust.no-inherent-to-string` | enforced*
- **Sized IO buffers:** Pre-size durable payloads from `Content-Length` with `BytesMut::with_capacity` and call `freeze()`. Lease reusable byte scratch from `PoolRegion<S>::get::<u8>()` with `try_extend_from_slice`. *warm | `perf.prefer-primitive-pool` | present*

## FFI and platform boundaries

- **Coarse control plane:** Expose opaque handles (`Arc<AudioPlayerItem>`), scalar getters (`current_time`, `current_time_ms_js`), one batched snapshot (`FfiPlayerSnapshot`), and push observers (`set_observer`). *cold | manual | present*
- **No chatty getters:** Do not poll per-frame `String`, `Vec`, record, or enum getters. UniFFI copies through `RustBuffer` (UTF-8) and `wasm-bindgen` copies with `TextEncoder`/`TextDecoder`. Keep the RT audio callback in Rust. *cold | manual | present*
