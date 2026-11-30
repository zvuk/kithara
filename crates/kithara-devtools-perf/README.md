<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-perf.svg)](https://crates.io/crates/kithara-devtools-perf)
[![docs.rs](https://docs.rs/kithara-devtools-perf/badge.svg)](https://docs.rs/kithara-devtools-perf)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-perf

Performance suite execution, benchmark dispatch/pre-flight, slow-test ranking, and baseline comparison.

## Usage

Consumed by `kithara-devtools` (`just perf` and `just perf compare`).

```rust,no_run
use clap::Parser;
use kithara_devtools_context::Ctx;
use kithara_devtools_perf::{PerfArgs, run};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    perf: PerfArgs,
}

let cli = Cli::try_parse_from(["perf", "bench"])?;
let ctx = Ctx::load()?;
run(&cli.perf, &ctx)?;
# Ok::<(), anyhow::Error>(())
```

## Key Types

- `PerfArgs` and `run`: CLI arguments and execution entry point for performance suites.
- `compare::PerfCompareArgs`: Arguments for allocation-regression comparisons.
