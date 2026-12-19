# Test Harness

Use when adding or debugging tests, changing test utilities, or explaining validation scope.

README examples opt in with `sh,doctest` or `bash,doctest` (<= 3 leading spaces; indented blocks stay literal). Runner runs from workspace root under lane env, keeping exit code and README identity. Examples must be bounded and write to temp dirs; Rust examples stay on rustdoc. Doc lanes accept `-p`/`--package`, `--workspace`, `--exclude`, and `--profile` (lane profile wins); package flags and `--workspace` are alternatives, and other filters reject before running.

## Acceptance

- `just test` (args with `just test run <args>`).
- `just test ui`: unit/integration, GPU renderer, and host-parity captures. Excluded from general workspace lane (CI runs separately). Uses wall-clock for window/graphics contracts; virtual clock stays in general lanes.
- Raw `cargo test` / `cargo nextest` is a scoped probe, not a final claim. Name package, filter, lane, and why it suffices.

### Exact scoped selection

`just test run --narrow='<filterset>' --expected-tests expected.tsv` runs exact tests. Each UTF-8 TSV line is `<ascii-binary-id>\t<full-test-name>`. Empty, duplicate, or malformed lines reject before build. Harness checks exact identity-set equality against the resolved lane, listing missing and unexpected tests before running. Supports one Nextest lane with default non-ignored selection (no `--draft`, rerun, or nondefault ignored). Build follows Cargo selection; run reuses artifacts.

### Platform-declared tests

`#[kithara::test(platform = apple)]` declares a platform. Cases inherit it or override before values (`#[case(platform = ios, 1)]`, `#[case::simulator(platform = ios, 1)]`). `apple` compiles on macOS/iOS; `ios`, `android`, `linux`, `windows` compile on the named OS only. Macro prefixes emitted names with `platform_<name>_`. `just test run --platform=<name>` intersects that prefix with lane, `--narrow`, and `--draft` (`[test.platforms]` in `.config/xtask.toml`). Mac review CI uses `--lane=apple --platform=apple`.

### Clock evidence in performance runs

`just perf suite matrix` saves clock receipts in per-run JUnit. `just perf suite slow` reports count and max wall time per clock mode, plus max elapsed in `slow.json`. Ambiguous/missing receipts report unmeasured. `slow --check` covers the full declared selection.

### Package-split census

Dump nextest JSON at base and candidate (same packages, features, target, profile; include ignored, disable default filter):

```sh
cargo nextest list --ignore-default-filter --run-ignored=all --message-format=json > before.json
```

Compare with `just test census --before before.json --after after.json --renames renames.toml`. Rename maps binary IDs only (omit unchanged):

```toml
[binaries]
"old-package::suite" = ["new-core::suite", "new-domain::suite"]
```

Rejects lost/added/duplicate identities, changed ignored flags, filtered inventories, and bad renames. Record revisions and commands; reads outputs without building.

### Axes

- `flash` defaults ON. Reserve `flash(false)` for real wall-clock, OS signals/subprocesses, hardware/GPU windows, live network, or testing Flash itself (document why).
- Never turn raw `#[test]` calling `block_on(...)` into `#[kithara::test(native)]`: `participate_sync` deadlocks virtual timers. Use `#[kithara::test(tokio, native)] async fn` + `spawn_on` (`arch.no-raw-test-block-on` rejects this).
- `no-block` defaults OFF (`--no-block=on` enables poll-blocking detector). Detector tests gate behind `no-block`.
- `load` defaults OFF (`--load=on` spins one thread per CPU beside each `#[kithara::test]`). Works with either clock.
- `just ci gate` keeps two lanes: flash ON + no-block ON, and flash OFF.

## Regression Tests

- Fail on broken surface; pass after fix. Assert preconditions so the fixed path is load-bearing.
- Check relevant runtime surface for flash-sensitive changes (state why if `flash=off`). `flash(false)` follows `### Axes`.
- Loom models: `just test run --loom=on` (add `--flash=on` only when Flash virtual time is modeled).

## Flaky Tests

Judge flakes from stress evidence, never code reading or local repeat loops.

1. Read newest `stress-evidence-*` artifact (mode rates, clusters, failing-only flight events). Check revision; request focused run if missing. Daily Dispatch emits none.
1. Reproduce one test, not sweep: Stress with `filter`, `mode` = `reproduction-load-flash-on reproduction-load-flash-off`, `count` 100-200 (`just ci stress --filter ... --mode ...`).
1. Read failing-only flight events, hang dumps, wait graph. If thin, widen `tracing(...)` on a disposable branch and repeat step 2.
1. Write deterministic regression test (server gates, fixture delays, forced ordering) failing without load. Load finds races; it proves none.
1. Fix owner. Test passes; step 2 at same count shows zero failures. Never weaken assertions or budgets.

`just test run --load=on -E 'test(<name>)'` is a local look, not a verdict.

## Harness Shape

Use canonical primitives before writing local helpers; extend the owner if a knob is missing.

| Task | Primitive | Owner |
| --- | --- | --- |
| Local HTTP server (`axum::Router`) | `TestHttpServer::new(router)`, `.url(path)` (`http-server`) | `kithara-test-utils` |
| HLS stream from spec | `TestServerHelper`, `HlsFixtureBuilder` | `tests/src` |
| Offline player/host render | `OfflinePlayer`, `OfflineHostHarness` | `tests/src::offline` |
| Disk-backed queue | `DiskQueue` | `tests/src::offline` |
| Wait on predicate | `wait_until` | `kithara-test-utils` |
| Playback/events/loader waits | `waits::*`, `render_until_position` | `tests/src::waits` |
| Temp dir/path | `temp_dir`, `temp_path`, `TestTempDir` (`temp-dir`) | `kithara-test-utils` |
| Cancel token | `cancel_token`, `cancel_token_cancelled` | `kithara-test-utils` |
| Pacing | `pace` | `kithara-test-utils` |
| Seeded RNG | `Xorshift64` | `kithara-test-utils` |
| Log capture | `#[kithara::test(tracing("<filter>"))]` | `kithara-test-macros` |
| Buffer pools | `bufpool::{pools, pools_with_budget, TestPools}` | `kithara-test-utils` |
| Signal metrics | `signal::{rms, peak, goertzel_magnitude, ...}` | `kithara-test-fixtures` |
| Continuity oracles | `phase_continuity`, `output_continuity` | `tests/src` |

`arch.tests-use-shared-primitives` (test dirs/files) and `arch.test-modules-use-shared-primitives` (`#[cfg(test)]` under `src`) reject raw `TcpListener::bind("127.0.0.1:0")`, direct `tracing_subscriber` setup, and duplicate primitive names.

- No hard-coded ports or random global paths. Wait on observable conditions/events/bounded predicates (no arbitrary sleeps unless real-time). Mark live-network, device, or OS-surface tests by lane/attributes.

## Test Fixtures

- Tier 1 (default, typed Rust): `#[case]`, `const` tables, or `.rs` modules. No ad-hoc `.json`/`.csv`, `serde` parsing, or hand-rolled parsers. Put generator/versions in a doc comment beside `const` data.
- Tier 2 (`kithara-test-fixtures` / `kithara-fixture-gen`): PCM, WAV, FLAC, MP3, HLS, FFmpeg/FFprobe references through `KITHARA_FIXTURE_CACHE`. No raw media blobs in crate-local `tests/fixtures/`.
- Tier 3 (narrow exception, `tests/fixtures/`): exact raw text or wire syntax only (`libtest` `.txt`, `.toml` CI configs, `xcresult-tests.json`). No `.csv`, no split logical fixtures, no unreferenced files.
- Attribute hygiene: no blank line between attribute (`#[kithara::test]`, `#[case]`, `#[cfg(...)]`) and item.

## Organization & TDD

- Add coverage to owner suite/module test first; new regression file only for a named reproduction. Assert contracts (state, events, bytes, positions, typed errors, cleanup), not non-panic.
- Behavior changes come with deterministic, offline contract tests (bounded logs/data). Test contracts, not incidental details.
- `src/` is production code: large fixtures, servers, generated content, and multi-step scenarios go in `tests/`; small unit tests stay in `#[cfg(test)]`.
- Keep test helpers in test modules; no test-only fields, methods, functions, or branches in production. Observe state through behavior, events, or real USDT probes (no no-op probes).
- Every public API change comes with contract tests.
