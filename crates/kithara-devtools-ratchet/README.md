<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-devtools-ratchet.svg)](https://crates.io/crates/kithara-devtools-ratchet)
[![docs.rs](https://docs.rs/kithara-devtools-ratchet/badge.svg)](https://docs.rs/kithara-devtools-ratchet)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-devtools-ratchet

Shared syntax parsing, workspace source walking, exclusion filters, comment-preserving autofix rewriting, verdict caching, and ratchet baseline diffing for lint crates.

## Usage

Consumed by lint and analysis crates (`kithara-devtools-arch`, `kithara-devtools-idioms`, `kithara-devtools-style`, `kithara-devtools-similarity`, `kithara-devtools-quality`, `kithara-devtools-viz`).

```rust
use kithara_devtools_ratchet::violation::{Severity, Violation};

let violation = Violation::deny("doc_examples", "demo", "missing usage example");
assert_eq!(violation.severity, Severity::Deny);
```

## Key Types

- `baseline::Baseline` and `baseline::RatchetDiff`: Persistent violation baselines and delta evaluation.
- `scan::Scan`: Single-walk source and digest cache shared across checks.
- `fix::SourceRewriter`: Comment-preserving source edit engine.
- `verdict_cache::VerdictCache`: Per-file persistent check verdict cache.
- `violation::Violation` and `violation::Severity`: Uniform lint diagnostic model.
