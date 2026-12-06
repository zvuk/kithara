<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-quality.svg)](https://crates.io/crates/kithara-devtools-quality)
[![docs.rs](https://docs.rs/kithara-devtools-quality/badge.svg)](https://docs.rs/kithara-devtools-quality)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-quality

Quality assessment synthesis, Quality Lab analyzer integration, LCOM4 cohesion metrics, and CI quality report rendering.

## Usage

Consumed by `kithara-devtools` (`just quality` and `just ci report`).

```sh
just quality assess
just quality lab list
just quality lab run audio-callback-tails
just ci report --artifacts target/ci-artifacts
```

Prints assessment scores, available Quality Lab analyzers/budgets (or runs the native macOS `audio-callback-tails` USDT/DTrace collector, failing non-zero on findings or unavailable collection), or the consolidated Markdown CI report path.

## Key Types

- `QualityCommand`: Subcommands for quality assessment, summary, lab runs, and test audits.
- `CiReportArgs`: CLI arguments for `ci report` artifact aggregation.
- `assessment::AssessArgs`: Arguments controlling evidence collection depth and profile.
- `lab::LabCommand`: Heavyweight external analyzer runner interface.
