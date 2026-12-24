<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-effects.svg)](https://crates.io/crates/kithara-effects)
[![docs.rs](https://docs.rs/kithara-effects/badge.svg)](https://docs.rs/kithara-effects)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-effects

Deck and master audio effects for Kithara. The crate owns the band equaliser,
the DJ isolator, and the deck stereo equaliser. It also owns the deck feedback
delay, the peak limiter, and the Firewheel limiter node on a session bus. It
does not decode audio, own player or session state, or reach the network.

`filter::FilterEffect` is the deck filter knob on the DSP owner's stereo
state-variable filter. It is transparent at its center, low-pass to the left,
and high-pass to the right. `FilterSettings` fixes the cutoff ranges and Q; the knob
maps geometrically into them and the cutoff stays below 0.45 of the sample
rate. A manual knob glides; a program sets one knob position per frame without
another smoothing pass. Planar processing retains history across calls, and
reset clears history and completes the glide. The deck runs the filter after
FX units and before its output fader.

## Usage

```rust
use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_effects::{
    GainDb,
    eq::{EqConfig, EqLayout, StereoEq, generate_log_spaced_bands},
};

#[derive(Pool)]
struct EffectPools {
    samples: PoolSlot<f32>,
}

fn boost_low_band<S: HasPool<f32>>(config: &EqConfig<S>, sample_rate: NonZeroU32) -> StereoEq {
    let layout = EqLayout::new(config, &generate_log_spaced_bands(5), sample_rate)
        .expect("pool region large enough for five bands");
    let mut eq = StereoEq::with_layout(config, sample_rate, Box::new(layout));
    eq.set_gain(0, GainDb::from(3.0));
    eq
}

let pools = EffectPools::builder(OverallBudget(8 * 1024 * 1024))
    .samples(PoolConfig::builder().max_buffers(32).build())
    .build()
    .expect("pool fits");
let config = EqConfig::builder(pools).build();
let sample_rate = NonZeroU32::new(48_000).expect("non-zero");
let mut eq = boost_low_band(&config, sample_rate);
assert_eq!(eq.band_count(), 5);
assert_eq!(eq.target_gain(0), Some(GainDb::from(3.0)));
let (mut left, mut right) = ([0.1_f32; 8], [0.1_f32; 8]);
eq.process(&mut left, &mut right);
assert!(left.iter().chain(&right).all(|s| s.is_finite()));
```

### Spectral delay

`spectral::SpectralDelay` uses the DSP `ShortTime` kernel
with a quarter-window hop. Its wet output has one window of
latency plus each bin's delay. The longest delay and tilt set
a straight delay line on the logarithmic frequency axis.
Feedback repeats each bin at its own delay.
At zero-hop depth, the repeats coincide with gain `1 / (1 - feedback)`.

Preparation reserves history for `max_delay` at `max_rate`.
For `H` history hops and `B` bins, stereo history uses
`4 * H * B * size_of::<f32>()` bytes. A `2048`-frame window
and two seconds at `48 kHz` need about `3 MiB`, plus kernel
and depth storage. The caller can reduce the maximum delay
to reduce this cost. `SpectralDelayConfig::max_delay_fitting` gives
the longest delay whose history fits a byte budget, but never less
than `Longest::MIN`, which takes at least one hop of history.

## Features

<table>

<tr><th>Feature</th><th>Effect</th></tr>

<tr><td><code>usdt</code></td><td>Joins the workspace USDT probe lane</td></tr>

</table>

## Integration

Effects belong to the deck: a track contributes only its slot gain and fader.
`kithara-play` builds the band layouts for its deck. `kithara-render` runs a
`StereoEq` and the `DeckEffect` of each FX unit on every deck. `kithara-host`
puts `LimiterNode` on the session bus. The limiter's reconstruction, input history,
interval peaks and release recursion belong to `kithara-dsp`; effects owns its
tap design, ceiling, channel linking and per-frame sanitization policy.
`LimiterConfig` takes checked `Ceiling` (0.001..=1.0) and `ReleaseMs`
(1..=5000 ms) values; their defaults are 0.98 and 50 ms.

`DeckEffect::parameters` borrows descriptors prepared outside the audio thread.
They remain valid and unchanged across every supported sample-rate retune; the
effect reserves storage for that complete domain. Render checks manual changes
against these domains before any batch part applies, and `set` applies the
validated value without a second per-effect admission path.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-effects) for detailed contracts, invariants, and internals.
