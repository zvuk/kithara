<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-style.svg)](https://crates.io/crates/kithara-devtools-style)
[![docs.rs](https://docs.rs/kithara-devtools-style/badge.svg)](https://docs.rs/kithara-devtools-style)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-style

Workspace style fitness checks covering comment hygiene, doc size, dead doc references, const locality, declaration ordering, and README shape.

## Usage

Invoked by `kithara-devtools` under `lint style` (`just lint style`).

```sh
just lint style
just lint style --check doc_examples
just lint style --fix
```

Prints deny/warn/regression counts across style checks (`doc_examples`, `doc_staleness`, `doc_size`, formatting) against `.config/style/baseline.toml`.

`platform_cfg` checks workspace Rust sources for stacked test gates, related
scattered gates, and trivial target-file extractions. Its default scan includes
`crates/`, `tests/`, and `xtask/`, including build scripts, benches, and examples,
without a path allowlist. Explicit crate or path selections remain scoped.
It keeps combined test predicates, inline platform units, isolated helpers,
and platform facades.

### README policy

`readme_shape` is disabled until `include_globs` selects documents in
`.config/style/thresholds.toml`. Selected tracked READMEs must belong to one Cargo package,
use its name as their title, and state their role before the first section.
Branding and badge rules are opt-in:

```toml
[readme_shape]
include_globs = ["packages/*/README.md"]
sections = ["Usage", "Features"]
header_marker = "project-logo.svg"
registry_badges = true
license_badge = true
portable_header = true
```

An empty `sections` list leaves section names and ordering unrestricted.
`header_marker` requires a literal preamble fragment. Registry badges follow the
package's publish setting; license badges match its manifest license.
`portable_header` rejects parent-directory links in the preamble. Omit these
options to leave external projects free of repository branding requirements.

## Key Types

- `StyleArgs`: CLI arguments for `lint style`.
- `run`: Evaluates style rules and optional `--fix` rewrites against a workspace `Ctx`.
