# Testing kithara

Commands: `.config/just/test.just`. Lanes: `.config/xtask.toml`. Profiles:
`.config/nextest.toml`. Suites/WASM/safety: [tests/README.md](tests/README.md).
Harness rules/primitives/flaky triage:
[docs/guides/test-harness.md](docs/guides/test-harness.md).

## Running tests

```sh
just test                                # product suite, virtual clock
just test run seek                       # substring match
just test run -E 'package(kithara-hls)'  # nextest filter
just test run --flash=off                # real clock
just test run --profile ci               # named profile
just test run --lane=doc                 # doc-tests
just test all                            # suite + doc-tests
```

`tests/Cargo.toml` enables Symphonia, Apple, and Android decoders on host.
Separate lanes run on `main` and nightly:

```sh
just test run --lane=tooling    # kithara-devtools, xtask
just test run --lane=harness    # kithara-test-utils, kithara-test-macros
just test run --lane=fixtures   # fixture lib, server, oracles
```

## Virtual clock (`flash`)

`flash` (`kithara-platform`) replaces sleeps, timeouts, `Instant::now`, and
tokio sync with engine versions. Time advances only when idle. Minutes run in
milliseconds, order ignores load, and missed wakeups jump to deadlines.

- Use `kithara-platform` flash primitives between real threads and
  virtual-time tasks; plain tokio skips handoff.
- Mark async helpers sleeping in virtual time with `#[kithara::flash(true)]`.
- For time-sensitive edits, run `--flash=off` after `--flash=on`, never in
  parallel (`### Axes` in
  [docs/guides/test-harness.md](docs/guides/test-harness.md)).

Full-suite-only failures are load-dependent; solo failures are deterministic.

## Test attributes

`kithara-test-macros` re-exports as `kithara::*`:

- `#[kithara::test]`: sync, async, native, wasm (`tokio`, `multi_thread`,
  `browser`, `timeout(Duration)`, `hang_timeout_secs(N)`).
- `#[kithara::fixture]`, `#[kithara::mock]`, `#[kithara::probe]`: fixtures,
  `unimock` mocks, USDT probes (compiled out in prod).
- `#[kithara::hang_watchdog]`: fails stuck loops with last progress site
  (`hang_timeout_secs(N)`, `KITHARA_HANG_TIMEOUT_SECS`, default). Nextest
  hard timeouts catch `Drop`/shutdown deadlocks.

## Audio fixtures

`kithara-fixture-gen` builds cached audio. Tests take `#[kithara::fixture]`
inputs and never encode directly. Set `KITHARA_FIXTURE_CACHE` before build.

- Cold Zvuk FLAC URLs resolve through GraphQL with
  `KITHARA_DRM_PROD_AUTH_TOKEN` and `KITHARA_DRM_PROD_SP_ZV_TOKEN`. Downloaded
  MP4/FLAC keep pinned lengths and SHA-256 digests; 48 kHz resamples locally.
- Zvuk CDN HLS keys need `KITHARA_DRM_PROD_KEY`. Plain ladders derive from
  encrypted snapshots; missing creds fail instead of substituting. Warm caches
  need no network.
- Synthetic signals and tones ladders build locally. Use a fresh absolute
  `KITHARA_FIXTURE_CACHE` for cold checks; keep shared caches.

## Nextest profiles

- `default`: `num-cpus` threads, 120 s slow timeout.
- `fast`: same timeouts, real clock; the lane owns selection.
- `ci`: CI settings, JUnit, one retry.
- `stress`: uncapped threads (`--stress-count N` / `--stress-duration`).
- Also `android`, `perf`, `rtsan` in `.config/nextest.toml`.
