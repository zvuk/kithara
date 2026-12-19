<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools.svg)](https://crates.io/crates/kithara-devtools)
[![docs.rs](https://docs.rs/kithara-devtools/badge.svg)](https://docs.rs/kithara-devtools)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools

Reusable, config-driven command core for cached xtask build tooling, invoked
through `just tooling xtask`. It holds the project-agnostic commands so several
workspaces can share one implementation and keep only their own project-specific
commands in a thin `xtask` binary.

Contracts and invariants live in [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-devtools); this file is the
overview.

## Usage

```sh
just lint fast
just test
just tooling xtask --help
```

Prints per-check lint findings against baselines, nextest pass/fail summaries, or the available xtask subcommands.

### Configuration

Load another workspace manifest with `Ctx::load_from_manifest(&manifest_path)`
and pass that context to `run`. Lint, manifest, Clippy, test, and health
commands keep the process cwd unchanged and use that Cargo membership. Root
packages, custom member directories, and aliases keep their Cargo identity.
Explicit lint paths keep their scope and exclusions.

`[workspace-scan].default_roots` selects default Rust roots; an empty list
follows Cargo targets and modules. Explicit scopes override defaults. Dependency
checks resolve the full graph through the selected context; prepare dependencies
before offline runs.

Generic checks run without Kithara ownership. Arc/Tokio, cancellation,
smoothing, Firewheel, and Kithara derive checks need explicit config settings.
Consumers do not inherit Kithara policy from this checkout. README checks use
declared metadata only for selected files.

Clippy uses the configured Cargo tool role. `[clippy].macos_features` defaults
to empty; Kithara selects its Apple feature in config. Locked offline consumers
need no adjacent Kithara checkout once inputs are prepared.

Project settings come from optional `.config/xtask.toml`, parsed once into the
context. Projects put custom sections under `[ext.*]` and register deep stages.
External tools use `[tools.<role>]` paths. Quality Lab keeps a separate required
`.config/quality-lab.toml` so heavyweight analyzers stay out of fast lint. See
[crate contracts](https://github.com/zvuk/kithara/wiki/kithara-devtools) for
schema ownership rules.

### Workspace plugins

`run_with_plugins(&command, &ctx, &registry)` accepts explicit project policy.
`PluginRegistry::add_check(namespace, check)` registers a
`kithara_devtools_ratchet::Check`; `run` uses an empty registry. Plugins join
filters, strict thresholds, baselines, autofix dispatch, and verdict caching.
Schemas validate before checks run, with unique IDs per namespace.

A plugin with settings implements `validate_config` using `Thresholds::parse`
and `#[serde(default, deny_unknown_fields)]`. The default schema accepts no
fields.

`set_platform_targets` installs a `PlatformTargetResolver` for test attributes
and Apple cfg syntax. Platform selection without a resolver fails; ordinary test
commands need none. Kithara registers its resolver in `xtask` using
`kithara-test-args` with `discovery`. Disabling `lint` excludes
`kithara-devtools-arch`; disabling defaults excludes the command facade and
`syn`.

### Test selection

Draft scope admits configured Cargo/libtest suites as whole commands, retaining
their package, profile and test-name selection. Nextest lanes apply the exact
draft filter. An explicit `--narrow` still requires a nextest runner.

### AST configuration

AST rules live in the caller's `sgconfig.yml` (`ruleDirs` and `utilDirs`). This
crate runs checks with no embedded rules; Kithara stores rules in
`.config/ast-grep`.

Default scope follows Cargo targets and modules; `Ctx::new` scans its root
without Cargo metadata. Explicit paths override defaults.
`[ast-grep].default_roots` owns the AST domain, and `[lint_exclude]` owns
exclusions.

`scan_all_rules` and `metadata.scan_all: true` select the union of unfiltered
rules from native config. Unknown or duplicate IDs fail explicitly. Strict mode
promotes warnings while keeping errors and fix safeguards. External consumers
prepare canonical rule exports with provenance and pass exact revisions and
pins.

## Key Types

`CoreCommand` groups shared commands into four families:

- **Hygiene** - formatting, typo, ast-grep, and manifest checks, orphan
  detection, and `arch`, `style`, and `idioms` lint namespaces. *(feature
  `lint`)*
- **Analysis** - Rust type and behavior similarity, parallel chains, workspace
  health, public-surface diffs, feature-powerset checks, and quality reports.
  Also runs opt-in Quality Lab analyzers.
- **Execution** - workspace tests, performance pipelines, baseline comparison,
  and repeated-test runs with artifact checks.
- **Reporting** - LOD-controlled Mermaid architecture views *(feature `viz`)*.
  Also consolidates CI quality artifacts into one Markdown report.

Command names, flags, and output contracts live in `justfile`, `.config/just/`,
and [`../../docs/guides/tooling.md`](../../docs/guides/tooling.md). Run
`just tooling xtask --help` to list the surface.

## Features

- `commands` (default through `lint` and `viz`) - command facade, context, plugin
  registry, and re-exports. Uses derive-based parsing dependencies.
- `lint` (default) - syn-based `arch`, `style`, and `idioms` lint family.
- `viz` (default) - architecture visualization.

Architecture runtime scenarios use `kithara-devtools-trace-format` for records
and JSONL writing. Importing, correlation, matching, and rendering stay in
devtools.

`lint` and `viz` imply `commands`. `--no-default-features --features commands`
excludes lint and visualization. With all features off, this facade exports no
command APIs and drops `kithara-devtools-arch` and `syn`.
