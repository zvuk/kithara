# Sample benchmark inputs

`cases.json` binds 122 existing Criterion cases, source hashes, host names, session order, and budgets.
It is an input fixture, not a passing receipt or the full planned coverage matrix.
Null fields require run-specific metadata before baseline capture.
Bind the final candidate SHA in the run receipt. Record host, compiler, features, and effective shipping codegen there.

`historical-signal.patch` adds the two raw signal controls to the historical base from the JSON fixture.
It keeps the candidate's signal fixtures and hash assertions.
Apply it with `git apply --unidiff-zero` in an isolated historical checkout.
The patch applies cleanly. Compilation and native measurements remain unexecuted.
This patch is a benchmark overlay, not a dependency override.

The existing targets are `kithara-sample:sample_math` and `kithara-signal:sample_path` under `just perf bench`.
Retain all raw Criterion output from three paired sessions on each host.
For each equal-semantics comparison, acceptance requires `candidate upper_95 / control lower_95 <= 1.05` in every session.
Report historical raw-consumer adoption separately. Missing cases or sessions block acceptance.
The benchmark profile alone does not establish shipping-codegen parity.

The external consumer fixture is `tests/fixtures/external-consumer` within this crate.
It has its own workspace and uses only public sample APIs, including a safe custom `I20` representation.

```sh
CARGO_BUILD_JOBS=4 nice -n 10 cargo test --manifest-path crates/kithara-sample/tests/fixtures/external-consumer/Cargo.toml
cargo tree --manifest-path crates/kithara-sample/tests/fixtures/external-consumer/Cargo.toml --edges normal,build
```

Local checks on `aarch64-apple-darwin`, rustc `1.99.0 (b940084d7)`, LLVM `23.1.1`:

| Check | Result |
| --- | --- |
| `cargo test -p kithara-sample`, with four jobs and nice priority | 18 passed, 5 suites |
| External consumer | 1 passed |
| External normal/build graph | Sample, ordered-float, thiserror, and their dependencies only |
| `just fmt check` | Passed |

Layout tests cover all 12 built-in types and 1-, 2-, 4-, and 8-byte storage.
Prepared copy and silence fill allocate nothing and retain pointer identity across these types.
Existing allocation tests cover selected float, unsigned, and 24-bit arithmetic.
These checks do not prove throughput, zero scan cost, or complete arithmetic allocation coverage.
The independent consumer check does not replace the required integration and lint harness suites.

The scalar types and checked signal projection are implemented.
Signal storage, DSP backends, and host render paths keep their existing specialization.
Conversions, quantization, and dithering remain outside this foundation.
