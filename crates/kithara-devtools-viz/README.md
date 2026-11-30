<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-viz.svg)](https://crates.io/crates/kithara-devtools-viz)
[![docs.rs](https://docs.rs/kithara-devtools-viz/badge.svg)](https://docs.rs/kithara-devtools-viz)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-viz

Static and runtime architecture graph builder, LOD projection exporter, and Mermaid renderer for `just arch viz`.

## Usage

Consumed by `kithara-devtools` under the `viz` feature.

```rust,no_run
use clap::Parser;
use kithara_devtools_context::Ctx;
use kithara_devtools_viz::{VizArgs, run};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    viz: VizArgs,
}

let cli = Cli::try_parse_from(["viz"])?;
let ctx = Ctx::load()?;
run(&cli.viz, &ctx)?;
# Ok::<(), anyhow::Error>(())
```

## Key Types

- `VizArgs`: CLI arguments for crate/module selection, LOD depth, and runtime tracing.
- `run`: Executes architecture graph extraction and report generation for a workspace `Ctx`.
