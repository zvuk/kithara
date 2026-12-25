# Benchmarking and methodology

*Tier legend and index: [performance.md](../performance.md).*

No lint enforces a measurement. Every entry here is manual and *tier: bench*.

## Measure the artifact you ship

- Pass borrowed inputs through `black_box` and return outputs so copies and dead-code elimination do not skew results (`tests/benches/perf_audit.rs` follows this).
- Exclude setup and drop with Criterion batched-ref and `iter_with_large_drop`. Never use `BatchSize::PerIteration` on sub-microsecond kernels (stretch bench excludes setup, not drop).
- Profile from a release-inheriting profile with line tables and no strip because `opt-level = "z"` strips symbols. Use `samply` or Instruments on macOS. No profiling profile exists yet.
- Match bench codegen knobs to release. See [dispatch-build.md](dispatch-build.md).
- Keep wall-time gates local and opt-in (`RUN_BENCHMARKS=1` in `.config/just/perf.just`). Gate shared CI only on bare metal or instruction counts.
- Ignore wall-time deltas below twice the measured noise floor. Confirm with repeated runs or instruction counts and set Criterion's noise threshold.
- Instruction counts miss stalls on memory-bound kernels. Kithara runs Criterion wall time only, with no `callgrind` lane.
- Cut benchmark count, not sample size. `sample_size(20)` is a deliberate opt-in speed choice.
- Rotate working sets larger than last-level cache and confirm rankings on the real pipeline. See [test-harness.md](../test-harness.md).

## Measure the real-time path

- **Means hide xruns (I3):** Assert worst-case callback duration, report underrun counts, and pair timing with `rtsan` and `no_block` lanes. See [realtime.md](realtime.md).
- **Profiler perturbation (I10):** On Apple Silicon, set explicit QoS, reach thermal steady state on one machine and power source, and confirm shipping RT priority separately.
- **Ring sizing:** Size SPSC rings (`kithara-audio`, `kithara-play`) by burst tolerance and latency budget, then measure. Reject round-number and L1-fit folklore.

## Invariants and backlog

- Benchmarks never override gates: `arch.no-arc-mutex-collection`, `arch.no-arc-mutex-godmap`, `rust.no-sentinel-*`, `arch.no-direct-time`, `arch.no-implicit-sleep`, `arch.no-implicit-rng`, `clippy::unwrap_used` (deny), `rust.no-expect-bare-string`.
- Guide owners: [allocation.md](allocation.md) (pools, `Bytes`, `Arc`, allocators), [realtime.md](realtime.md) (RT callback, budget, locks), [async.md](async.md) (workers, tracing), [dsp-layout.md](dsp-layout.md) (DSP loops, `get_unchecked`).
- Unenforced ast-grep backlog: `audit.alloc-in-loop`, `audit.push-in-loop`, `audit.modulo-index`, `audit.float-sum-hot`, `audit.tracing-in-loop-hot`, `audit.default-hashmap-hot`, `*_fast` float intrinsics, and a `get_unchecked` census.
