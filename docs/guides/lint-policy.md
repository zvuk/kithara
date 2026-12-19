# Lint Policy

Open this guide only when you edit lint policy or exceptions, or when a failing
lint resists a local fix.

## Zero Suppressions

These items are forbidden in production code:

- New entries in `.config/{arch,style,idioms,ast-grep}/*.toml`.
- `#[allow(...)]`.
- `#[expect(...)]`.
- `#![allow(...)]`.
- `// xtask-lint-ignore:`.
- `#[rustfmt::skip]`.
- Baseline growth.

If a lint triggers, fix the underlying code. Do not suppress the symptom.

For cast-group fixes, use `num-traits` (`num_traits::cast`, `AsPrimitive`,
`ToPrimitive`). Do not use `as` or per-site `try_from().expect()`.

## Sanctioned Existing Exceptions

Exactly two flash-ON-scoped expects exist in `kithara-platform/src/lib.rs`:

- `#[cfg_attr(feature = "flash", expect(unreachable_pub, dead_code, unused_imports))]`
  on `mod native`.
- `#[cfg_attr(all(not(target_arch = "wasm32"), feature = "flash"), expect(unreachable_pub, dead_code))]`
  on `mod common`.

They cover known flash-ON facade false positives and inert control surfaces.
The OFF lane keeps full lint coverage. Remove unfulfilled expectations when the
matching flash wrappers consume the code.

`smoothing_primitive_sites.exempt_crates` in `.config/arch/thresholds.toml`
lists test and tooling crates plus one production crate, `kithara-abr`.

- Reason: `kithara-abr` owns network throughput statistics. Its bandwidth
  estimator is an `f64` EWMA with a sample-dependent weight and bias
  correction. No structural rule can tell it apart from audio-parameter
  smoothing. Rewriting it onto the audio smoothing primitive changes the
  algorithm.
- Scope: this skips the whole crate, including code added later, not only the
  estimator. The check no longer catches hand-rolled audio-parameter smoothing
  inside `kithara-abr`. Revisit this exception before you add audio-parameter
  processing there.
- Unchanged: every other crate, including new crates, stays checked by default.
  The same EWMA shape outside `kithara-abr` still fails the check.
- Limit: this exception authorizes no other config entry, allowed file, baseline
  change, or source suppression.

## Shared Configuration

- Workspace config owns policy: `rustfmt.toml`, `clippy.toml`, `deny.toml`,
  `.config/tomlfmt.toml`, `.config/typos.toml`, and `sgconfig.yml`. Change lint
  policy there instead of adding per-crate drift.
- Treat rustc warnings (`unused-imports`, `dead_code`, `deprecated`, unfulfilled
  `#[expect]`, `unreachable_pub`) like Clippy findings. Fix the cause in code
  you touch so warnings do not pile up.
- The pre-commit hook expects clean formatting, linting, and tests. If they fail
  after your change, assume your change caused it until proven otherwise.

## Failing Lints

- Treat rustc, Clippy, ast-grep, xtask, formatter, and dependency-audit findings
  as design feedback.
- Open only the reported rule or check by id.
- Fix the ownership, API, layer, or Rust-shape cause.
- Do not scan the full lint tree before every task.
