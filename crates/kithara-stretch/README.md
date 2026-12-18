<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-stretch.svg)](https://crates.io/crates/kithara-stretch)
[![docs.rs](https://docs.rs/kithara-stretch/badge.svg)](https://docs.rs/kithara-stretch)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-stretch

Time-stretch engines behind one `ElasticEngine` contract. Each engine reports
its frame limits, latency, and whether it supports rate change and key lock
(`ElasticCapabilities`, `BackendCapabilities`), so callers plan against
capabilities rather than a library name.

- `stretch-signalsmith` (default) — Signalsmith Stretch, key lock, native only.
- `stretch-bungee` — Bungee, key lock, native only.
- `stretch-glide` — selector for Warp's pure-Rust varispeed adapter, also on wasm.
- `stretch-identity` — copies samples at unity rate.

`kithara-warp` owns engine selection and the Glide resampler adapter. With key
lock off, its `build_varispeed_engine` changes duration and pitch together.

## Usage

```rust
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_stretch::{ElasticConfig, ElasticEngine, ElasticRequest, backends::SignalsmithElastic};

#[derive(Pool)]
struct StretchPools {
    samples: PoolSlot<f32>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pools = StretchPools::builder(OverallBudget(8 * 1024 * 1024)).samples(PoolConfig::builder().max_buffers(16).build()).build()?;
    let config = ElasticConfig::builder()
        .pools(pools).sample_rate(48_000).channels(2).max_source_frames(512).max_output_frames(512).build()?;
    let mut engine = SignalsmithElastic::prepare(config)?;

    // Feed 128 stereo frames (256 samples) stretched across 256 output frames (512 samples).
    let source: Vec<f32> = (0..128).flat_map(|i| { let s = (i as f32 * 0.1).sin(); [s, s] }).collect();
    let mut output = vec![0.0_f32; 256 * 2];
    engine.process(ElasticRequest::new(128, 256)?, &source, &mut output)?;

    let mut tail = vec![0.0_f32; 512 * 2];
    let drain = engine.flush(&mut tail)?;
    assert!(output.iter().chain(&tail).all(|s| s.is_finite()));
    assert!(output.iter().any(|s| s.abs() > 0.0) || drain.frames() > 0);
    Ok(())
}
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-stretch) for the backend contract and wasm notes.
