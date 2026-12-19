# Sample primitive qualification

## State

The foundation is on main through PR #1502. This packet prepares groups 6 and 7.
It does not record performance acceptance. Keep the change active until both host receipts pass.

`add-sample-primitives-cases.json` lists all 122 existing Criterion cases and source hashes.
The manifest freezes existing cases, not the full planned coverage matrix.
The JSON null fields are required inputs before capture, not optional evidence.
The candidate SHA belongs in a separate run receipt after the final commit.

## Local evidence

Host: `aarch64-apple-darwin`. Compiler: `rustc 1.99.0 (b940084d7 2026-09-28)`, LLVM 23.1.1.

| Check | Result |
| --- | --- |
| `CARGO_BUILD_JOBS=4 nice -n 10 cargo test -p kithara-sample` | 18 passed across 5 suites |
| External consumer test, command below | 1 passed |
| External normal/build graph | Only sample, ordered-float, thiserror, and their dependencies |
| Linux/macOS performance pairs | Not run |
| Full integration, lint gates, Miri | Not run under the local build policy |

The external consumer has its own workspace and no dev dependencies.
It uses public float/integer APIs and a safe custom `I20` representation.
It checks strict rejection, silence, borrowed copy, and fill.
The graph contains no signal, bufpool, DSP, runtime, or audio backend.
Cargo reports unused patch entries from the machine configuration. They are absent from this dependency graph.

```sh
CARGO_BUILD_JOBS=4 nice -n 10 cargo test --manifest-path crates/kithara-sample/tests/fixtures/external-consumer/Cargo.toml
cargo tree --manifest-path crates/kithara-sample/tests/fixtures/external-consumer/Cargo.toml --edges normal,build
```

`slice_and_layout` checks layout for all 12 built-in types.
The new prepared-copy test checks zero allocations and raw pointer identity across all element widths.
It covers borrowed copy and silence fill, not every arithmetic operation.
Existing allocation tests cover selected float, unsigned, and 24-bit arithmetic.
These checks give functional evidence. They do not measure throughput or prove constant-time admission.

## Required capture inputs

1. Bind the final candidate SHA and the base SHA from the case manifest.
2. Record each host's CPU, OS, compiler, target, features, power state, and codegen flags.
3. Check source hashes and list cases from both compiled Criterion executables.
4. Store the executable hashes, case lists, fixture hashes, and historical overlay hash before measurement.
5. Keep all raw Criterion output and build logs in each run artifact.

The signal fixture hashes are fixed in `sample_path.rs` for 64, 256, and 1024 frames.
The sample fixtures and lengths are bound by the `sample_math.rs` source hash.
`add-sample-primitives-raw-overlay.patch` adds the two raw signal controls to the historical base.
The case manifest binds its hash. Check overlay compilation on CI before measuring adoption.
That base precedes `kithara-sample`; the complete typed harness cannot compile there.
Use `git apply --unidiff-zero` in an isolated historical checkout. Keep identical fixtures and raw controls.
The overlay is a measurement input, not a dependency patch or production change.
Do not substitute an unvalidated raw operation for an equal-semantics checked control.

## Native-host measurement

Use the existing `just perf bench` machinery for discovery and raw result retention.
The registered targets are `kithara-sample:sample_math` and `kithara-signal:sample_path`.
The existing benchmark profile uses size optimization, fat LTO, and one codegen unit.
Record effective release codegen for each crate, including package overrides from root `Cargo.toml`.
Run shipping-profile probes as required by the change; the benchmark profile label alone is insufficient.

On Linux and macOS, retain three independent paired sessions in the declared order.
Do not pool hosts, drop failed cases, or select the best session.
For each equal-semantics pair, require `candidate upper_95 / control lower_95 <= 1.05` in every session.
Record adoption ratios against the historical raw consumer separately.
A missing case, invalid output, nonpositive interval, or missing session blocks acceptance.

Check native integer admission across lengths against raw access controls.
Check scanning float, bounded, and 24-bit admission separately.
Record empty cases without using them as throughput evidence.
Reconcile measured coverage with the planned representation, policy, fixture, and operation matrix before accepting group 6.
The existing case list alone does not establish that coverage.

## CI acceptance and handoff

CI must run the checks named in tasks 6.1-7.1 on the final candidate.
This includes lint, scoped sample/signal/DSP harness suites, doctests, and safety checks.
Keep their command output, source SHA, and artifact references with the host measurements.
Update task boxes only after the specified evidence exists.

This change supports built-in and custom scalar PCM and the checked signal projection.
Signal storage, DSP backends, and host render paths retain their existing specialization.
Conversions, quantization, and dithering belong to the named successor change.
No untouched callback, spectral-buffer, or backend guarantee follows from these receipts.
