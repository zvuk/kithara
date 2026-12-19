<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-analysis.svg)](https://crates.io/crates/kithara-analysis)
[![docs.rs](https://docs.rs/kithara-analysis/badge.svg)](https://docs.rs/kithara-analysis)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-analysis

Progressive per-track waveform, beat, and musical key analysis over decoded source
audio. Accepts a dedicated `AudioReader` or decoded chunks through
`AudioObserver`, so playback warms analysis without a second decode. Owns state,
scheduling, DSP, and versioned bytes; `kithara-audio` keeps the source reader
and applications own caching.

## Usage

`audio` is a track opened with `kithara_audio::Audio::prepare`; the worker
decodes it once and reports the analysis it was asked for.

```rust,no_run
use kithara_analysis::{
    AnalysisDemand, AnalysisOutcome, AnalysisWorker, AnalysisWorkerConfig, AnalyzerBuilder,
};
use kithara_audio::{AudioRead, AudioReader};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_resampler::NoResamplerBackend;
use std::num::NonZeroU32;

#[derive(Pool)]
struct AnalysisPools {
    samples: PoolSlot<f32>,
}

async fn waveform_buckets(audio: Box<dyn AudioReader>) -> Result<usize, Box<dyn std::error::Error>> {
    let pools = AnalysisPools::builder(OverallBudget(16 * 1024 * 1024))
        .samples(PoolConfig::builder().max_buffers(64).build())
        .build()?;
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools).with_waveform(NonZeroU32::MIN);
    let worker = AnalysisWorker::new(AnalysisWorkerConfig::for_builder(builder).build());
    let rate = audio.spec().sample_rate;
    let (_updates, _ingress, done) =
        worker.analyze(audio, "track-1".into(), rate, 0, AnalysisDemand::WAVEFORM)?;
    let AnalysisOutcome::Complete(progress) = done.outcome().await else {
        return Ok(0);
    };
    Ok(progress.analysis().waveform().map_or(0, |waveform| waveform.len()))
}
```

### Runnable energy examples

Produce a binary document from local audio, then query a source-time range
without analyzer features:

```sh
cargo run -p kithara-analysis --no-default-features --features analysis-energy,analysis-loudness,symphonia --example energy -- track.wav track.kta
cargo run -p kithara-analysis --no-default-features --example read -- track.kta 0 30
```

The writer needs a complete pass and keeps the decoder's original time mapping.
The reader reports five dBFS channels in broadband, low, low-mid, high-mid, and
high order; `None` means uncovered energy. Bar profiles need a stored grid and a
known media origin. The writer requests native K windows without a grid, so bar
queries need documents from beat passes.

Examples build with analyzer dev-dependencies; check the engine-free graph in a
separate consumer.

## Key Types

- `AnalyzerBuilder` / `AnalysisWorkerConfig` / `AnalysisWorker` - configure
  analysis and run passes on a domain dispatcher. `with_key()` enables the key
  estimate.
- `AnalysisProducer` - non-blocking decoded-chunk ingress for an open pass.
- `TrackAnalysis` - published snapshot with token, revision, source axis,
  coverage, fingerprint, beat grid, raw markers, waveform, and key estimate.
  `KeyEstimate` comes from `kithara-key` and settles with the snapshot.
- `Waveform` / `BeatArtifact` - analysis artifacts with versioned byte codecs.
- `EnergyMap` - five quantized raw-power channels with coverage and native
  `ChannelLayout`. Only mono or stereo is measured; other layouts fail once set.
  Channel zero is broadband; `1 + Band::idx()` matches waveform bands.
  `mean_db_in_range` averages covered linear power; `energy_per_bar` joins bars
  with `media_origin`. Queries need no engine.
- `LoudnessSummary` / `ActiveBounds` - loudness, true peak, and active frame
  bounds with engine-free codecs. Energy uses broadband windows at -48 dBFS;
  loudness-only uses 100 ms segments. `with_loudness()` enables the summary.
- `WeightedPreparation` / `WeightedLoudness` - bar bounds and immutable DeMan
  mean-channel powers. Call
  `with_weighted_loudness(WeightedPreparation::new(clock_revision, bars)?)`
  before the pass. Retains un-gated 3 s windows every 100 ms; zero power has no
  dB value. Accepts a prefix from zero; incomplete bars lack power.
  `TrackAnalysis` supplies identity, axis, and coverage.
- `BlobError` - format, corruption, and pooled restore errors.

## Features

- `analysis-waveform` (default) - four-band waveform analyzer.
- `analysis-energy` (opt-in) - energy sharing the LR4 pass. `with_energy()`
  uses four windows per frame (256 ms at 48 kHz); `with_energy_windows(...)`
  sets another count. Combined passes filter once.
- `analysis-loudness` (opt-in) - BS.1770-4 and R128 summary. Computes integrated
  loudness (-70 LUFS, -10 LU, 400 ms), range (3 s, -20 LU), and 4x true peak.
  Weights front 1.0, surround 1.41, unspecified 1.0; drops LFE. Sums 100 ms
  segments after 100 ms prior source or frame zero. Order-independent; silence
  below gate yields no summary.
- `analysis-beat` (default) - beat pass: `beat-dsp` or `beat-nn`.
  `beat-nn-small`, `beat-nn-full`, and `beat-nn-full-int8` embed models;
  `beat-cuda` uses CUDA.
- `symphonia` (default), `apple`, `android`, `webcodecs`, `fdk-aac` - decoders.
- `client-reqwest` (default), `client-wreq`, `tls-rustls` (default),
  `tls-native` - HTTP and TLS.
- `mock`, `usdt` - test mocks and USDT probes.

Either analyzer feature compiles the worker, analyzers, resume state,
`AnalysisFile`, and key estimator. With `default-features = false`, only
`TrackAnalysis`, artifacts, and `TrackAnalysis::try_from(&[u8])` compile.

## Integration

Reads `kithara-audio`'s `AudioReader` or observes `AudioObserver` chunks using
caller `PoolRegion` scratch. Callers own `TrackAnalysis` storage and eviction.
`write_to` encodes documents; `TrackAnalysis::try_from(&[u8])` decodes tagged
artifacts. With `beat-cuda`, pass ONNX Runtime through
`BeatAnalysisConfig::builder().cuda_environment(...)`.

Binary v1 uses fresh magic and DEFLATE bodies (16 MiB decoded cap). Grids use
beat runs; markers use u16 confidence. Waveform v1 uses eight wrapping-delta
planes. Archives store variable-length tags; older versions fail.

Energy `0x03` stores layout (tag 0 absent, 1 speaker bits, 2 unspecified; u16).
It then stores u32 step, two f32 dB limits, u32 count, five delta planes, and
measured ranges. Values span -72 to 0 dBFS; uncovered ranges stay missing.
Native powers and partial PCM survive resume within the 3 KiB corpus budget.

Loudness `0x04` stores two f32 levels and optional f32 range. Active bounds
`0x05` store two u64 frames and f32 threshold. Weighted `0x08` stores layout,
clock revision, valid prefix, and optional f64 powers. The fingerprint binds
weighting, initial state, window geometry, and prepared bounds.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-analysis) for
scheduling, ingest, waveform, and codec contracts.
