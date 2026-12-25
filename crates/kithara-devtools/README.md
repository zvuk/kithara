<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools.svg)](https://crates.io/crates/kithara-devtools)
[![docs.rs](https://docs.rs/kithara-devtools/badge.svg)](https://docs.rs/kithara-devtools)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools

Reusable, config-driven command core for cached xtask tooling, run with `just tooling xtask`.
Shared commands stay here so each workspace keeps only project-specific commands in `xtask`.

## Usage

```sh
just lint fast
just test
just tooling xtask --help
```

Load another workspace manifest with `Ctx::load_from_manifest(&manifest_path)` and pass it to `run`.
Register project checks with `run_with_plugins(&command, &ctx, &registry)` and `PluginRegistry::add_check`.
Project policy lives in optional `.config/xtask.toml`, and AST rules live in the caller's `sgconfig.yml`.
See [tooling](../../docs/guides/tooling.md) for the command surface.

## Features

- `commands` (default through `lint` and `viz`) - command facade, context, and plugin registry.
- `lint` (default) - syn-based `arch`, `style`, and `idioms` checks.
- `viz` (default) - Mermaid architecture views.

With `--no-default-features --features commands`, lint and visualization stay excluded.
With all features off, this crate exports no command APIs and drops `kithara-devtools-arch` and `syn`.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-devtools) for schema and ownership rules.
