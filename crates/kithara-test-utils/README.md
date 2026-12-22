<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-test-utils.svg)](https://crates.io/crates/kithara-test-utils)
[![docs.rs](https://docs.rs/kithara-test-utils/badge.svg)](https://docs.rs/kithara-test-utils)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-test-utils

Cross-crate test-runtime support: `#[kithara::test]` macro re-exports, USDT probe helpers, hang-watchdog, and `unimock` glue. Integration-test fixtures (synthetic servers, builders) live in `kithara-integration-tests`; waveforms live in `kithara-test-fixtures`. Probe and mock emissions are cfg-gated with feature-controlled no-op fallbacks, so production code can depend on it.

## Usage

```rust
use kithara_test_utils::kithara;

#[kithara::test(tokio, timeout(Long))]
async fn smoke() {
    let mut prng = kithara_test_utils::Xorshift64::new(42);
    assert_ne!(prng.next_u64(), 42);
}
```

With `test` enabled, browser suites can install `test::OutputStartupProbe` before creating an output and await `snapshot()` (bounded to 100ms, restores browser hooks even on timeout).

`#[kithara::mock]` generates a `<Trait>Mock` API under `cfg(test)` or the
declaring crate's `mock` feature. A test sets the expected calls on a
`Unimock` and passes it wherever the trait is accepted:

```rust
use kithara_test_utils::{
    kithara,
    mock::{MockFn, Unimock, matching},
};

#[kithara::mock(api = ClockMock)]
pub trait Clock {
    fn now_ms(&self) -> u64;
}

fn elapsed_ms(clock: &impl Clock, started_ms: u64) -> u64 {
    clock.now_ms().saturating_sub(started_ms)
}

fn main() {
    let clock = Unimock::new(ClockMock::now_ms.each_call(matching!()).returns(1_500_u64));
    assert_eq!(elapsed_ms(&clock, 1_000), 500);
}
```

Probe sites are no-ops without `usdt`. On macOS, `usdt` emits DTrace probes; elsewhere it emits records through `tracing`.

`TestBudget` sets wall-time limits for real, Flash, and Miri runs. `timeout(...)` takes `Quick`, `Long`, `Heavy`, or `Network` (with `test` enabled); durations must use one of these names.

| Level | Real clock | Flash | Coverage / RTSan / Android | Miri |
| --- | --- | --- | --- | --- |
| `Quick` | 1 s | 1 s | 10 s floor | 1 min |
| `Long` | 30 s | 1 s | 30 s | 8 min |
| `Heavy` | 90 s | 1 s | 90 s | 8 min |
| `Network` | 600 s | 1 s | 600 s | 8 min |

Flash cannot speed up instrumented CPU work or emulated codecs, so Coverage, RTSan, and Android use real-clock tiers for both clocks. Set `KITHARA_TEST_CLOCK_MEASUREMENT=1` for per-body clock receipts (read at run time on native, build time on Wasm).

Wall budgets accept positive integer seconds from `KITHARA_TEST_FLASH_TIMEOUT_SECS`, `KITHARA_TEST_QUICK_TIMEOUT_SECS`, `KITHARA_TEST_LONG_TIMEOUT_SECS`, `KITHARA_TEST_HEAVY_TIMEOUT_SECS`, and `KITHARA_TEST_NETWORK_TIMEOUT_SECS`. Values are cached before the test body. Invalid and zero values use the defaults. Miri keeps its own limits. Flash scenario-clock limits stay constant. Set `KITHARA_TEST_FLASH_TIMEOUT_SECS=3` in the runner environment before `just test run` to give both the watchdog and nextest a three-second Flash deadline.

## Key Types

| Module | Feature | Role |
| --- | --- | --- |
| `test` | `test` (`subscriber` on `wasm32`) | Test tracing, clock receipts, USDT subscriber helpers |
| `hang` | `hang` (default) | Hang-watchdog primitives; `noop` when off |
| `probe` | `usdt` | USDT runtime helpers; `noop` when off |
| `mock` | `mock` | `unimock` trait-mock glue |
| `rtsan` | always on | RTSan permit helper |
| `kithara_platform` | always on | Re-export for flash control paths |
| `kithara` | always / `test` | Re-exports `kithara-test-macros` (`#[kithara::test]`, `#[kithara::probe]`, `#[kithara::mock]`, `#[kithara::fixture]`, `#[kithara::flash]`, `#[kithara::hang_watchdog]`, `#[kithara::rtsan_allow_blocking]`, `#[kithara::rtsan_forbid_blocking]`, `Probe`) |

## Features

| Feature | Default | Effect |
| --- | --- | --- |
| `test` | yes | Test/fixture/asset macros and helpers; implied by `mock`, `http-server`, `temp-dir` |
| `android` | no | Links Android JNI transport adapter for device tests |
| `flash` | no | Forwards flash virtual time to `kithara-platform` |
| `hang` | yes | Real hang watchdog (no-op when off) |
| `http-server` | no | Local axum HTTP server (native only) |
| `temp-dir` | no | Temporary-directory fixtures |
| `load` | no | Spins one thread per CPU per test (`just test run --load=on`) |
| `no-block` | no | Forwards blocking-call detector to `kithara-platform` |
| `mock` | no | Adds `unimock` and enables `kithara::mock` |
| `subscriber` | no | Enables `setup_tracing` subscriber on `wasm32` (always on native) |
| `usdt` | no | Enables USDT probes: DTrace on macOS, `tracing` elsewhere |
| `client-reqwest`, `client-wreq`, `tls-rustls`, `tls-native` | no | Empty compatibility features; add no HTTP/TLS deps |

Defaults enable `hang` and `test`. With defaults off, instrumentation stays available without `test`. Enable `usdt` only when needed; the `kithara` facade has its own `test` feature.

## Integration

Consumed by workspace `[dev-dependencies]` and independent native/wasm suites.

### Independent consumers

Minimal native consumers need `kithara-test-utils` with defaults off and `test` enabled. Plain, `#[case]`, fixture, `serial`, and current-thread async tests need no direct `serial_test` dependency.

```toml
[dev-dependencies]
kithara-test-utils = { git = "https://github.com/zvuk/kithara", rev = "<tested-commit>", default-features = false, features = ["test"] }
```

Pin all Kithara deps to the same commit. Other capabilities need:

| Capability | Requirements |
| --- | --- |
| Trait mocks | Enable `mock`; add `unimock = { version = "0.6", features = ["std"] }` |
| Native `#[kithara::test(tokio, multi_thread)]` | Add `kithara-platform` with `tokio-rt-multi-thread` |
| Hang watchdog | Enable `hang`; use `#[kithara::hang_watchdog]` |
| Wasm wrappers | Add `wasm-bindgen-test = "=0.3.70"` and enable `subscriber` on `wasm32` |

With `hang` off, hang helpers are no-ops; `timeout(...)` is separate from watchdog checks. `hang_timeout_secs(N)` sets the watchdog budget inside a test. Without `usdt`, no DTrace tooling is needed.

The [standalone tests](../../xtask/tests/fixtures/test_utils.rs) build these modes in a temp workspace (wasm checks compile only). Run `just test test-utils`. To check a published commit, set `KITHARA_TEST_UTILS_REV` and credential-free `KITHARA_TEST_UTILS_GIT_URL`.

### Integration tests live elsewhere

Synthetic HLS servers (`TestHttpServer`, `TestServerHelper`, `HlsFixtureBuilder`, `hls_server` presets, and others) live in `kithara-integration-tests` (`tests/`, `publish = false`) over `kithara-test-fixtures` assets. See `tests/README.md` for suite layout, `test_server`, WASM flow, and fixture builders.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-utils) for detailed contracts, invariants, and internals.
