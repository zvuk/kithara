<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-arch.svg)](https://crates.io/crates/kithara-devtools-arch)
[![docs.rs](https://docs.rs/kithara-devtools-arch/badge.svg)](https://docs.rs/kithara-devtools-arch)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-arch

Declarative architectural fitness checks for workspace layering, module density, canonical types, and dependency direction.

## Usage

Invoked by `kithara-devtools` under `lint arch` (`just lint arch`).

```sh
just lint arch
just lint arch --path crates/kithara-play/src
just lint arch --fix --apply
```

Prints deny/warn/regression counts against `.config/arch/baseline.toml` and exits non-zero on new violations.

### Configurable Level 1 checks

These checks are disabled by empty configuration. Add policy to
`.config/arch/thresholds.toml`:

```toml
[dep_quarantine]
quarantined = ["runtime"]
allowed_crates = ["platform"]

[[dep_boundaries.rules]]
crates = ["domain"]
forbidden = ["adapter"]

[forbidden_sites]
patterns = ["LegacyRuntime::new"]
allowed_files = ["crates/platform/src/runtime.rs"]

[build_script_hygiene]
forbidden_inputs = ["REVISION_ID"]
require_rerun_directive = true
```

Quarantine checks direct normal dependency declarations, including renamed,
optional and target-specific dependencies. Build and dev dependencies are
excluded. `allowed_crates` and `exempt_crates` identify packages by Cargo name.
Boundaries follow the resolved transitive normal-dependency graph.

Source patterns are literal fragments outside test-only code and trailing line
comments. Source exemptions use exact workspace-relative paths or Cargo package
names. Build-script rules inspect declared Cargo build targets; rerun enforcement
requires a top-level `println!` directive before an early `return` or `?`.
`forbidden_inputs` are literal source fragments. Build-script findings retain
compile-time paths excluded from runtime linting.

## Key Types

- `ArchArgs`: CLI flags for `lint arch`.
- `run`: Executes configured architectural checks against a workspace `Ctx`.
- `redundant_accessor_keys`: Computes redundant public-field accessor keys used across lint checks.
