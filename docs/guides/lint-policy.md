# Lint Policy

Open when editing lint policy or exceptions, or when a lint resists a local fix.

## Zero Suppressions

Forbidden in production code:

- New entries in `.config/{arch,style,idioms,ast-grep}/*.toml`.
- `#[allow(...)]`, `#[expect(...)]`, `#![allow(...)]`.
- `// xtask-lint-ignore:`, `#[rustfmt::skip]`, baseline growth.

Fix the code, not the symptom. For casts, use `num-traits` (`num_traits::cast`,
`AsPrimitive`, `ToPrimitive`), not `as` or per-site `try_from().expect()`.

## Sanctioned Existing Exceptions

Two flash-ON expects exist in `kithara-platform/src/lib.rs`:

- `#[cfg_attr(feature = "flash", expect(unreachable_pub, dead_code, unused_imports))]`
  on `mod native`.
- `#[cfg_attr(all(not(target_arch = "wasm32"), feature = "flash"), expect(unreachable_pub, dead_code))]`
  on `mod common`.

They cover flash-ON facade false positives; the OFF lane keeps full checks.
Remove unfulfilled expects when flash wrappers consume the code.

`smoothing_primitive_sites.exempt_crates` in `.config/arch/thresholds.toml`
exempts test/tooling crates and `kithara-abr`:

- Reason: `kithara-abr` computes an `f64` EWMA bandwidth estimator with
  sample-dependent weight and bias correction; rewriting onto audio smoothing
  changes the algorithm.
- Scope: skips the whole crate, including future code. Revisit before adding
  audio-parameter smoothing to `kithara-abr`.
- Limit: every other crate stays checked; this authorizes no other config
  entry, baseline edit, or suppression.

## Shared Configuration

- Policy lives in `rustfmt.toml`, `clippy.toml`, `deny.toml`,
  `.config/tomlfmt.toml`, `.config/typos.toml`, and `sgconfig.yml`. Avoid
  per-crate drift.
- Treat rustc warnings (`unused-imports`, `dead_code`, `deprecated`,
  unfulfilled `#[expect]`, `unreachable_pub`) like Clippy findings.
- Assume hook failures come from your change until proven otherwise.

## Failing Lints

- Treat rustc, Clippy, ast-grep, xtask, formatter, and audit findings as
  design feedback.
- Open only the reported rule by id and fix the ownership, API, layer, or
  Rust-shape cause.
