<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-stress.svg)](https://crates.io/crates/kithara-devtools-stress)
[![docs.rs](https://docs.rs/kithara-devtools-stress/badge.svg)](https://docs.rs/kithara-devtools-stress)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-stress

Repeated stress-lane execution, system/pressure telemetry, evidence correlation, and Markdown report generation.

## Usage

Consumed by `kithara-devtools` and `xtask` (`just test stress`, `just ci stress`, `just ci stress-report`).

```rust,no_run
use clap::Parser;
use kithara_devtools_context::Ctx;
use kithara_devtools_stress::{StressCommand, run_command};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: StressCommand,
}

let cli = Cli::try_parse_from(["stress", "run"])?;
let ctx = Ctx::load()?;
run_command(&cli.command, &ctx)?;
# Ok::<(), anyhow::Error>(())
```

## Key Types

- `StressCommand`: Top-level CLI subcommand for local and CI stress runs.
- `report::StressReportArgs`: Arguments controlling JUnit/inventory stress report rendering.
