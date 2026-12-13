<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-dsp.svg)](https://crates.io/crates/kithara-dsp)
[![docs.rs](https://docs.rs/kithara-dsp/badge.svg)](https://docs.rs/kithara-dsp)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-dsp

SIMD kernels over planar `f32` audio: interleave and deinterleave, downmix,
biquad and FIR filters, envelopes, fractional-position interpolation, delay
lines, and a real FFT with spectral helpers. Apple builds use Accelerate, other
targets `fearless_simd` at the best level the CPU supports.

No kernel panics. Only constructors allocate (`Biquad::new`, `Fft::new`, and
`Fft::spectrum` off Apple); delay lines, autocorrelation, the lookahead
minimum window, and FFT planes take their memory from the caller's
`kithara-bufpool` region. The FFT builds only
with the `spectrum` feature.

`filter::Crossover` prepares LR4 split and allpass state off the audio thread.

Typed layout operations (`append_interleaved`, `deinterleave_channels_into_at`,
`interleave_into`) consume the checked views and buffers owned by
`kithara-signal`. Signal owns shape and storage; DSP owns conversion and kernels.
Layout uses the shared route table with scalar, SIMD and Apple platform forms.
Stereo uses the pair kernels; wider SIMD layouts use 4x4 transposes with bounded
frame/channel tails. The `routes` feature exposes the measured forms.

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

<tr><td><code>sanitize</code></td><td>Zeroes NaN, ±infinity, subnormals and −0.0 in place</td></tr>

<tr><td><code>downmix</code></td><td>Averages the channels of each whole interleaved frame into one mono sample; two channels run the pair kernel, more channels sum the frame and scale by <code>1/N</code>, bit-identical to that scalar formula</td></tr>

<tr><td><code>last_loud</code></td><td>Last sample index with magnitude above a limit, through the native SIMD backend</td></tr>

<tr><td><code>sum_squares</code></td><td>Sum of the squares of a slice; an empty slice is <code>+0.0</code></td></tr>

<tr><td><code>sine_f64</code></td><td>Vectorized double-precision sine over [0, TAU) and arbitrary angles; uses vForce vvsin on Apple and scalar f64::sin elsewhere</td></tr>

<tr><td><code>filter::Biquad</code></td><td>Biquad sections in cascade over planar channels; <code>new</code> allocates, <code>retune</code>, <code>process</code>, <code>settle</code> and <code>copy_state</code> do not, and silence resets the state</td></tr>

<tr><td><code>filter::SvfDesign</code></td><td>Checked LP/HP fixed-cutoff design and its strict cutoff ceiling; <code>StateVariableFilter::process_fixed</code> runs prepared gains without carrying policy</td></tr>

<tr><td><code>filter::AllPassCascade</code></td><td>Normalized first-order all-pass stages in series per channel with output feedback and one cutoff per frame and channel; moving cutoffs never add energy, a silent residual at or below −120 dBFS clears the history, and nothing allocates</td></tr>

<tr><td><code>filter::decay_frames</code></td><td>Geometric decay count from unit amplitude at the largest pole radius of a prepared SVF design</td></tr>

<tr><td><code>filter::Coefficients</code></td><td>The <code>biquad</code> crate's RBJ cookbook designs (with <code>Type</code>, <code>Hertz</code> and <code>Errors</code>), re-exported as the one import path</td></tr>

<tr><td><code>filter::Crossover</code></td><td>Planar LR4/allpass state; <code>split</code> writes ascending bands of channel planes; reset and rate changes clear history without allocation</td></tr>

<tr><td><code>interp::interpolate</code></td><td>Reads a window at fractional positions with an <code>interp::Interpolation</code> method (linear, quadratic, Hermite, Watte); a position outside the window is an error and leaves the output untouched</td></tr>

<tr><td><code>interp::interpolate_frame</code></td><td>Interpolates the common channel prefix of two resolved frames with a separate f64 fraction; integer phase copies exact bits, including signed zero</td></tr>

<tr><td><code>interp::weighted_frames</code></td><td>Accumulates checked frame offsets and f64 weights in tap order into caller-owned f64 scratch, without fusion, normalization or allocation; invalid shapes leave output untouched</td></tr>

<tr><td><code>interp::RateRamp</code></td><td>Read rate moving linearly to a target; places a block of positions in closed form and lands on the target exactly</td></tr>

<tr><td><code>spectrum::FftLen</code></td><td>An FFT length <code>f·2ⁿ</code>, <code>f</code> in {1, 3, 5, 15}, <code>n ≥ 4</code>: the lengths vDSP's real DFT runs, held on every backend</td></tr>

<tr><td><code>spectrum::Fft</code></td><td>Real FFT of a Hann-windowed frame into a <code>Spectrum</code> of <code>N/2 + 1</code> unscaled bins; a short frame is zero-padded; <code>new</code> allocates, <code>spectrum</code> takes its sample planes from the caller's pool region and, off Apple, allocates the complex ones, <code>forward</code> does neither</td></tr>

<tr><td><code>spectrum::prediction_difference</code></td><td>Complex spectral difference from caller-owned history of the two previous spectra; vector arithmetic without transcendentals and no allocation</td></tr>

<tr><td><code>spectrum::Autocorrelation</code></td><td>Unbiased autocorrelation of a frame over lags <code>0..N</code>; <code>new</code> takes its zero padding from the caller's pool region, <code>process</code> does not allocate</td></tr>

<tr><td><code>delay::DelayLine</code></td><td>Planar frame history with one cursor for every channel, read before each write at a <code>Tap</code> of <code>1..=capacity</code> frames, integer or as the chord toward the older frame, in spans no longer than the delay; <code>read_modulated</code> reads per-frame modulated delays; <code>new</code> takes the history from the caller's pool region, <code>read</code>, <code>write</code> and <code>reset</code> do not allocate</td></tr>

<tr><td><code>delay::DelayDiffuser</code></td><td>Freeverb-form diffusion on prepared delay storage; <code>retime</code> changes the tap within that capacity without allocation or clearing history</td></tr>

<tr><td><code>fade::FadeCurve</code></td><td>firewheel's fade curve, re-exported as the one import path</td></tr>

<tr><td><code>param::*</code></td><td>firewheel's parameter smoother, smoothing filter and A/B mix, re-exported as the one import path</td></tr>

</table>

## Integration

The shared kernel layer built on `kithara-signal` and sitting under
`kithara-resampler`, `kithara-decode`, `kithara-effects`, `kithara-warp`, and
the analysis crates.
The backend is chosen at compile time; on x86 the SIMD level is detected once
per process.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-dsp) for detailed contracts, invariants, and internals.
