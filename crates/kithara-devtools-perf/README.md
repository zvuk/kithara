<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-perf.svg)](https://crates.io/crates/kithara-devtools-perf)
[![docs.rs](https://docs.rs/kithara-devtools-perf/badge.svg)](https://docs.rs/kithara-devtools-perf)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-perf

Performance suite execution, benchmark dispatch, slow-test ranking, and baseline comparison for `kithara-devtools`.

## Usage

```sh
just perf run
just perf suite
just perf compare
```

Runs perf targets and prints suite timings, slow-test rankings, or allocation baseline deltas.

`just perf census wreq /absolute/output` collects three zero-retry workspace
runs per clock and profiles each offender (use backend `apple` on macOS, or pass
`integration-regressions` as the third argument). Runner lanes
`flash-census-linux` and `flash-census-apple` collect both selections on
request. The Apple runner also measures the Apple lane with its CI backend and
features, and only Flash runs enable no-block. Each run retains inventories,
JUnit, clock receipts, metadata, and sampler output without declaring global
acceptance.

Compiled test-entry metadata declares which selected identities require clock
receipts, recorded in the bound inventory before execution. Each instrumented
identity must retain a valid receipt in every repeat, while plain and property
tests remain valid without synthetic receipts.

Collect a candidate allocation report with an explicit allocator policy:

```sh
just perf bench run --bench-target kithara-effects:feedback_delay_mimalloc \
  --bench-mode allocation --bench-allocator-policy mimalloc
```

### Paired allocator diagnostics

`just perf bench qualify` runs paired System and mimalloc allocation diagnostics from `BENCH_QUALIFICATION` JSON and writes `decision.json` under `bench-results/qualification-*`. It does not replace timing, audio admission, or app/FFI checks.

### Audio callback-tail observations

`just _xtask perf callback-tail controls` runs deterministic collector and verdict controls over raw USDT callback-tail and stream-error events without changing allocator qualification.
