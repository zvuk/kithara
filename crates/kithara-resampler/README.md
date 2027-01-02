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

- `resample-rubato` - Rubato; the algorithm is chosen by `rubato::RubatoConfig`.
- `resample-glide` - Glide: fixed ratio, variable ratio, and gliding between
  ratios (`glide::GlideConfig`), on `kithara-dsp` kernels.
- Apple AudioConverter on macOS and iOS.

The backend is part of the type at the call site (`B: ResamplerBackend`);
nothing picks a default or substitutes another backend at run time. Hot paths
use caller buffers or scratch from the caller's `PoolRegion`.

## Usage

### Native formats and response

| Backend | PCM input and output | Rate control | Reported delay at 48 to 24 kHz |
| --- | --- | --- | --- |
| Apple AudioConverter on macOS and iOS | Planar f32 | Fixed | 0 frames |
| Rubato High sinc | f32 or f64 | Fixed | 64 frames |
| Rubato FFT | f32 or f64 | Fixed | 16, 32 or 64 frames for 127, 256 or 511 input frames |
| Glide | Raw f32 or typed float and integer PCM | Fixed, variable and glide | 0 buffered frames |

Each binding accepts one representation and reports its precision and
internal dither state (`supports_precision`, `dither_state`,
`validate_route`). Apple rejects f64. Apple and Rubato reject integer
PCM and variable rates. Preparation rejects backends that narrow
arithmetic precision or apply unpermitted internal dither under
`DitherRoute::Forbidden` or `DitherRoute::DeviceEdge`. Use an explicit
conversion at the caller when a format change is acceptable.

The response tests use a 1.5 kHz pass tone and an 18 kHz stop tone at
48 to 24 kHz. Apple and Rubato must keep pass power in [0.48, 0.52)
and stop power below one millionth of pass power. Rubato High uses
256 taps, 256 phases, a Blackman-Harris squared window, a 0.95 cutoff
and cubic interpolation. Glide uses quadratic interpolation and a
second-order low-pass filter at 90% of the output Nyquist frequency
for this ratio. Its i64 test requires pass power in [0.49, 0.51)
and stop power below 2% of pass power. Buffered delay excludes filter
phase shift.

The heap checks measure Rust allocations during conversion. They exclude
native AudioConverter allocations. The Glide read benchmarks compare the
same positions in f32 and typed f64 windows. The `rubato_sinc_128` read
benchmarks compare Rubato `ScalarInterpolator` against `make_interpolator`
dispatch on identical 128-tap Blackman-Harris squared coefficients. The
separate weighted sinc cases measure DSP kernels. Measuring the Warp
shipping read call site belongs in `kithara-warp`.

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
    assert_eq!(processed.first(), 63);
    assert!(processed.second() > 0);
    assert!(output[..processed.second()].iter().all(|s| s.is_finite()));
    Ok(())
}
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-resampler) for the backend contract, allocation contract, and
decoder integration rules.
