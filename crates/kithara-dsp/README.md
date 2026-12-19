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

No kernel panics. `Biquad::new` and `Fft::new` allocate. Off Apple,
`Fft::spectrum` and `ShortTime::new` also allocate complex FFT work planes.
Delay lines, autocorrelation, minimum windows, real FFT planes, and
short-time buffers use `kithara-bufpool`. The `spectrum` feature gates the FFT
and short-time resynthesis.

`filter::Crossover` prepares LR4 split and allpass state off the audio thread.

Typed layout ops (`append_interleaved`, `deinterleave_channels_into_at`,
`interleave_into`) consume checked `kithara-signal` views. Signal owns shape;
DSP owns conversion and kernels. Layout uses scalar, SIMD, and Apple routes.
Stereo uses pair kernels; wider SIMD uses 4x4 transposes. Feature `routes`
exposes the measured forms.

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

<table>

<tr><th>Item</th><th>Role</th></tr>

<tr><td><code>deinterleave_variable</code></td><td>One interleaved slice into planar channels; <code>fast_interleave</code>'s signature for <code>f32</code></td></tr>

<tr><td><code>interleave_into</code></td><td>A checked planar view into caller-owned interleaved storage, without a slice of plane references</td></tr>

<tr><td><code>deinterleave_channel_major</code></td><td>One interleaved slice into every plane of one strided channel-major slice</td></tr>

<tr><td><code>sanitize</code></td><td>Zeroes NaN, +/-infinity, subnormals, and -0.0 in place</td></tr>

<tr><td><code>downmix</code></td><td>Averages interleaved frame channels to mono. Stereo uses a pair kernel; wider frames sum and scale by <code>1/N</code>.</td></tr>

<tr><td><code>last_loud</code></td><td>Last sample index above a magnitude limit, using native SIMD</td></tr>

<tr><td><code>sum_squares</code></td><td>Sum of slice squares; empty slice returns <code>+0.0</code></td></tr>

<tr><td><code>sine_f64</code></td><td>Double-precision sine over [0, TAU) and arbitrary angles; uses vvsin on Apple and scalar f64::sin elsewhere</td></tr>

<tr><td><code>filter::Biquad</code></td><td>Cascaded planar biquad sections. <code>new</code> allocates; <code>retune</code>, <code>process</code>, <code>settle</code>, and <code>copy_state</code> do not. Silence resets state.</td></tr>

<tr><td><code>filter::SvfDesign</code></td><td>Checked LP/HP fixed-cutoff design; <code>StateVariableFilter::process_fixed</code> runs prepared gains</td></tr>

<tr><td><code>filter::AllPassCascade</code></td><td>Normalized first-order all-pass stages with output feedback and per-frame cutoffs. Moving cutoffs never add energy. Residuals at or below -120 dBFS clear history without allocating.</td></tr>

<tr><td><code>filter::decay_frames</code></td><td>Geometric decay count from unit amplitude at the largest SVF pole radius</td></tr>

<tr><td><code>filter::Coefficients</code></td><td>Re-exported <code>biquad</code> RBJ cookbook designs (<code>Type</code>, <code>Hertz</code>, <code>Errors</code>)</td></tr>

<tr><td><code>filter::Crossover</code></td><td>Planar LR4/allpass state; <code>split</code> writes ascending bands. Reset and rate changes clear history without allocating.</td></tr>

<tr><td><code>interp::interpolate</code></td><td>Interpolates a window using <code>interp::Interpolation</code> (linear, quadratic, Hermite, Watte). Out-of-bounds positions return an error and keep output unchanged.</td></tr>

<tr><td><code>interp::interpolate_frame</code></td><td>Interpolates the shared channel prefix of two frames with an f64 fraction; integer phase copies exact bits</td></tr>

<tr><td><code>interp::weighted_frames</code></td><td>Accumulates checked frame offsets and f64 weights into caller scratch without allocating; invalid shapes keep output unchanged</td></tr>

<tr><td><code>interp::RateRamp</code></td><td>Linear read-rate ramp; computes block positions in closed form and lands on target exactly</td></tr>

<tr><td><code>spectrum::FftLen</code></td><td>FFT length <code>f * 2^n</code> with <code>f</code> in {1, 3, 5, 15} and <code>n &gt;= 4</code></td></tr>

<tr><td><code>spectrum::Fft</code></td><td>Real FFT of a Hann-windowed frame into a <code>Spectrum</code> of <code>N/2 + 1</code> unscaled bins. Short frames zero-pad. <code>inverse</code> writes an unwindowed frame. <code>new</code> allocates; <code>spectrum</code> uses pool planes (allocating complex ones off Apple); <code>forward</code> and <code>inverse</code> allocate nothing.</td></tr>

<tr><td><code>spectrum::ShortTime</code></td><td>Mono spectral edits with periodic Hann windows and hop <code>N/4</code>. Latency is <code>N</code> frames. Stream buffers use pool memory; <code>process</code> and <code>reset</code> allocate nothing.</td></tr>

<tr><td><code>spectrum::prediction_difference</code></td><td>Complex spectral difference from two previous spectra; no transcendentals or allocation</td></tr>

<tr><td><code>spectrum::Autocorrelation</code></td><td>Unbiased frame autocorrelation over lags <code>0..N</code>; <code>new</code> uses pool padding, <code>process</code> allocates nothing</td></tr>

<tr><td><code>delay::DelayLine</code></td><td>Planar frame history with one cursor, read before write at <code>Tap</code> <code>1..=capacity</code>. Integer or fractional spans stay within capacity. <code>read_modulated</code> reads per-frame delays. <code>new</code> uses pool memory; <code>read</code>, <code>write</code>, and <code>reset</code> never allocate.</td></tr>

<tr><td><code>delay::DelayDiffuser</code></td><td>Freeverb diffusion on prepared delay storage; <code>retime</code> changes taps within capacity without allocating</td></tr>

<tr><td><code>fade::FadeCurve</code></td><td>Re-exported firewheel fade curve</td></tr>

<tr><td><code>param::*</code></td><td>Re-exported firewheel parameter smoother, smoothing filter, and A/B mix</td></tr>

</table>

## Integration

The shared kernel layer built on `kithara-signal` and sitting under
`kithara-resampler`, `kithara-decode`, `kithara-effects`, `kithara-warp`, and
the analysis crates.
The backend is chosen at compile time; on x86 the SIMD level is detected once
per process.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-dsp) for detailed contracts, invariants, and internals.
