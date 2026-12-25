# Dispatch and build

*Tier legend and index: [performance.md](../performance.md).*

## Dispatch and compile-time

- **Virtual dispatch:** Hoist `dyn` and `Box<dyn>` calls to block or track granularity so inner loops inline and vectorize. Use `enum` + `match` for closed sets. Keep `dyn` only for runtime backends (`Box<dyn Decoder>`, `Box<dyn StretchBackend>`). *hot | manual | present*
- **Monomorphization bloat:** Delegate from a thin generic shell to one `#[inline(never)]` non-generic core when `cargo llvm-lines` or `cargo bloat --release` proves iOS size impact. *hot | manual | preventive*
- **Repeated static init:** Cache registries and tables once with `OnceLock` (symphonia `CODEC_REGISTRY`). Do not rebuild on hot paths. *hot | manual | present*
- **Unnecessary boxed returns:** Return `impl Trait` for one concrete type. Keep `Box<dyn T>` only for runtime-selected trait objects (`build_backend`, `create_decoder`). *hot | `just lint audit-clippy` (`unnecessary_box_returns`) | clean*

## Build, codegen, and LTO

Workspace release uses `opt-level = "z"`, which disables autovectorization and lowers inline thresholds.
`[profile.release.package."*"]` sets `opt-level = 3` for third-party crates; workspace crates stay `"z"` unless overridden.
Overrides reach build script `OPT_LEVEL`; only scripts reading `OPT_LEVEL` forward it to C++.

| Crate | Build | Override effect |
| --- | --- | --- |
| `signalsmith-stretch`, `fdk-aac-sys`, `zstd-sys` | `cc` | C/C++ gets `OPT_LEVEL`; `fdk-aac-sys` moves 171 files `-Oz` to `-O3` (`aacdecoder.cpp`). |
| `btls-sys`, `aws-lc-sys` | `cmake` | `CMAKE_BUILD_TYPE`: `MinSizeRel` (`-Os -DNDEBUG`) to `Release` (`-O3 -DNDEBUG`). |
| `bungee-sys` | `cmake` + `cpp_build` | Rust and wrapper only; `build.rs` reads `PROFILE`, so core and kissfft stay `Release`. |

Confirm commands with `CC_ENABLE_DEBUG_OUTPUT=1 cargo build --release -p <crate> -vv` and grep `running:`.
Inspect vectorization with `cargo-show-asm`. Overrides set `opt-level`, not `lto` or `panic`.

| Lane | Measured glob cost |
| --- | --- |
| `test-release` (17 lanes) | +82% CPU on `-p kithara`; 319/676 units move opt 0 to 3. |
| Apple release | 476 to 1105 CPU-s (2.32x); linked `__text` +4.9%. |
| `web-size` | +42% CPU; dist 3137 to 3565 KiB. |

- Rebuilt `-Z build-std` sysroot moves to 3; `build-std-features = ["optimize_for_size"]` (`crates/kithara-ffi/.cargo/config.toml`) still applies.
- TLS natives grow in C glue only (BoringSSL `libcrypto` `__TEXT` +55%); AES, ChaCha20-Poly1305, and SHA use assembly (123 `.S` in `btls-sys`, 98 in `aws-lc-sys`).
- `[profile.release.package.<name>]` beats the glob; `build-override` does not.
- **Crate status:** Third-party DSP (`rubato`, `rustfft`, `symphonia*`) builds at 3. `kithara-dsp` at 3: 206 benches 1.54x faster (Mac), Apple CPU 835 to 829 s, `__text` 2142868 to 2142076 B, `web-size` 4207 to 4201 KiB. `kithara-warp` at 3: 225-263 to 192-211 ns/frame above unity, 31-33 to 22-23 ns below (Linux x86-64, 48 kHz stereo), +21 KiB `.text` (+0.17%). `kithara-audio`, `kithara-decode`, and `kithara-resampler` stay `"z"`.
- **Wasm SIMD:** Enable `+simd128` in `rustflags` (`.cargo/config.toml`) and `--enable-simd` in `wasm-opt` (`kithara-ffi` `index.html`). Autovectorization also needs opt-3. *hot | manual | present*
- **Bench profile:** Pin `[profile.bench]` to release knobs (`opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `debug-assertions = false`, `overflow-checks = false`). At opt-3, `tests/benches/perf_audit.rs` hides `"z"` losses. *manual | matches release*
- **Target CPU:** Never ship `target-cpu=native`. Pin a deployment floor (`apple-a14` for iOS) and use runtime dispatch (`multiversion`/`pulp`) for desktop-macOS `x86_64` AVX2/FMA (O9, O10). *hot | manual | preventive*

| Item | Rule and status | Tier | Detector | State |
| --- | --- | --- | --- | --- |
| fat-LTO + cgu=1 | Release pins `lto = "fat"`, `codegen-units = 1`. Run thin-vs-fat A/B before changing defaults. | n/a | manual | unmeasured |
| `build-std-features` | iOS and wasm set `build-std-features = ["optimize_for_size"]` and `-Cpanic=immediate-abort` per lane (`panic_immediate_abort` is gone from std). | cold | manual | enforced |
| Cross-crate LTO | Cargo skips LTO for rlib. `xtask apple` relinks `staticlib`-only slices; `ar t` must show few objects. | hot | `ar t` | enforced |
| SIMD crates | Do not use `feature(portable_simd)`, `faster`, or `packed_simd`. Use stable `wide` if explicit SIMD is added. | hot | manual | preventive |
| FFI panic | Release uses `panic = "abort"`, Apple uses `panic_immediate_abort`, and `unwrap_used` is deny. Do not rely on `uniffi` `catch_unwind` (O6, O11). | cold | manual | enforced |
| Release tuning | `[profile.release]` pins fat-LTO, cgu=1, `panic = "abort"`, `strip = "symbols"`, `debug = false`, opt-z. Archive dSYM separately. | n/a | manual | enforced |
| PGO and BOLT | Absent. Feed `cargo-pgo` real HLS/decode workloads. BOLT is ELF-only (not Mach-O). | n/a | manual | preventive |
