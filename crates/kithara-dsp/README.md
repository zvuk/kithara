<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-dsp.svg)](https://crates.io/crates/kithara-dsp)
[![docs.rs](https://docs.rs/kithara-dsp/badge.svg)](https://docs.rs/kithara-dsp)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-dsp

SIMD kernels over planar `f32` audio: interleave, deinterleave, downmix,
filters, envelopes, interpolation, delay lines, real FFT, and short-time
resynthesis. Apple builds use Accelerate; other targets use `fearless_simd`.

No kernel panics. `Biquad::new` and opaque `Fft::new` plans allocate. Delay
lines, autocorrelation, minimum windows, all FFT work planes, and short-time
buffers use `kithara-bufpool`. Feature `spectrum` gates FFT and short-time
resynthesis. `filter::Crossover` prepares LR4 split and allpass state off the
audio thread.

Typed layout ops (`append_interleaved`, `deinterleave_channels_into_at`,
`interleave_into`) consume checked `kithara-signal` views. Signal owns shape;
DSP owns conversion and kernels. Layout uses scalar, SIMD, and Apple routes.
Stereo uses pair kernels; wider SIMD uses 4x4 transposes. Feature `routes`
exposes measured forms.

## Usage

```rust
use std::num::NonZeroU32;

use kithara_signal::{AudioSpec, FrameCount, InterleavedView};

let samples = [1.0_f32, -1.0, 2.0, -2.0, 3.0, -3.0];
let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("non-zero rate"));
let source = InterleavedView::new(&samples, spec, FrameCount::new(3)).expect("three stereo frames");
let (mut left, mut right) = ([0.0; 3], [0.0; 3]);
kithara_dsp::deinterleave_channels_into_at(source, &mut [&mut left, &mut right], 0)
    .expect("destinations fit");
assert_eq!((left, right), ([1.0, 2.0, 3.0], [-1.0, -2.0, -3.0]));

let mut samples = [f32::NAN, 0.5];
kithara_dsp::sanitize(&mut samples);
assert_eq!(samples, [0.0, 0.5]);
```

## Key Types

| Item | Role |
| --- | --- |
| `deinterleave_variable` | Interleaved slice into planar channels; `fast_interleave` `f32` signature |
| `interleave_into` | Checked planar view into caller storage, without plane references |
| `deinterleave_channel_major` | Interleaved slice into every plane of one strided channel-major slice |
| `sanitize` | Zeroes NaN, +/-infinity, subnormals, and -0.0 in place |
| `downmix` | Averages interleaved frame channels to mono. Stereo uses a pair kernel; wider frames sum and scale by `1/N`. |
| `last_loud` | Last sample index above a magnitude limit, using native SIMD |
| `sum_squares` | Sum of slice squares; empty slice returns `+0.0` |
| `sine_f64` | f64 sine over [0, TAU) and arbitrary angles; vvsin on Apple, `f64::sin` elsewhere |
| `filter::Biquad` | Cascaded planar biquad sections. `new` allocates; `retune`, `process`, `settle`, and `copy_state` do not. Silence resets state. |
| `filter::SvfDesign` | Checked LP/HP fixed-cutoff design; `StateVariableFilter::process_fixed` runs prepared gains |
| `filter::SvfBand` | Checked bell or shelf; `raised` gives the design for a gain in dB, cheap enough for each frame of a glide |
| `filter::AllPassCascade` | Normalized first-order all-pass stages with feedback and per-frame cutoffs. Moving cutoffs never add energy. Residuals at or below -120 dBFS clear history without allocating. |
| `filter::decay_frames` | Geometric decay count from unit amplitude at the largest SVF pole radius |
| `filter::Coefficients` | Re-exported `biquad` RBJ cookbook designs (`Type`, `Hertz`, `Errors`) |
| `filter::Crossover` | Planar LR4/allpass state; `split` writes ascending bands. Reset and rate changes clear history without allocating. |
| `interp::interpolate` | Window interpolation with `interp::Interpolation` (linear, quadratic, Hermite, Watte). Out-of-bounds positions return an error and keep output unchanged. |
| `interp::interpolate_frame` | Shared channel prefix of two frames with an f64 fraction; integer phase copies exact bits |
| `interp::weighted_frames` | Accumulates checked offsets and f64 weights into caller scratch; no allocation; invalid shapes keep output unchanged |
| `interp::RateRamp` | Linear read-rate ramp; computes block positions in closed form and lands on target exactly |
| `spectrum::FftLen` | FFT length `f * 2^n` with `f` in {1, 3, 5, 15} and `n >= 4` |
| `spectrum::Fft` | Real FFT of a Hann-windowed frame into a `Spectrum` of `N/2 + 1` unscaled bins. Short frames zero-pad. `inverse` writes an unwindowed frame. `new` prepares opaque plans. `spectrum` takes the symmetric window and all work planes from the region. `forward` and `inverse` allocate nothing. |
| `spectrum::ShortTime` | Mono spectral edits with periodic Hann windows and hop `N/4`. Latency is `N` frames. Stream buffers use pool memory; `process` and `reset` allocate nothing. |
| `spectrum::prediction_difference` | Complex spectral difference from two previous spectra; no transcendentals or allocation |
| `spectrum::Autocorrelation` | Unbiased frame autocorrelation over lags `0..N`; `new` uses pool padding, `process` allocates nothing |
| `delay::DelayLine` | Planar frame history with one cursor, read before write at `Tap` `1..=capacity`. Integer or fractional spans stay within capacity. `read_modulated` reads per-frame delays. `new` uses pool memory; `read`, `write`, and `reset` never allocate. |
| `delay::DelayDiffuser` | Freeverb diffusion on prepared delay storage; `retime` changes taps in capacity, no allocation |
| `fade::FadeCurve` | Re-exported firewheel fade curve |
| `param::*` | Re-exported firewheel parameter smoother, smoothing filter, and A/B mix |

## Integration

Layer on `kithara-signal`, under `kithara-resampler`, `kithara-decode`,
`kithara-effects`, `kithara-warp`, and analysis crates. Compile time chooses
the backend; x86 detects SIMD level once per process.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-dsp).
