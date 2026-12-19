# Testing kithara

How to run tests and use the test harness. Commands live in
`.config/just/test.just`, lanes in `.config/xtask.toml`, and nextest profiles in
`.config/nextest.toml`.

## Running tests

```sh
just test                                # product suite: all decoders, virtual clock
just test run seek                       # tests matching "seek"
just test run -E 'package(kithara-hls)'  # nextest filter expression
just test run --flash=off                # same suite on real clock
just test run --profile ci               # named nextest profile
just test run --lane=doc                 # doc-tests (outside nextest)
just test all                            # suite + doc-tests
```

A positional argument matches a test-name substring. Filter expressions follow
`-E`. `tests/Cargo.toml` enables Symphonia, Apple, and Android decoders, so one
run tests every backend compiled on the host.

Tooling and harness tests run in separate lanes on every `main` push and nightly:

```sh
just test run --lane=tooling    # kithara-devtools, xtask
just test run --lane=harness    # kithara-test-utils, kithara-test-macros
just test run --lane=fixtures   # fixture library, local server, signal oracles
```

## Virtual clock (`flash`)

Tests default to `flash`, a virtual clock in `kithara-platform`. It replaces
sleeps, timeouts, `Instant::now`, and tokio sync primitives with engine-backed
versions. The engine advances time only when no task can progress.

- **Fast.** Minutes of playback run in milliseconds.
- **Deterministic.** Seek, ABR switch, and underrun order ignores machine load.
- **Catches lost wakeups.** Unseen primitives let virtual time jump to the
  deadline, so the bug fails every run.

Rules:

- Use flash-aware primitives from `kithara-platform` between real threads and
  virtual-time tasks. Plain tokio primitives skip the handoff.
- Mark production async helpers that sleep in virtual time with
  `#[kithara::flash(true)]`.
- `flash` does not fix logic bugs. For time-sensitive changes, run `--flash=off`
  after `--flash=on`, never in parallel.

A test that fails only in the full suite is load-dependent. One that fails
alone is deterministic.

## Test attributes

`kithara-test-macros` re-exports these as `kithara::*`:

- `#[kithara::test]`: sync, async, native, and wasm tests. Options: `tokio`,
  `multi_thread`, `browser`, `timeout(Duration)`, `hang_timeout_secs(N)`. Under
  `flash`, the timeout is virtual.
- `#[kithara::fixture]`, `#[kithara::mock]`, `#[kithara::probe]`: fixtures,
  `unimock` mocks, and USDT probes. Production builds compile them out.
- `#[kithara::hang_watchdog]`: fails a stuck loop with the last progress site.
  Budget order: `hang_timeout_secs(N)`, `KITHARA_HANG_TIMEOUT_SECS`, then the
  default. Set it per test so slow network tests do not trip. Nextest hard
  timeouts catch deadlocks in `Drop` or shutdown.

## Audio fixtures

`kithara-fixture-gen` generates test audio at build time in a
content-addressed cache. Tests receive assets through `#[kithara::fixture]`
parameters and never encode audio directly. Set `KITHARA_FIXTURE_CACHE` before
the build to pick the cache directory.

Catalogue MP3 and FLAC sources come from Zvuk. On a cold cache, GraphQL resolves
FLAC URLs with `KITHARA_DRM_PROD_AUTH_TOKEN` and `KITHARA_DRM_PROD_SP_ZV_TOKEN`.
Downloaded MP4 and unwrapped FLAC files have pinned lengths and SHA-256 digests.
Session-rate 48 kHz variants resample locally from those checked sources.

Real-track HLS playlists and segments come from the Zvuk CDN. Only keyserver
requests use production credentials (`KITHARA_DRM_PROD_KEY`). Plain ladders
derive from the cached encrypted snapshot. Missing credentials leave optional
remote assets unavailable; consumers fail instead of substituting sources. Warm
builds reuse cached entries without network access or credentials.

Synthetic signals, packaged streams, and the five-variant tones ladder build
locally. For cold validation, pick a new empty absolute `KITHARA_FIXTURE_CACHE`.
Do not delete a shared cache. Live network tests stay gated behind their CDN
route and credentials.

## Nextest profiles

- `default`: 120 s slow timeout; hung tests stop without retry.
- `fast`: quick local iteration.
- `ci`: CI settings and JUnit output.
- `stress`: repeated runs (`--stress-count N` or `--stress-duration`).
