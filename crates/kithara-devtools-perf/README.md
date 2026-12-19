<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-perf.svg)](https://crates.io/crates/kithara-devtools-perf)
[![docs.rs](https://docs.rs/kithara-devtools-perf/badge.svg)](https://docs.rs/kithara-devtools-perf)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-perf

Performance suite execution, benchmark dispatch/pre-flight, slow-test ranking, and baseline comparison.

## Usage

Consumed by `kithara-devtools` (`just perf` and `just perf compare`).

```sh
just perf run
just perf suite
just perf compare
```

Runs perf targets and prints suite timings, slow-test rankings, or allocation baseline deltas.

`just perf census wreq /absolute/output` collects three zero-retry workspace
runs per clock and profiles each offender. Use backend `apple` on macOS.
Pass `integration-regressions` as the third argument for that separate suite.
The runner lanes `flash-census-linux` and `flash-census-apple` collect both
selections. Request them by name; ordinary CI does not start them.
The Apple runner also measures the Apple lane with its CI backend and
features. It keeps unprefixed tests, so its inventory is broader than
`apple:test`. Only Flash runs enable no-block, as in the native CI gates.
Each run retains inventories, JUnit, clock receipts, source and host metadata,
and sampler output. The reports describe measurements; they do not declare
global performance acceptance or reconcile historical identities.

Compiled test-entry metadata declares which selected identities require clock
receipts. The collector records this classification in the bound inventory
before execution. Each instrumented identity must retain a valid receipt in
every repeat. Plain and property tests remain valid without synthetic receipts.

Select the underlying allocator explicitly when collecting a candidate report:

```sh
just perf bench run --bench-target kithara-effects:feedback_delay_mimalloc \
  --bench-mode allocation --bench-allocator-policy mimalloc
```

Candidate reports require a matching selection observation for every case.
`alloc-disabler` and `counting` retain their System backend; their guard and
live/peak observations cannot be attributed to mimalloc. Observation payloads
must be JSON objects, with unique keys at every depth. Repeated owner fields
across records also reject rather than replacing an earlier observation.

### Paired allocator diagnostics

`just perf bench qualify` builds separate System/mimalloc targets, runs an
untimed exact-case preflight, then runs the frozen order in fresh allocation
processes. Pass the declaration JSON in `BENCH_QUALIFICATION`:

```json
{
  "format_version": 1,
  "system": {
    "target": "package:system_bench:",
    "policy": "system",
    "cases": [
      {
        "id": "session/file",
        "parameters": { "fixture_sha256": "exact-fixture-digest", "frames": "48000" },
        "boundary": {
          "setup": "prepared input outside collection",
          "action": "one complete session",
          "drop": "inside collection",
          "async_completion": "all owned work joined before return"
        }
      }
    ]
  },
  "candidate": {
    "target": "package:mimalloc_bench:",
    "policy": "mimalloc",
    "cases": []
  },
  "filter": "session/file",
  "pairs": 8,
  "warmup_pairs": 0,
  "pair_order": [
    ["system", "candidate"], ["candidate", "system"],
    ["system", "candidate"], ["candidate", "system"],
    ["system", "candidate"], ["candidate", "system"],
    ["system", "candidate"], ["candidate", "system"]
  ],
  "confidence": 0.95,
  "metrics": {
    "allocated_bytes": { "primary": true, "useful_gain": 0.05, "non_regression": 0.05 }
  },
  "host_policy": {
    "power_source": "ac",
    "thermal_state": "nominal",
    "max_competing_cpu_percent": 10.0
  }
}
```

Replace both target selectors with complete IDs from `just perf bench list`,
including required features. Copy the exact System `cases` array to the
candidate arm; unequal or empty declarations reject. Freeze the declaration
and pair budget after the System pilot, before observing candidate results.
Run from a clean source checkout.

Every case must supply one allocator selection, its `case` declaration, and
nonempty `phases`. It must also supply `cpu` (`user_seconds`, `system_seconds`),
positive `frames.rendered`, and `os_memory` (`rss_bytes`, optional
`physical_footprint_bytes`). Its `host` observation uses power, thermal, and
competing-CPU fields from the host observation owner. Missing observations or
host-policy violations reject. Heap and guard windows keep their original
restrictions.

Each unique `bench-results/qualification-*` directory retains the declaration,
source/toolchain provenance, exact executables, preflight output, every planned
invocation and its outcome. The receipt binds metadata and raw result digests;
changed metadata, binaries, parameters, boundaries, ordering, failed or missing
invocations reject. No failed invocation is retried in that run.

`decision.json` reports each case independently using a conservative sign-based
confidence interval for the median paired fractional difference. Bounds are
fractions (0.05 means five percent). A candidate needs a primary improvement
strictly beyond its useful-gain bound and all other metric upper bounds within
their non-regression bounds. Mixed, noisy, missing or insufficient samples remain
inconclusive. Metrics are allocation count/bytes, process CPU seconds, RSS and
optional physical footprint; paired frame counts must match.

These decisions describe allocation diagnostics. Separate Criterion timing,
full-cycle audio admission, native host sampling throughout the workload and
ordinary app/FFI corroboration remain required before a shipping allocator
verdict. This command does not change shipping defaults.

### Audio callback-tail observations

`just _xtask perf callback-tail controls` runs deterministic collector and
verdict controls over raw USDT callback-begin/end and stream-error events. Each
hardware run records period-normalized cost ratios (p50, p95, p99, max), hard
misses, and scheduling gaps compared to device-reported errors. It also records
unavailable xrun counters, off-core losses, topology scope, and overhead notes.
Artifacts stay per run without changing allocator `host_policy` or qualification
decisions (`callback_tail` on `CanonicalCase`).

## Key Types

- `PerfArgs` and `run`: CLI arguments and execution entry point for performance suites.
- `compare::PerfCompareArgs`: Arguments for allocation-regression comparisons.
