# Test Harness

Guide for writing, scoping, and debugging tests. Commands/flash/fixtures:
[TESTING.md](../../TESTING.md). Suites/WASM/safety:
[tests/README.md](../../tests/README.md).

README examples use `sh,doctest` or `bash,doctest` (<= 3 leading spaces), run
from root, stay bounded, and use temp dirs. Doc lanes accept `-p`/`--package`,
`--workspace`, `--exclude`, `--profile` (lane profile wins).

## Acceptance & Selection

- `just test` (`just test run <args>`). `just test ui` runs unit, GPU, and
  host-parity tests on wall-clock outside the general lane.
- Raw `cargo test` / `nextest` are probes only; state package, filter, lane.
- Exact selection: `just test run --narrow='<filterset>' --expected-tests expected.tsv`
  (`<ascii-binary-id>\t<full-test-name>`). Rejects empty/duplicate/malformed
  lines; one default non-ignored Nextest lane only.
- Platform tests: `#[kithara::test(platform = apple)]` (override per case:
  `#[case(platform = ios, 1)]`). Prefixes `platform_<name>_`. Run with
  `just test run --platform=<name>` (`[test.platforms]` in `.config/xtask.toml`).
- Clock evidence: `just perf suite matrix` records JUnit clock receipts;
  `just perf suite slow` reports max wall time in `slow.json` (`--check`).

### Package-split census

Dump nextest JSON at base and candidate (same flags, include ignored):

```sh
cargo nextest list --ignore-default-filter --run-ignored=all --message-format=json > before.json
```

Compare with `just test census --before before.json --after after.json --renames renames.toml`
(`[binaries]` maps `"old::suite" = ["new-a::suite", "new-b::suite"]`). Rejects
lost, added, or duplicate IDs, changed ignored flags, and bad renames.

### Axes

- `flash` defaults ON. Reserve `flash(false)` for wall-clock, OS signals,
  subprocesses, GPU windows, live network, or testing Flash (state why).
- Never turn `#[test]` with `block_on` into `#[kithara::test(native)]`
  (deadlocks timers); use `#[kithara::test(tokio, native)] async fn` +
  `spawn_on` (`arch.no-raw-test-block-on`).
- `no-block` (`--no-block=on`) and `load` (`--load=on`) default OFF.
- `just ci gate` runs flash ON + no-block ON, and flash OFF.

## Regression & Flaky Tests

- Regression tests fail before fix, pass after, and assert preconditions.
  Loom: `just test run --loom=on` (add `--flash=on` if modeling Flash time).
- Triage flakes from stress evidence, never local loops:

1. Read newest `stress-evidence-*` artifact; request focused run if missing.
1. Run `just ci stress --filter ... --mode reproduction-load-flash-on reproduction-load-flash-off` (count 100-200).
1. Inspect failing flight events, hang dumps, and wait graph.
1. Write deterministic regression test (gates, delays, forced order).
1. Fix owner; rerun step 2 with zero failures. Keep assertions intact.

## Harness Shape

Reuse shared primitives before writing helpers:

| Task | Primitive | Owner |
| --- | --- | --- |
| HTTP server | `TestHttpServer::new(router)`, `.url(path)` | `kithara-test-utils` |
| HLS spec | `TestServerHelper`, `HlsFixtureBuilder` | `tests/src` |
| Offline render | `OfflinePlayer`, `OfflineHostHarness` | `tests/src::offline` |
| Disk queue | `DiskQueue` | `tests/src::offline` |
| Waits | `wait_until`, `waits::*`, `render_until_position` | `kithara-test-utils`, `tests/src::waits` |
| Temp / cancel | `temp_dir`, `TestTempDir`, `cancel_token` | `kithara-test-utils` |
| Pacing / RNG | `pace`, `Xorshift64` | `kithara-test-utils` |
| Logs | `#[kithara::test(tracing("<filter>"))]` | `kithara-test-macros` |
| Pools | `bufpool::{pools, pools_with_budget, TestPools}` | `kithara-test-utils` |
| Signals | `signal::{rms, peak, goertzel_magnitude, ...}` | `kithara-test-fixtures` |
| Continuity | `phase_continuity`, `output_continuity` | `tests/src` |

`arch.tests-use-shared-primitives` and
`arch.test-modules-use-shared-primitives` block raw `TcpListener::bind("127.0.0.1:0")`,
direct `tracing_subscriber`, and duplicate names. No hard-coded ports or
arbitrary sleeps unless real-time.

## Fixtures & Organization

- Tier 1 (typed Rust): `#[case]`, `const` tables, `.rs` modules; no ad-hoc
  `.json`/`.csv` parsers.
- Tier 2 (`kithara-test-fixtures` / `kithara-fixture-gen`): media/FFmpeg refs
  through `KITHARA_FIXTURE_CACHE`; no blobs in crate-local `tests/fixtures/`.
- Tier 3 (`tests/fixtures/`): raw wire/text only (`.txt`, `.toml`,
  `xcresult-tests.json`); no `.csv` or orphans.
- No blank line between attributes (`#[kithara::test]`, `#[case]`, `#[cfg]`)
  and item.
- Owner suite first; new file only for named repro. Large scenarios go in
  `tests/`; small unit tests stay in `#[cfg(test)]`.
- Keep test helpers out of production; test every public API change.

## Organization & TDD

### No Config-Copy Tests

Test code contracts with synthetic fixtures. Do not read live repository
config, workflows, or manifests to assert CI policy values. For example, give
the renderer a test lane and check rule order. Do not list the scheduled jobs.

Only structural schema checks and generated-file drift checks can read live
config. Compare committed output with the generator output, without a second
copy of the policy.
