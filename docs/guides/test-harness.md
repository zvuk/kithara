# Test Harness

Native README examples opt into execution with a `sh,doctest` or
`bash,doctest` fence. The Cargo/doc runner executes the document's source from
the workspace root with the lane environment and preserves a failing command's
exit code and README identity. These examples must be bounded and keep runtime
outputs in temporary directories. Rust examples continue through rustdoc.
Documentation lanes accept exact workspace package names through `-p` or
`--package`, `--workspace`, workspace `--exclude`, and `--profile` (the configured
lane profile takes precedence). Package flags and `--workspace` are alternatives;
other Cargo/test filters and execution modes are rejected before any example runs.
Only fences with at most three leading spaces are executable; indented code
blocks remain literal examples.

Use this when adding or debugging tests, changing test utilities, or explaining
validation scope.

## Acceptance

- `just test` is the acceptance entrypoint. Pass harness arguments through
  `just test run <args>`.
- `just test ui` is the complete UI acceptance entrypoint: unit and integration
  tests, GPU renderer tests, and host-parity captures. The general workspace
  lane excludes these tests because CI runs them separately. UI uses wall-clock
  scheduling because it exercises the real window and graphics contracts;
  virtual-clock coverage remains in the general runtime lanes.
- Raw `cargo test` or `cargo nextest` is a scoped probe, not a final claim.
- If a probe is reported, name the package, filter, lane, and why it is enough
  for that local question.

### Exact scoped selection

Use `just test run --narrow='<filterset>' --expected-tests expected.tsv` when a
batch must execute specific tests. The UTF-8 TSV contains one ASCII binary ID,
a tab, and the full test name per line. Empty, duplicate, or malformed records
reject before build. The harness lists the same resolved lane and caller
selection, requires exact identity-set equality, and reports missing and
unexpected tests before executing any test. This supports one Nextest lane
with the default non-ignored selection; `--draft`, rerun selection, and
nondefault ignored selection cannot be combined with the guard. Compilation
still follows the configured Cargo selection, and Run reuses its normal build
artifacts. An unguarded run keeps its existing behavior.

### Platform-declared tests

Declare a platform on the function with `#[kithara::test(platform = apple)]`.
A case inherits the function's platform. Override it by placing
`platform = ios` before the case values, as in `#[case(platform = ios, 1)]`
or `#[case::simulator(platform = ios, 1)]`.

`apple` compiles on macOS and iOS. `ios`, `android`, `linux`, and `windows`
each compile only on the named OS. The macro prefixes the emitted test name
with `platform_<name>_` using the case's effective declaration. A test with no
declaration keeps its ordinary name and target rules.

`just test run --platform=<name>` selects the corresponding name prefix,
intersected with the lane, `--narrow`, and `--draft` selection.
`[test.platforms]` in `.config/xtask.toml` defines these filtersets. Mac review
CI uses `--lane=apple --platform=apple`.

### Clock evidence in performance runs

`just perf suite matrix` retains native test clock receipts in its per-run JUnit.
`just perf suite slow` reports the number of samples and maximum wall time for
each observed clock mode, with maximum clock elapsed time in `slow.json`.
Tests without an unambiguous receipt are reported as unmeasured. The
`slow --check` threshold still applies to the complete declared selection.

### Package-split census

Generate complete nextest JSON inventories at the base and candidate revisions
with the same package coverage, features, target, and profile. Include ignored
tests and disable the default filter:

```sh
cargo nextest list --ignore-default-filter --run-ignored=all --message-format=json > before.json
```

Repeat at the candidate with its successor packages, then run
`just test census --before before.json --after after.json --renames renames.toml`.
The rename table maps binary IDs, never individual tests:

```toml
[binaries]
"old-package::suite" = ["new-core::suite", "new-domain::suite"]
```

Unchanged binaries need no entry. The census rejects lost, added or duplicated
test identities, changed ignored flags, filtered inventories, and invalid
rename entries. Record the revisions and the inventory-producing commands with
the result; the comparator reads the generated outputs without building either
revision.

### Axes

- `flash` is the default axis and defaults ON.
- Reserve `flash(false)` for tests whose contract genuinely requires real
  wall-clock timing, OS signals or subprocesses, hardware or GPU windows, live
  network, or testing the Flash runtime itself (and document why when retained).
- A raw `#[test]` whose body drives `block_on(...)` must not be converted to
  `#[kithara::test(native)]`: that wraps the synchronous body in
  `participate_sync`, which holds synchronous activity credit while `block_on`
  awaits a virtual timer and deadlocks virtual-clock advancement. Convert it to
  `#[kithara::test(tokio, native)] async fn` and drive the async work with
  `spawn_on` instead (`arch.no-raw-test-block-on` flags this as an error).
- `no-block` is off by default; enable with `--no-block=on` for poll-blocking
  detector coverage.
- `load` is off by default; `--load=on` spins one thread per CPU beside every
  `#[kithara::test]` body, for the body's whole length. It combines with
  either clock: CPU contention reorders real threads under flash too.
- `just ci gate` keeps two explicit lanes: flash ON + no-block ON, and flash
  OFF.
- Tests that verify detector behavior are gated behind the `no-block` feature.

## Regression Tests

- A regression test must fail on the broken surface and pass after the fix.
- Prove the right reason: setup preconditions must be asserted, and the fixed
  code path must be load-bearing.
- Flash-sensitive changes should verify the relevant runtime surface. If
  `flash=off` is required because the test is real-time or live I/O, say so.
- `flash(false)` follows the same restriction as `### Axes` above; document why
  when retained.
- Loom models run through `just test run --loom=on`; add `--flash=on` only when
  the modeled contract also requires Flash virtual-time behavior.

## Flaky Tests

A flake is judged from stress evidence, never from reading code or from local
repeat loops.

1. Start from the newest available stress report (`stress-evidence-*`
  artifact): the failure rate per mode, the symptom clusters, and the flight
  events that only failing attempts carry. Check its subject revision; if no
  report covers the revision under investigation, request a focused manual
  run as below. Daily Dispatch runs do not produce stress reports.
1. Reproduce the one test, not the sweep. Dispatch the Stress workflow with
  `filter` naming the test, `mode` set to
  `reproduction-load-flash-on reproduction-load-flash-off`, and a `count` of
  100-200 (`just ci stress --filter ... --mode ...` is the same run). A full
  sweep supplies CPU contention only as a side effect of other tests and
  takes hours; filtered without `load`, the test runs on an idle machine
  where a scheduling race does not show.
1. Read the cause from that report: flight event signatures present in failed
  attempts and absent from passed ones, hang dumps, and the wait graph. When
  the evidence is too thin, widen the test's `tracing(...)` filter on a
  disposable branch and repeat step 2.
1. Write a deterministic regression test from the cause (test-server gates,
  fixture delays, a forced ordering) that fails without load. Load finds a
  race; it is not the proof of one.
1. Fix the owner. The regression test passes, and step 2 repeated at the same
  count reports no failure. Never weaken the flaky test's assertion or budget.

`just test run --load=on -E 'test(<name>)'` is a local look, not a verdict.

## Harness Shape

Each testing task has one primitive. Reach for it before writing a local
helper; if it lacks a knob, extend it in its owner.

| Task | Primitive | Owner |
| --- | --- | --- |
| Local HTTP server for an `axum::Router` | `TestHttpServer::new(router)`, `.url(path)` (feature `http-server`) | `kithara-test-utils` |
| HLS stream from a spec | `TestServerHelper`, `HlsFixtureBuilder` | `tests/src` |
| Offline player or host render | `OfflinePlayer`, `OfflineHostHarness` | `tests/src::offline` |
| Disk-backed queue | `DiskQueue` | `tests/src::offline` |
| Wait on a predicate | `wait_until` | `kithara-test-utils` |
| Wait on playback position, events, loader | `waits::*`, `render_until_position` | `tests/src::waits` |
| Temp dir or path | `temp_dir`, `temp_path`, `TestTempDir` (feature `temp-dir`) | `kithara-test-utils` |
| Cancel token | `cancel_token`, `cancel_token_cancelled` | `kithara-test-utils` |
| Deliberate pacing | `pace` | `kithara-test-utils` |
| Seeded randomness | `Xorshift64` | `kithara-test-utils` |
| Log capture | `#[kithara::test(tracing("<filter>"))]` | `kithara-test-macros` |
| Buffer pools | `bufpool::{pools, pools_with_budget, TestPools}` | `kithara-test-utils` |
| Signal level, tone, phase | `signal::{rms, peak, goertzel_magnitude, ...}` | `kithara-test-fixtures` |
| Phase and output continuity oracles | `phase_continuity`, `output_continuity` | `tests/src` |

`arch.tests-use-shared-primitives` rejects local copies in test directories and
test files, and `arch.test-modules-use-shared-primitives` in `#[cfg(test)]`
modules under `src`: raw `TcpListener::bind("127.0.0.1:0")`, direct
`tracing_subscriber` setup, and items named like the primitives above.

- Do not hard-code ports or random global paths.
- Wait for observable conditions, events, or bounded predicates. Do not sleep
  arbitrary wall-clock windows unless the test is explicitly real-time.
- Live-network, device, or OS-surface tests must be marked by lane/attributes and
  must not be treated as deterministic unit coverage.

## Test Fixtures

Fixture data has one canonical home per kind. Use the lowest tier that can
express the subject.

- Tier 1 (default), typed Rust: structured test inputs, parameters, and
  golden/reference tables live in `#[case]` values, `const` tables, or a
  dedicated `.rs` module of `const` data. No ad-hoc `.json`/`.csv` files, no
  `serde` fixture parsing, no hand-rolled parsers. Record the generator and its
  versions in a concise doc comment beside the `const` table.
- Tier 2, `kithara-test-fixtures` / `kithara-fixture-gen`: the canonical home
  for audio and media assets (PCM, WAV, FLAC, MP3, HLS) and independent
  FFmpeg/FFprobe references, fetched through `KITHARA_FIXTURE_CACHE`. Do not
  commit raw media blobs into crate-local `tests/fixtures/`.
- Tier 3 (narrow exception), external files under `tests/fixtures/`: only when
  exact raw text or wire syntax is itself the subject under test, such as
  verbatim `libtest` CLI output (`.txt`), `.toml` CI configs, or non-trivial
  external API/tool payloads like `xcresult-tests.json`. Never add `.csv`
  fixtures, never split one logical fixture across formats, and never leave an
  unreferenced file behind.
- Attribute hygiene: never leave a blank line between an attribute
  (`#[kithara::test]`, `#[case]`, `#[cfg(...)]`) and the item it decorates.

## Organization

- Add coverage to the owner suite or existing module test first.
- Create a new regression file only for a real named reproduction that does not
  fit an owner suite.
- Tests should assert contracts: state, events, bytes, positions, typed errors,
  or resource cleanup. Do not test only that nothing panicked.

## Test-Driven Development

- Behavior changes are driven by tests that describe the intended contract.
- Tests are deterministic and never depend on the external network.
- A test captures the contract, not an incidental implementation detail.
- Test logs and generated data stay at a reasonable size.
- `src/` is production code, not a fixture warehouse. Large fixtures, local
  servers, generated content, and multi-step scenarios belong in `tests/`;
  small unit-test modules may stay next to the code under `#[cfg(test)]`.
- Keep test helpers inside test modules. Do not add test-only fields, methods,
  functions, or branches to production types and implementations.
- Observe internal state through real behavior, events, or USDT probes attached
  to real operations. Do not add no-op functions solely as probe points.
- Any public API change comes with tests that capture the contract.
