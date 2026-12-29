# xtask

Workspace automation binary for formatting, lint, test, audit, release, and
agent-hook commands.

## Running xtask

Use the Just entry point:

```sh
just tooling xtask <subcommand> [args...]
```

CI checks the documented invocation directly:

```sh,doctest
cargo run --locked --profile test-release -p xtask --bin xtask -- --help
```

All xtask recipes use a worktree-local self-cache (warm run uses an immutable
binary; stale refreshes once; missing bootstraps with Cargo). Force rebuild
with `just tooling refresh`.

- `xtask/.xtask-cache` (ignored) locates the active worktree generation; never
  uses another worktree or `target/debug/xtask`.
- Self-cache reads only `[ext.xtask.cache]` in `.config/xtask.toml`, so schema
  changes still allow refresh.
- Refresh is supervised and atomic: Cargo never publishes directly, inputs must
  stay unchanged, and Unix cancels by process group (Windows shares the
  console).

The [project loader](../crates/kithara-devtools/README.md#usage) reads fragments
listed in `.config/xtask.toml`. The bridge reads them from the same commit.
Keep `[test]`, `[ext.ci]`, and `[ext.xtask.cache]` in the root document.

## Bootstrap

Build `ci-bootstrap` with `--no-default-features`. The default `cli` feature
enables full xtask. `src/ci/bootstrap/` checks an isolated writable RustFS
daemon and holds the CI target lease before compilation. Unix reads policy
and counters from daemon IPC. `src/lease.rs` sets the `.kithara-job` prefix
for both binaries. `kithara-devtools-lease` owns locks and heartbeats.

## Common Commands

- `just ci plan --catalog` prints the validation inventory and digest.
- `just ci plan --request request.json --policy policy.json` resolves a
  read-only plan from frozen repo, head/base, purpose trees, policy digest,
  platform axes, pools, and timeouts without dispatching or installing runners.
- `just lint` / `just lint ast-grep`: architecture, style, idiom, ast-grep.
- `just fmt` / `just fmt check`: Rust, Cargo manifests, TOML, JSON/JSONC.
- `just test`: repository test harness.
- `just ci health`: broad local health report.
- `just quality lab list` / `just quality lab run scheduled`: heavyweight
  analyzers (reports in `target/quality-lab/<revision>/`; excluded from fast
  gates).
- `just quality coverage-risk [--baseline FILE]`: Cobertura, LCOV, and
  cargo-crap from one run.

Use `just tooling xtask --help` for the full CLI. Direct `cargo run -p xtask`
is a scoped dev probe only.

## Native Child Observations

On macOS, `measure-child` records memory and host snapshots while keeping
command args, output, exit code, and signal:

```sh
just tooling xtask measure-child --memory-samples /absolute/run.jsonl \
  --sample-interval-ms 50 -- /absolute/program argument
```

JSONL and `.host` dir must be new. Records capture lifetime footprint, periodic
RSS, descendants, CPU, power, and thermal snapshots (OS metrics, distinct from
Rust heap budgets). Final observation failures emit
`KITHARA_NATIVE_OBSERVATION_INCOMPLETE` on stderr; `kithara-devtools-perf::host`
parses raw snapshots.

## Agent Hooks

Tool adapters call hidden `just _agent-hook` in optional cache mode (no Cargo,
no refresh, no build wait). Routes and the override key live in
`.config/xtask/agent_hook.toml`. See `docs/guides/agent-hooks.md`.

## Baselines

Each `lint <namespace>` ratchets `.config/<namespace>/baseline.toml`:

1. Fix the underlying code.
1. Re-run the linter to see surplus entries.
1. Delete surplus entries from `baseline.toml`.

Never grow a baseline (`AGENTS.md`).

## Layout

- `crates/kithara-devtools-{arch,style,idioms}/src/checks/`: lint checks (`Check` trait).
- `crates/kithara-devtools-{context,ratchet}/`: scope, violations, and baseline plumbing.
- `src/self_cache/`: freshness, publication, locks, leases, cleanup.
- `src/agent_hook/`: payload routing and policy.
