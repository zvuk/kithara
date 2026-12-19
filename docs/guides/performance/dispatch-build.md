# Dispatch & build

*Tiers: hot = audio/decode/resampler/stretch/beat/bufpool; warm = stream/hls/file/net/storage/assets/abr/drm/queue/events/play; cold = platform/app/apple/ffi/encode.*

## Dispatch & compile-time

**Per-sample virtual dispatch** - hoist `dyn`/`Box<dyn>` calls to block or track granularity so inner loops inline and vectorize.

```text
// bad: one vtable call per sample
for x in buf.iter_mut() { *x = effect.process_sample(*x); }
// good: one vtable call per block, monomorphic loop inside the impl
for effect in &mut self.effects { effect.process(buf); } // Vec<Box<dyn Stage>>
```

Use `enum` + `match` for closed sets. Keep `dyn` only for runtime backends (`Box<dyn Decoder>` per track, `Box<dyn StretchBackend>` per stream).
*tier: hot | manual (dyn-in-hot-loop proposed) | present (Decoder/StretchBackend)*

**Monomorphization bloat** - delegate from a thin generic shell to one non-generic core so only the shell duplicates.

```text
// bad: whole 500-line body monomorphized for every <D, C>
fn run<D: Demux, C: Codec>(d: D, c: C) -> Pcm { /* 500 lines */ }
// good: thin generic shell, one core compiled once
fn run<D: Demux, C: Codec>(d: D, c: C) -> Pcm { run_core(&mut erase(d, c)) }
#[inline(never)] fn run_core(io: &mut dyn DecodeIo) -> Pcm { /* 500 lines */ }
```

Applies to iOS size only after `cargo llvm-lines` or `cargo bloat --release` (in justfile) proves a generic dominates.
*tier: hot | manual (census unmeasured) | preventive*

**Recomputing statics per call** - cache registries and tables once; never rebuild on the hot path.

```text
// bad: rebuild the codec registry every call
fn registry() -> CodecRegistry { CodecRegistry::build() }
// good
static CODEC_REGISTRY: OnceLock<CodecRegistry> = OnceLock::new();
fn registry() -> &'static CodecRegistry { CODEC_REGISTRY.get_or_init(CodecRegistry::build) }
```

*tier: hot | manual | present (symphonia `CODEC_REGISTRY: OnceLock`)*

**`Box<dyn T>` return where `impl Trait` fits** - avoid boxing one concrete type. Every `Box<dyn>` return here (`build_backend`, `create_decoder`) is a runtime-selected, stored trait object that `impl Trait` cannot express.
*tier: hot | `just lint audit-clippy` (`unnecessary_box_returns`, pedantic) | clean*

## Build/codegen/LTO

**Size profile starves DSP autovectorization** (FIXED) - workspace ships `opt-level = "z"`, disabling autovectorization and lowering inline thresholds. Without a SIMD crate, `"z"` ships scalar. Release sets speed opt for third-party crates; workspace crates stay `"z"`:

```toml
[profile.release.package."*"]
opt-level = 3
```

Overrides reach crate codegen and build script `OPT_LEVEL`. Only scripts reading `OPT_LEVEL` pass it to C++.

| crate | build | override effect |
| --- | --- | --- |
| `signalsmith-stretch`, `fdk-aac-sys`, `zstd-sys` | `cc` | All C/C++ with `OPT_LEVEL`; `fdk-aac-sys` moves 171 files `-Oz` -> `-O3` (`aacdecoder.cpp` included). |
| `btls-sys`, `aws-lc-sys` | `cmake` | `CMAKE_BUILD_TYPE`: `MinSizeRel` (`-Os -DNDEBUG`) -> `Release` (`-O3 -DNDEBUG`). |
| `bungee-sys` | `cmake` + `cpp_build` | Rust + wrapper only; `build.rs` reads `PROFILE` (not `OPT_LEVEL`), so bungee core and kissfft stay `Release`. |

Check `build.rs` first. Confirm with `CC_ENABLE_DEBUG_OUTPUT=1 cargo build --release -p <crate> -vv` and grep `running:` (`cc` invokes `cc`/`c++`, never `clang`).

| lane | measured glob cost |
| --- | --- |
| `test-release` (17 lanes) | +82% CPU on `-p kithara`; 319/676 units move opt 0 -> 3 (build scripts, proc-macros, build-deps). |
| Apple release | 476 -> 1105 CPU-s (2.32x); linked `__text` +4.9%. |
| `web-size` | +42% CPU; dist 3137 -> 3565 KiB. |

Extra glob effects:

- Rebuilt `-Z build-std` sysroot moves to 3; `build-std-features = ["optimize_for_size"]` (`crates/kithara-ffi/.cargo/config.toml`) still applies.
- TLS natives grow with zero crypto gain. AES, ChaCha20-Poly1305, SHA are hand-written assembly (123 `.S` in `btls-sys`, 98 in `aws-lc-sys`), byte-identical at `-Os`/`-O3`. Growth is C glue: BoringSSL `libcrypto` `__TEXT` +55%.
- `[profile.release.package.<name>]` beats the glob (3 lines); `build-override` does not.
- Check vectorization with `cargo-show-asm`. Overrides set `opt-level`, not `lto` or `panic`.

Status (*tier: hot | manual Cargo.toml census*):

- Third-party crates build at 3, including DSP (`rubato`, `rustfft`, `symphonia*`) marked hot in `[profile.dev.package.*]`.
- `kithara-dsp` at 3: 206 Criterion benches 1.54x faster (geomean, Mac). Apple CPU 835 -> 829 s (noise); `__text` 2142868 -> 2142076 B. `web-size` 4207 -> 4201 KiB; `test-release` unchanged (all at 3). Generic kernels inherit caller opt-level.
- `kithara-warp` at 3: varispeed kernel 225-263 -> 192-211 ns/frame above unity, 31-33 -> 22-23 ns below (Linux x86-64 release, 48 kHz stereo). Cost: +21 KiB `libkithara_ffi.so` `.text` (+0.17%); otherwise window/tap code outlines scalar.
- `kithara-audio`, `-decode`, `-resampler` stay `"z"`; moving them needs measurement.

**wasm ships scalar** - no wasm lane enables `+simd128`; trunk `wasm-opt` omits `--enable-simd`.

```toml
# bad: wasm32 rustflags = +atomics,+bulk-memory,+mutable-globals   (no SIMD)
# good
rustflags = ["-C", "target-feature=+atomics,+bulk-memory,+mutable-globals,+simd128"]
```

Add `--enable-simd` to `wasm-opt`. Needs opt-3 above; opt-z defeats autovectorization.
*tier: hot | manual config census | present (`.cargo/config.toml` + `kithara-ffi` `index.html`)*

**Benchmarking a binary nobody ships** - pin bench opt-level, LTO, and cgu to release. Inspect compiler commands to qualify results.

```toml
# good: pin the bench profile to the shipping knobs, then assert it in CI
[profile.bench]
opt-level = "z"   # match release
lto = "fat"
codegen-units = 1
debug-assertions = false
overflow-checks = false
```

At opt-3, `tests/benches/perf_audit.rs` misses the opt-z vectorization loss.
*tier: n/a | manual Cargo.toml/cmd census | bench matches release*

**Distributed `target-cpu=native`** - never on shipped binaries; pin a deploy-target floor.

```toml
# bad: -C target-cpu=native   -> SIGILL on older CPUs in the field
# good: -C target-cpu=apple-a14   (matches the iOS deployment floor)
```

Kithara ships none. `x86_64` is desktop-macOS only; use AVX2/FMA runtime dispatch (`multiversion`/`pulp`) at kernel entry, not global `target-cpu`. Covers O9 + O10.
*tier: hot | manual | preventive*

| item | rule / status | tier | detector | state |
| --- | --- | --- | --- | --- |
| fat-LTO + cgu=1 | Release pins `lto="fat"`, `codegen-units=1` (no thin-vs-fat A/B). Measure on perf suite; keep thin unless fat wins; reserve fat+cgu1 for tagged releases. | n/a | manual | unmeasured |
| `build-std-features` | iOS/wasm use `[unstable]` in `.cargo/config.toml` and `crates/kithara-ffi/.cargo/config.toml` with `build-std-features = ["optimize_for_size"]` (no backtrace). Use `-Cpanic=immediate-abort` per lane (wasm rustflags; `xtask apple`); `panic_immediate_abort` is gone from std. | cold | manual | enforced |
| Cross-crate LTO | Release/wasm-release set `lto="fat"`, but Cargo skips LTO when emitting rlib. `kithara-ffi` (`crate-type = ["lib", "staticlib", "cdylib"]`) lacked LTO until `xtask apple` relinked `staticlib`-only slices. `ar t` must show a few objects, not one per crate. | hot | `ar t` | enforced |
| Nightly `std::simd`/dead SIMD | No `feature(portable_simd)`, `faster`, `packed_simd`. Use stable `wide` (NEON + simd128 + SSE/AVX) if explicit SIMD is added. | hot | manual | preventive |
| FFI panic strategy | Release `panic="abort"`, apple `panic_immediate_abort`, `unwrap_used=deny`. Do not rely on uniffi `catch_unwind`. Covers O6 + O11. | cold | manual | enforced |
| Untuned release | `[profile.release]` is tuned (fat-LTO, cgu=1, `panic="abort"`, `strip="symbols"`, opt-z), leaning hard to size. | n/a | manual | enforced |
| Unstripped symbols | Release sets `strip="symbols"`, `debug=false`; apple strips slices. Archive dSYM separately for symbolication. | n/a | manual | enforced |
| PGO/BOLT | Absent. Feed `cargo-pgo` real HLS/decode workloads, not unit tests. BOLT is ELF-only (not Mach-O iOS/macOS). | n/a | manual | preventive |
