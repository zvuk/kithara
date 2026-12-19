# Tests

Domain suites live in `tests/crates/<domain>/tests/` beside each `Cargo.toml`.
Suite roots select focused modules; subdirectories group scenarios.

The contract under test picks the package. `warp` owns tempo, pitch, and rate.
`sync` owns Host, Player, and Queue sync. `play` owns playback, mixing, seek,
and lifecycle. The test driver does not change ownership.

`kithara-integration-tests` owns shared helpers in `tests/src`, support
binaries, perf scenarios, and benches. `tests/crates/integration` holds only
cross-component targets (multi-instance, phase continuity, thread budgets,
regressions). `tests/crates/harness` owns fixture, browser-runner, blocking,
`flash`, and timeout tests. `abr` owns ABR contracts, `platform` owns loom
models, and `tests/fuzz` owns fuzz targets.

`test_server` serves `/assets/*`, `/signal/*`, and `/stream/*`.
`wasm_test_runner` (`tests/wasm-runner`) is the `wasm32` runner in
`.cargo/config.toml`. It starts `test_server`, builds bindings, and drives a
headless browser over WebDriver using `webdriver.json`. Its `protocol` test runs
`tests/wasm-runner-fixture` binaries in browser lanes.

Harness rules live in `AGENTS.md` and `docs/guides/test-harness.md`. This file
maps suites to lanes.

## Usage

```sh
just test
just test run --lane=core
just test wasm chrome
```

## Which suite runs where

Targets behind `required-features` are hidden from `just test` and
`just test run <filter>`. Use `just test run --lane=<name>` from
`[test.lanes.*]` in `.config/xtask.toml`. Gating features are in parentheses.

| Suite | Built by |
|---|---|
| `suite_light`, `suite_heavy`, `suite_stress` | `just test` |
| `suite_perf`, `memory_rss` (`perf`) | `just perf` (two `[[test]]` targets) |
| `suite_harness` in `harness` (`harness`) | lane `fixtures` |
| `broadcast` (`broadcast`) | lane `broadcast` |
| `e2e` in `play` (`e2e`) | lane `e2e` (needs output device) |
| `network` in `play`, `queue` (`network`) | lane `network` (`KITHARA_DRM_PROD_*`; manual CI `live:network`) |
| `network_manual` in `play`, `queue` (`network-manual`) | lane `network-manual` (corp DNS + device; no CI) |
| `suite_integration_regressions` | own lane (some tests fail on purpose) |
| selenium (`selenium`) | lane `selenium-firefox` |
| `loom` in `platform` | lane `loom` (`just test` builds only) |

`default-filter` in `.config/nextest.toml` also excludes `kithara-ui`,
`kithara-app` GUI tests, this crate's lib tests, and `flash` binaries.
`just test ui` and lane `harness` own them.

## Where a test runs: `#[kithara::test]`

`browser` and `wasm` run native and in browsers. `native`, `tokio`, and
`selenium` are native-only. Modifiers: `serial`, `multi_thread`, `timeout(...)`.
`selenium` implies native, `tokio`, `serial`, and `multi_thread` and sets
`#[ignore]`.

`timeout(...)` aborts at budget+3s. The 120s default slow-timeout only backs up
tests with no budget.

## Fixtures

Native tests use in-process URLs from `TestServerHelper::create_hls` and
`HlsFixtureBuilder`. `hls_server` holds shared presets (test-pattern, AES-128,
ABR, mixed-codec ladders). `CreatedHls` gives typed URLs and byte oracles. WASM
uses `http://127.0.0.1:3444` (`TEST_SERVER_URL` overrides). Complex `/signal`
and `/stream` specs register through `POST /token` behind returned `Url` values.

`tests/src/fixture_protocol.rs` owns synthetic-HLS types (`DataMode`,
`InitMode`, `DelayRule`, `EncryptionRequest`) and byte oracles.
`kithara-test-fixtures` builds audio inputs and `/signal/*` assets with
`kithara-encode` and FFmpeg. `#[kithara::fixture]` injects them. Set
`KITHARA_FIXTURE_CACHE` to pick the cache directory.

## WASM

`just test wasm [chrome|firefox|safari] [all|webcodecs]`. `just platform wasm`
skips tests.

- Opt lib tests into all `just test wasm` runs with
  `[package.metadata.kithara.wasm-lib-tests]`. Both `default-features` and
  `features` are required; missing either stops the recipe.
- The recipe builds host `test_server` first because the runner expects it
  beside itself.
- Only `suite_heavy` builds for `wasm32`, covering `kithara_ffi_web` and
  `kithara_play::offline_browser`.
- `tests/src/offline` builds on native and wasm; only `app.rs` is native-only.
- `OfflineWorker` owns `OfflinePlayer` in a Web Worker because
  `Platform::offline` rejects a main-thread Host. Open resources inside
  commands.
- `webcodecs` belongs to `kithara-decode` and is Chromium-only.

### Selenium

`tests/crates/ffi-web/tests/selenium.rs` drives a real page with thirtyfour. It
is auto-ignored. `KITHARA_SELENIUM_PAGE_URL` and `KITHARA_SELENIUM_WEBDRIVER_URL`
attach to running instances.

## Perf and benches

Perf tests are `#[ignore]`d. Criterion benches in `tests/benches` set
`harness = false`. Only `just perf bench` compiles them in default mode, so
signature changes break them silently.

Fuzzing: `fuzz/README.md`.

## Adding a test

- List the module in its suite root (`tests/crates/integration/tests/suite_*.rs`,
  `tests/perf/suite_perf.rs`). Unlisted files never compile. Perf files need
  `#![cfg(feature = "perf")]` and `required-features = ["perf"]`.
- Pick the suite and `#[kithara::test]` flags from the contract, not
  convenience.
- Test the owner boundary. Do not hide production bugs in fixtures.

## No-SYNC audio safety

`just test` runs two no-SYNC playback guards. `no_sync_passthrough` tests unity
time-stretch under shared-worker load. `no_sync_real_media` tests MP3 and local
HLS at 44.1/48 kHz with 1/2/4 decks. Both check `CochleaReport` for decode
errors, event loss, underruns, silence, clipping, and non-finite PCM. Hot-path
budget tests are opt-in.

Physical callback headroom on macOS CoreAudio is gated with USDT/DTrace:

- `just quality lab run audio-callback-tails`: keeps every run ledger and fails
  on headroom loss or missing DTrace.
- `just test rtsan-callback-tail`: runs macOS USDT RTSan controls for
  `F32Output` and `ConvertedOutput`, then repeats positive cases under `dtrace`
  with exact begin/end counts.
- `just _xtask perf callback-tail controls` / `callback_tail_verdict_controls`:
  deterministic collector and verdict controls.

Scope: native callback-tail admission covers only macOS CoreAudio with DTrace.
Other platforms, WASM, offline, and paced-null stay unqualified. Hardware xrun
counters stay `unavailable` without a platform counter.

`just test audio-artifacts /absolute/output` saves float WAV and JSON manifests
for the no-SYNC scenes.

## Nextest profiles

`.config/nextest.toml`: `default` (all threads, 120s), `fast` (skips
`suite_heavy`), `stress` (uncapped threads; failure bodies go to JUnit), `ci`
(one retry), `android`, `perf`, `rtsan`.

`default-filter` and `runner.nextest.filter` intersect with `-E`. Every lane
inherits `default-filter`; lanes for excluded targets set
`runner.nextest.ignore_default_filter`.

## Troubleshooting

- WASM cannot connect: port 3444 is busy, or host `test_server` is missing.
- Encode timeouts: cold fixture cache; rerun to warm it.
