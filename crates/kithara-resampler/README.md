<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-resampler.svg)](https://crates.io/crates/kithara-resampler)
[![docs.rs](https://docs.rs/kithara-resampler/badge.svg)](https://docs.rs/kithara-resampler)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-resampler

Sample-rate conversion backends behind one `ResamplerBackend` trait:

- `resample-rubato` — Rubato; the algorithm is chosen by `rubato::RubatoConfig`.
- `resample-glide` — Glide: fixed ratio, variable ratio, and gliding between
  ratios (`glide::GlideConfig`), on `kithara-dsp` kernels.
- Apple AudioConverter on macOS and iOS.

The backend is part of the type at the call site (`B: ResamplerBackend`);
nothing picks a default or substitutes another backend at run time. Hot paths
use caller buffers or scratch from the caller's `PoolRegion`.

## Usage

Enable the backend feature you instantiate (`resample-glide` for `GlideBackend`,
or `resample-rubato` for `RubatoBackend`).

```rust
use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_resampler::{
    Resampler, ResamplerConfig, ResamplerMode, ResamplerOptions, ResamplerSettings,
    create_resampler, glide::GlideBackend,
};

#[derive(Pool)]
struct ResamplerPools {
    samples: PoolSlot<f32>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pools = ResamplerPools::builder(OverallBudget(16 * 1024 * 1024))
        .samples(PoolConfig::builder().max_buffers(16).build())
        .build()?;
    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::MIN)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(96_000).expect("non-zero"),
            target_sample_rate: NonZeroU32::new(48_000).expect("non-zero"),
        })
        .options(ResamplerOptions::builder().chunk_size(64).build())
        .pools(pools)
        .build();
    let config = ResamplerConfig::builder()
        .backend(GlideBackend::new())
        .settings(settings)
        .build();

    let mut resampler = create_resampler(&config)?;
    let input = vec![0.5_f32; 64];
    let mut output = vec![0.0_f32; resampler.output_frames_next()];
    let processed = resampler.process_into_buffer(&[&input], &mut [&mut output])?;
    assert_eq!(processed.first(), 64);
    assert!(processed.second() > 0);
    assert!(output[..processed.second()].iter().all(|s| s.is_finite()));
    Ok(())
}
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-resampler) for the backend contract, allocation contract, and
decoder integration rules.
