<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-waveform.svg)](https://crates.io/crates/kithara-waveform)
[![docs.rs](https://docs.rs/kithara-waveform/badge.svg)](https://docs.rs/kithara-waveform)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-waveform

The four-band stereo peak waveform: its value type, byte format, parameters,
and progressive analyzer. Without the `dsp` feature only the model
and codec are built, for apps that display or transfer a waveform without
analyzing audio. With `dsp`, the analyzer runs on `kithara-dsp` and can resume
a stopped pass exactly where it left off.

The v1 codec stores the eight quantized band channels in wrapping-delta planes.
Analysis documents compress those bytes with portable DEFLATE.

## Usage

Analyzing PCM requires the `dsp` feature; reading or decoding a serialized `Waveform` requires no optional features.

```rust
use std::num::NonZeroU32;

use kithara_blob::{from_bytes, to_bytes};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_waveform::{AnalysisParams, Waveform, WaveformAnalyzer};

#[derive(Pool)]
struct WavePools {
    samples: PoolSlot<f32>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pools = WavePools::builder(OverallBudget(16 * 1024 * 1024))
        .samples(PoolConfig::builder().max_buffers(32).build())
        .build()?;
    let mut analyzer = WaveformAnalyzer::new(48_000, AnalysisParams::default(), &pools)?;

    let frames = 4_096_usize;
    let pcm: Vec<f32> = (0..frames)
        .flat_map(|i| {
            let s = (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.5;
            [s, s]
        })
        .collect();
    analyzer.push(&pools, &pcm, 2, 0)?;

    let waveform = analyzer.snapshot(NonZeroU32::MIN, Some(frames as u64))?;
    assert!(waveform.buckets().len() > 0);
    assert!(waveform.buckets().any(|b| b.left()[1] > 0.1));
    assert_eq!(from_bytes::<Waveform>(&to_bytes(&waveform))?, waveform);
    Ok(())
}
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-waveform) for the ownership contract.

The analyzer keeps the first two channels separate (mono fills both sides) and splits each into four LR4 bands at 155, 1040 and 6957 Hz.
Each column holds `round(255 * sqrt(min(1, gain * peak)))` over 64 frames at 44.1/48 kHz, scaling with rate to stay within 2 ms.

`push_with_power` emits each completed source range and its `BandPower`: separate
left/right mean-square levels for broadband and the four filtered bands, before
display gain. `snapshot_with_power` also emits a covered final partial window.
Both reuse the same filter operation as the peaks. `power_only` constructs that
window pass without retaining display columns.

### Spectrogram

Set `AnalysisParams::builder().spectrogram(true).build()` to capture a mono
spectrogram. The analyzer averages the first two channels and takes one Hann
FFT per window on the peak analyzer's grid. At 44.1 kHz each window has 4096
frames and each body spans 3072 frames. Capture is off by default.

`spectrogram(columns, extent)` folds window cells by maximum to fit the column
limit. It returns `None` when capture is off. A known frame extent keeps gaps
in place. A folded column stays zero until all its windows are covered.
The pass keeps incomplete windows in the caller's pool until reduction.
Pool exhaustion returns an error.

Each column has 108 semitone rows from C1 through B9. Use
`Spectrogram::row_hz` for the centre frequency. Rows above Nyquist are zero.
Below about 180 Hz at 44.1 kHz, adjacent rows share FFT bins and cannot
reliably separate pitches.

A cell maps -96 through 0 dBFS linearly to 0 through 255. A full-scale sine
at the row centre sets the reference. Other windows cannot change the scale.
The model and its versioned column-major codec work without `dsp`. The new
waveform resume trailer rejects older records. Start a new pass on a version error.
