<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-test-macros.svg)](https://crates.io/crates/kithara-test-macros)
[![docs.rs](https://docs.rs/kithara-test-macros/badge.svg)](https://docs.rs/kithara-test-macros)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-test-macros

Proc-macro crate giving unified test attributes (`#[kithara::test]`,
`#[kithara::probe]`, `#[kithara::mock]`) for native and wasm test suites. Probe
emission is gated by the `usdt` feature; mock emission is gated by
`cfg(any(test, feature = "mock"))`; flash is gated by the `flash` feature.

The `test` feature enables `test`, `fixture`, and `asset` macros and their
argument parser. It is off by default; production instrumentation remains
available without the test DSL. Test-utils forwards this opt-in through its own
`test` feature.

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

- `#[kithara::test(...)]` - unified async/wasm test attribute (see flags below)
- `#[kithara::fixture]` - rstest-style fixture helper
- `#[kithara::probe(...)]` - USDT probe-point emitter consumed by `kithara-test-utils::probes`
- `#[kithara::mock(...)]` - wraps trait or impl with `unimock` mock generation
- `#[kithara::hang_watchdog(...)]` - wraps test bodies with the hang-detector watchdog
- `#[kithara::measure(...)]` - `hotpath` measurement gated by the caller's `perf` feature
- `#[kithara::flash]` / `#[kithara::flash(true|false)]` - dynamic-flash guard for production functions
- Facade-path `flash` - re-exported by the `kithara` crate
- `#[kithara::rtsan_forbid_blocking]` - mark a function as an RTSan nonblocking entry point
- `#[kithara::rtsan_allow_blocking]` - permit a blocking function inside an RTSan nonblocking context

Derive macros:

- `#[derive(Probe)]` - generate probe glue for an enum
- `#[derive(IntoProbeArg)]` - generate the conversion required to pass a value as a probe argument

### `#[kithara::test]` flags

A bare `#[kithara::test]` is a sync test on native and wasm. Flags combine.
Timeouts use `TestBudget` tiers; duration expressions are compile errors.
Platform, feature-guard, Flash, Loom, Miri, and fixture-future contracts live in
[`#[kithara::test]` flags](../kithara-test-macros/docs/test-attribute.md).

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

A bare `#[kithara::probe]` is a marker probe with cheap auto-fields only.
Parenthesized forms record parameter idents, computed `name = expr` values,
opt-in `caller`, or `probe_return`, up to 6 USDT args. See
[crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-macros) for
the full argument contract.

## Integration

Use the `kithara_test_utils::kithara` re-export in independent consumers and
workspace tests. With test-utils defaults disabled and `test` enabled, plain,
parameterized, fixture, serialized, and current-thread async tests need no
direct Tokio or `serial_test` dependency.

Mock expansion requires test-utils `mock` and direct `unimock` (`0.6`, feature
`std`). Native `multi_thread` tests also require
`kithara-platform/tokio-rt-multi-thread`. Generated wasm wrappers require direct
`wasm-bindgen-test` (`=0.3.70`) and test-utils `subscriber` on `wasm32`;
compiling those wrappers does not establish browser execution.

Hang helpers become no-ops when test-utils `hang` is disabled. The explicit
`timeout(...)` flag works separately from watchdog progress checks;
`hang_timeout_secs(N)` sets the budget of watchdogs entered inside a test. USDT
disabled builds require no DTrace tools. Test-utils empty `client-*` and
`tls-*` compatibility features do not forward HTTP backends or introduce
`kithara-events`.

See the [runtime consumer requirements](../kithara-test-utils/README.md#integration)
for the dependency declarations and independent fixture.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-test-macros) for detailed contracts, invariants, and internals.
