# xtask

Workspace automation binary for Kithara. It provides repo-local formatting,
lint, test, audit, release, and agent-hook commands that go beyond raw Cargo
commands.

## Running xtask

Use the generic Just entry point:

```sh
just tooling xtask <subcommand> [args...]
```

CI compiles the native CLI and checks its documented invocation directly:

```sh,doctest
cargo run --locked --profile test-release -p xtask --bin xtask -- --help
```

All higher-level Just recipes that need xtask delegate to this entry point. It
uses a worktree-local self-cache: a warm invocation runs an immutable cached
binary directly, a stale invocation refreshes it once, and a missing cache uses
Cargo for the cold bootstrap. Force a rebuild after an undeclared environment
change with `just tooling refresh`.

Self-cache commands read `[ext.xtask.cache]` and ignore the rest of
`.config/xtask.toml`. A cached binary therefore keeps reporting its own
freshness after the project schema gains a field that binary predates: the
sources that carry the new field are part of the cache inputs, so the
generation reports stale and refreshes itself. Reading the whole schema would
make that generation fail before it could say so, leaving the refresh path
unreachable.

The ignored `xtask/.xtask-cache` file locates the active generation owned by
the concrete worktree. Cached commands do not use another worktree's binary or
the shared `target/debug/xtask`. Cache policy is configured under
`[ext.xtask.cache]` in `.config/xtask.toml`.

Refresh builds are supervised and fail closed. Cargo returns an artifact but
does not publish it; the parent verifies that declared inputs stayed unchanged
throughout the build before atomically activating the new generation. The
cancellation half of that supervision is Unix-only: there the build runs in its
own process group and the parent relays signals and parent death into it, while
on Windows Cargo shares the console and receives the control event directly.

## Bootstrap

The `ci-bootstrap` binary in `bin/` builds from this package with
`--no-default-features`. Only `serde_json`, `tempfile` and the Unix `socket2`/`nix` transport are required; the default
`cli` feature enables the full xtask command and its dependencies. Shared cache
and target-lease ownership lives in `src/ci/bootstrap/`.

The driver's build uses the provisioned host kache. Before compiling xtask, the
driver validates an isolated writable RustFS daemon and holds the CI target
lease. The full CLI reuses the same cache policy and runtime lifecycle. On Unix,
policy and counters come directly from daemon IPC, avoiding blob extent scans.

## Common Commands

`just ci plan --catalog` prints the complete validation inventory and its digest,
including residual/dedicated families and classified native entrypoints.
`just ci plan --request request.json --policy policy.json` resolves a read-only
plan. Request identity records the repository, head/base, expected purpose trees
and trusted policy revision. The protected policy supplies the matching catalog
digest, logical platform axes, abstract enabled pools and one assignment per check.
Inherited native timeouts must be frozen explicitly; unknown budgets or unavailable
required pools reject planning before job admission. Full validation includes every
validation family while publication, signing, diagnostics and provisioning retain
their separate execution authorities.

Logical contracts include resolved lane arguments, test/build configuration, pins,
reports, acceptance, dependencies and source/merge purpose. Placement and pool
availability change the execution generation without rewriting logical coverage.
`just ci plan --legacy` fingerprints the current active selector across every
kind/role/provider and path/manual-selection case. Existing `ci lanes` consumers
remain authoritative until the mirrored frontend handover; planning does not
dispatch work, change masks or install runners.

- `just lint` runs the architecture, style, and Rust-idiom checks.
- `just lint ast-grep` runs the rules under `.config/ast-grep/`.
- `just fmt` formats Rust, Cargo manifests, non-Cargo TOML, and JSON/JSONC.
- `just fmt check` checks those formatters without rewriting files.
- `just test` runs the repository test harness.
- `just ci health` runs the broad local health report.
- `just quality lab list` shows pinned heavyweight analyzers and time budgets.
- `just quality lab run scheduled` runs the advisory scheduled profile.
- `just quality coverage-risk [--baseline FILE]` produces Cobertura and LCOV from one
  test run, then runs the cargo-crap regression profile.

Use `just tooling xtask --help` and
`just tooling xtask <subcommand> --help` for the complete CLI. Direct
`cargo run -p xtask` is a scoped development probe, not the normal repository
entry point.

Quality Lab is deliberately absent from `lint-fast`, normal `audit`, and
pre-commit. Its reports are stored under `target/quality-lab/<revision>/`; CI
activation remains separate from the command implementation.

## Native Child Observations

On macOS, `measure-child` can retain process memory and host conditions while
preserving the command's arguments, output, exit code and signal:

```sh
just tooling xtask measure-child --memory-samples /absolute/run.jsonl \
  --sample-interval-ms 50 -- /absolute/program argument
```

The JSONL and its `.host` directory must be new. They retain the direct child's
final kernel lifetime footprint before reaping, periodic RSS/physical footprint,
identified descendant samples, and raw power, thermal and process snapshots.
CPU accounting identifies the child and descendants reaped by it. Memory values
are OS observations, distinct from logical Rust heap or player-release budgets.
Observation failures retain their evidence and stop only the owned direct child.
The exit status describes the measured command. Consumers must also require
complete observation records; final observation failures emit
`KITHARA_NATIVE_OBSERVATION_INCOMPLETE` on stderr.
The shared `kithara-devtools-perf::host` parser derives host conditions from those
raw snapshots; downstream consumers own workload attribution and qualification.

## Agent Hooks

`agent-hook` consumes the tool payload from stdin and derives the event, tool
kind, and edited paths from that payload. Typed routes and the destructive-Git
override variable live under `[ext.agent_hook]` in `.config/xtask.toml`; the
handlers own the guard and formatting policy.

Tool adapters call the hidden `just _agent-hook` recipe. That recipe reuses the generic
cache in optional mode, so hooks never invoke Cargo, refresh the binary, or
wait for a build. There are no agent-hook
install/uninstall/status/cache commands and no `pre-bash` or `post-edit` CLI
subcommands. See `docs/guides/agent-hooks.md` for the routing and failure
contract.

## Baselines

Each `lint <namespace>` reads `.config/<namespace>/baseline.toml` and ratchets
on regression only. To shrink a baseline:

1. Fix the underlying code.
1. Re-run the linter; it prints the surplus.
1. Drop the entry from `baseline.toml`.

Never grow a baseline to make a commit pass. See `AGENTS.md` Non-Negotiables.

## Layout

- `src/arch/` owns architectural checks.
- `src/style/` owns style checks.
- `src/idioms/` owns Rust-idiom checks.
- `src/common/` owns shared scope, violation, and baseline plumbing.
- `src/self_cache/` owns freshness, publication, locking, leases, and cleanup.
- `src/agent_hook/` owns hook payload routing and policy.

Each lint check is one file under `src/<namespace>/checks/` implementing the
`Check` trait.
