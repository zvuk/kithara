<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-test-macros.svg)](https://crates.io/crates/kithara-test-macros)
[![docs.rs](https://docs.rs/kithara-test-macros/badge.svg)](https://docs.rs/kithara-test-macros)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-test-macros

Proc-macro crate providing unified test attributes (`#[kithara::test]`,
`#[kithara::probe]`, `#[kithara::mock]`) for native and wasm test suites. Probe
emission is gated by the `usdt` feature; mock emission is gated by
`cfg(any(test, feature = "mock"))`; flash is gated by the `flash` feature.

The `test` feature enables `test`, `fixture` and `asset` macros and their
argument parser. It is off by default; production instrumentation remains
available without the test DSL.
Test-utils forwards this opt-in through its own `test` feature.

## Usage

```rust
use kithara_test_utils::{
    kithara,
    temp_dir::{TestTempDir, temp_dir},
};

#[kithara::fixture]
fn playlist() -> &'static str {
    "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-ENDLIST\n"
}

#[kithara::test(timeout(Quick))]
#[case::master("master.m3u8")]
#[case::variant("variant_0.m3u8")]
fn writes_playlist_into_the_harness_dir(
    #[case] name: &str,
    temp_dir: TestTempDir,
    playlist: &'static str,
) {
    let path = temp_dir.write(name, playlist.as_bytes());
    assert!(path.starts_with(temp_dir.path()));
    assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), Some(playlist));
}
```

## Key Types

Attribute macros:

- `#[kithara::test(...)]` — unified async/wasm test attribute (see flags below)
- `#[kithara::fixture]` — rstest-style fixture helper
- `#[kithara::probe(...)]` — USDT probe-point emitter consumed by `kithara-test-utils::probes`
- `#[kithara::mock(...)]` — wraps trait or impl with `unimock` mock generation
- `#[kithara::hang_watchdog(...)]` — wraps test bodies with the hang-detector watchdog
- `#[kithara::measure(...)]` — `hotpath` measurement gated by the caller's `perf` feature
- `#[kithara::flash]` / `#[kithara::flash(true|false)]` — dynamic-flash guard for production functions
- `#[kithara::facade_flash]` — facade-path variant of `flash`, re-exported by the `kithara` crate
- `#[kithara::rtsan_forbid_blocking]` — mark a function as an RTSan nonblocking entry point
- `#[kithara::rtsan_allow_blocking]` — permit a blocking function inside an RTSan nonblocking context

Derive macros:

- `#[derive(Probe)]` — generate probe glue for an enum
- `#[derive(IntoProbeArg)]` — generate the conversion required to pass a value as a probe argument

### `#[kithara::test]` flags

A bare `#[kithara::test]` is a sync test on native + wasm; flags can be combined
(e.g. `#[kithara::test(native, tokio, timeout(Long))]`). Flags
include `tokio`, `wasm`, `native`, `browser`, `timeout(...)`,
`hang_timeout_secs(N)`,
`tracing(...)`, `soft_fail(...)`, `serial`, `multi_thread`, `selenium`, and
`loom`, and `flash(true|false)`. `loom` is a synchronous, unit-returning,
opt-in model marker run by `just test run --loom=on`; ordinary test lanes execute it once
without Loom exploration. Supports `#[case]` / `#[case::name]` parameterization and
fixture injection. The `miri` flag opts a test into the interpreter lane;
unmarked tests still compile under Miri and are reported ignored. Native execution
is unchanged. `#[future]` injects an unpolled async fixture;
`#[future(awt)]` awaits the fixture before the test body and retains its value
until test teardown. See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-macros) for per-flag semantics and the
Flash/Loom debugging rules.

`timeout(...)` accepts only `Quick`, `Long`, `Heavy`, or `Network`. Duration
expressions are rejected. The tier names the real-clock allowance; under Flash
every tier is one second.

`#[kithara::test]` and `#[kithara::test(platform = default)]` use the shared
`DEFAULT_TEST_PLATFORMS` selection in `kithara-test-args`. Its initial empty
selection preserves ordinary portable tests without an OS requirement or a
platform prefix. A case that explicitly names `default` resets the function's
selection; an omitted case selection inherits the function's selection.
In `[default, android]`, default is restricted to targets not matched by the
explicit entries, so each input is still emitted once per target.

`feature = "flash"` requires a Cargo feature for the whole test;
`#[case(feature = "name", values)]` adds a case requirement. Both guards must
hold. `android(feature = "client-host")` qualifies only that platform entry,
so `[default, android(feature = "client-host")]` retains default when the
Android feature is off. Feature guards are independent of runtime `flash(...)`.
The macro import must remain available when the guarded feature is off.

`platform = all` declares a shared contract for every platform lane and emits
each case once on the current target. `platform = [linux, android]` declares
target-specific variants from the same cases. `platform = not(android)` excludes
Android. A case may override the function's selection with its own leading
`platform = ...` argument. Positive selections use `platform_<name>_` test names;
`all` uses `platform_all_`, and exclusions use `platform_not_<name>_`.

```rust
use kithara_test_utils::kithara;

#[kithara::test(tokio, platform = all)]
#[case::short(16)]
#[case::regular(1000)]
async fn default_decoder_reads(#[case] frames: usize) {
    assert!(frames > 0);
}
```

### `#[kithara::probe(...)]` arguments

A bare `#[kithara::probe]` is a marker probe (cheap auto-fields only); parenthesized forms record parameter idents, computed `name = expr` values, an opt-in `caller`, or `probe_return`, up to the 6-arg USDT ceiling. See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-macros) for the full argument contract.

## Integration

Use the `kithara_test_utils::kithara` re-export in independent consumers as well as
workspace tests. With test-utils defaults disabled and `test` enabled, plain, parameterized,
fixture, serialized, and current-thread async tests need no direct Tokio or
`serial_test` dependency.

Mock expansion requires test-utils `mock` and direct `unimock` (`0.6`, feature
`std`). Native `multi_thread` tests additionally require
`kithara-platform/tokio-rt-multi-thread`. Generated wasm wrappers require direct
`wasm-bindgen-test` (`=0.3.70`) and test-utils `subscriber` on `wasm32`; compiling
those wrappers does not establish browser execution.

Hang helpers become no-ops when test-utils `hang` is disabled. The explicit
`timeout(...)` accepts only a `TestBudget` tier name: `Quick`, `Long`, `Heavy`
or `Network`. Duration expressions, aliases and qualified paths are
compile errors. `Network` is only for tests against a live network or run by
hand. Tests default to `Quick`. The body timeout
works separately from watchdog progress checks;
`hang_timeout_secs(N)` sets the budget of watchdogs entered inside a test. USDT
disabled builds require no DTrace tools. Test-utils' empty `client-*` and `tls-*`
compatibility features do not forward HTTP backends or introduce `kithara-events`.

See the [runtime consumer requirements](../kithara-test-utils/README.md#independent-consumers)
for the dependency declarations and independent fixture.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-macros) for detailed contracts, invariants, and internals.

Native async tests own their runtime through shutdown. Already-started blocking
work finishes before the outcome returns, including panic and timeout paths.
The external hard watchdog remains armed while shutdown joins that work; a
blocked shutdown aborts the test process. Shutdown time remains inside the
resolved deadline, so a delayed join cannot turn a missed budget into a pass.
