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

## Key Types

- `PerfArgs` and `run`: CLI arguments and execution entry point for performance suites.
- `compare::PerfCompareArgs`: Arguments for allocation-regression comparisons.
