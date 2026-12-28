# Tests

Maps domain suites to lanes. Commands/flash/fixtures:
[../TESTING.md](../TESTING.md). Harness rules/primitives/flaky triage:
[../docs/guides/test-harness.md](../docs/guides/test-harness.md).

## Usage

```sh
just test
```

## Layout

Suites live in `tests/crates/<domain>/tests/`. Owners: `warp` (tempo, pitch,
rate), `sync` (Host/Player/Queue sync), `play` (playback, mixing, seek), `abr`
(ABR), `platform` (loom).

- `kithara-integration-tests`: `tests/src`, support bins, perf, benches.
- `tests/crates/integration`: cross-component targets, regressions.
- `tests/crates/harness`: fixtures, browser runner, `flash`, timeouts.
- `kithara-beat-wire-tests` (`tests/crates/beat-wire`): isolated precision
  probe for `kithara-beat` (`dsp`, `nn`, `grid` bench).
- `tests/fuzz`: [fuzz/README.md](fuzz/README.md).
- `test_server` serves `/assets/*`, `/signal/*`, `/stream/*`.
  `wasm_test_runner` (`tests/wasm-runner`) drives WebDriver (`webdriver.json`).

## Suite-to-lane map

Hidden `required-features` targets run with `just test run --lane=<name>`
(`[test.lanes.*]` in `.config/xtask.toml`). Features in parentheses.

| Suite | Built by |
| --- | --- |
| `suite_light`, `suite_heavy`, `suite_stress` | `just test` |
| `suite_perf`, `memory_rss` (`perf`) | `just perf` |
| `suite_harness` in `harness` (`harness`) | lane `fixtures` |
| `broadcast` (`broadcast`) | lane `broadcast` |
| `e2e` in `play` (`e2e`) | lane `e2e` (device) |
| `network` in `play`, `queue` (`network`) | lane `network` (`KITHARA_DRM_PROD_*`) |
| `network_manual` (`network-manual`) | lane `network-manual` (no CI) |
| `suite_integration_regressions` | own lane (expected fails) |
| selenium (`selenium`) | lane `selenium-firefox` |
| `loom` in `platform` | lane `loom` (`just test` builds only) |

`default-filter` (`.config/nextest.toml`) skips `kithara-ui`, `kithara-app`
GUI, lib tests, and `flash` bins (`just test ui` and lane `harness`).

## Attributes, fixtures, and WASM

- `#[kithara::test]`: `browser`/`wasm` (native + browser); `native`/`tokio`/`selenium`
  (native-only). Modifiers: `serial`, `multi_thread`, `timeout(...)` (+3 s).
  `selenium` implies `#[ignore]`.
- Native fixtures use `TestServerHelper::create_hls`, `HlsFixtureBuilder`,
  `hls_server` (`CreatedHls`). WASM uses `http://127.0.0.1:3444`
  (`TEST_SERVER_URL`, `POST /token`). Types: `tests/src/fixture_protocol.rs`.
- `just test wasm [chrome|firefox|safari] [all|webcodecs]`. Lib tests opt in
  with `[package.metadata.kithara.wasm-lib-tests]` (`default-features`,
  `features`). Only `suite_heavy` builds for `wasm32`; `webcodecs` is
  Chromium-only. `OfflineWorker` runs `OfflinePlayer` in a Web Worker.
- Selenium (`tests/crates/ffi-web/tests/selenium.rs`):
  `KITHARA_SELENIUM_PAGE_URL`, `KITHARA_SELENIUM_WEBDRIVER_URL`.

## Perf, adding tests, and audio safety

- Perf tests are `#[ignore]` (`required-features = ["perf"]`). Benches (`tests/benches`) build under
  `just perf bench`. Register new modules in suite roots (`suite_*.rs`).
- `just test` runs `no_sync_passthrough` and `no_sync_real_media`
  (`CochleaReport`: decode errors, event loss, underruns, silence, clipping,
  non-finite PCM).
- macOS CoreAudio gates: `just quality lab run audio-callback-tails`,
  `just test rtsan-callback-tail`,
  `just _xtask perf callback-tail controls|callback_tail_verdict_controls`,
  `just test audio-artifacts /absolute/output`. Other surfaces stay
  unqualified.

## Troubleshooting

- WASM connect error: port 3444 busy or host `test_server` missing.
- Encode timeout: cold fixture cache; rerun to warm.

## Music phase

```sh
just test run -p kithara-integration-tests --lib -E 'test(real_music_phase)'
```

Kick/Backbeat controls use 44.1/48 kHz and +20 ms twins.
KITHARA_QUEUE_PHASE_NOTES maps names to provenance, profile and attacks
[source frame, Host beat]. Set KITHARA_AUDIO_ARTIFACT_DIR for this run.

Require 4 shared hits per 4 bars. Absolute p95 limits are 7.5 ms per side
and 15 ms mutual. Licensed/Pop listening not run.
