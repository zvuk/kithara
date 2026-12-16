<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-analysis.svg)](https://crates.io/crates/kithara-analysis)
[![docs.rs](https://docs.rs/kithara-analysis/badge.svg)](https://docs.rs/kithara-analysis)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-analysis

Progressive per-track waveform, beat and musical key analysis over decoded
source audio.
It accepts both a dedicated `AudioReader` and already-decoded chunks through
`AudioObserver`, so playback warms the same analysis pass without decoding its
source twice. It owns analysis state, scheduling, DSP, and pure versioned bytes;
the source reader remains in `kithara-audio` and caching results is the
application's job.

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

Produce a binary document from a local audio file, then query a source-time
range using the reader API with analyzer features disabled:

```sh
cargo run -p kithara-analysis --no-default-features --features analysis-energy,analysis-loudness,symphonia --example energy -- track.wav track.kta
cargo run -p kithara-analysis --no-default-features --example read -- track.kta 0 30
```

The writer requires a complete pass and preserves the decoder's original time
mapping. The reader reports five dBFS channels in broadband/low/low-mid/high-mid/high
order; `None` means no covered energy. Bar profiles require both a stored grid
and a known media origin. The writer also requests native K windows without bar bounds and does not invent a grid, so bar
queries use documents delivered by passes that also measured beats.

Examples build with this crate's analyzer-enabled dev-dependencies; check the
engine-free dependency guarantee in a separate consumer's normal/build graph.

## Key Types

- `AnalyzerBuilder` / `AnalysisWorkerConfig` / `AnalysisWorker` - configure
  analysis and run progressive per-track passes on a domain dispatcher.
  `with_key()` turns on the key estimate.
- `AnalysisProducer` - non-blocking decoded-chunk ingress for an open pass.
- `TrackAnalysis` - self-contained published snapshot: token, revision, source
  axis, coverage, fingerprint, stored beat grid with optional raw markers,
  waveform, and key estimate
  (`KeyEstimate` from `kithara-key`, final once the snapshot is settled).
- `Waveform` / `BeatArtifact` - analysis artifacts with versioned byte codecs.
- `EnergyMap` - five quantized raw-power channels with measured source coverage
  and the native `ChannelLayout`: the first admitted range fixes it, other
  layouts are refused, and only mono or stereo is measured. Channel zero is
  broadband; channels `1 + Band::idx()` follow the four waveform bands.
  `mean_db_in_range` averages linear power over covered source time.
  `energy_per_bar` explicitly takes the track's `media_origin` to join media-time
  bars to the raw source axis. These queries need no analysis engine.
- `LoudnessSummary` / `ActiveBounds` - finite loudness/true-peak values and inclusive
  active source-frame bounds with engine-free binary codecs. Energy analysis
  derives bounds from native broadband windows at -48 dBFS; a loudness pass
  without energy derives them from its unweighted 100 ms segments.
  `with_loudness()` measures the summary.
- `WeightedPreparation` / `WeightedLoudness` - confirmed exact source-frame bar
  bounds and their immutable native DeMan mean-channel powers. Configure
  `with_weighted_loudness(WeightedPreparation::new(clock_revision, bars)?)`
  before opening the pass. It also retains every complete un-gated 3 s window
  on a 100 ms media-zero cadence; zero power has no logarithmic value.
  This demand accepts a contiguous source prefix from zero and changes that
  pass's schedule to source order. Unprepared bounds return no measurement;
  incomplete declared bars retain their bounds with unavailable power.
  `TrackAnalysis` supplies source identity, axis and coverage. Raw ENERGY is
  an independent request; target levels and active percentiles belong to callers.
- `BlobError` - format, corruption, and pooled restore errors from the artifact
  and composite byte codecs.

## Features

- `analysis-waveform` (default) - four-band waveform analyzer.
- `analysis-energy` (opt-in) - source-addressed energy using the waveform owner's
  shared LR4 window pass. `with_energy()` enables four windows per energy frame
  (256 ms at 48 kHz); `with_energy_windows(...)` selects another integer count.
  A combined waveform/energy pass filters each window once; energy-only passes
  allocate no peak columns.
- `analysis-loudness` (opt-in) - ITU-R BS.1770-4 / EBU R128 summary:
  K-weighted integrated loudness gated at -70 LUFS and -10 LU over 400 ms
  blocks, loudness range from 3 s blocks gated at -20 LU, and true peak from
  the samples and three windowed-sinc phases between them (4x). Channels are
  weighted by the decoded layout: front 1.0, surround 1.41, LFE excluded;
  unspecified channels weigh 1.0. Power is summed per 100 ms source segment.
  A frame is measured once the 100 ms of source before it, or everything from
  frame zero, has arrived: the filters forget their state within that span, so
  any arrival order gives the in-order result. Silence or a track below the
  absolute gate has no summary.
- `analysis-beat` (default) - beat-analysis pass; pick a detector with
  `beat-dsp` (no model) or `beat-nn` (neural network). `beat-nn-small`,
  `beat-nn-full`, `beat-nn-full-int8` embed a model; `beat-cuda` runs it on
  CUDA.
- `symphonia` (default), `apple`, `android`, `webcodecs`, `fdk-aac` - decoder
  for the reader this crate opens.
- `client-reqwest` (default), `client-wreq`, `tls-rustls` (default),
  `tls-native` - HTTP and TLS.
- `mock`, `usdt` - test mocks and USDT probes.

Either analyzer feature compiles the analysis engine: the worker, analyzers,
resume state, `AnalysisFile` and the key estimator. A build without both
(`default-features = false`) holds only `TrackAnalysis`, its artifacts and the
document reader `TrackAnalysis::try_from(&[u8])`: it reads analysis documents
and computes nothing.

## Integration

Reads decoded audio through `kithara-audio`'s `AudioReader` or observes the
chunks playback already decodes (`AudioObserver`). Scratch buffers come from
the caller's `PoolRegion`, so analysis shares the application's memory budget.
Storing a `TrackAnalysis`, its cache key, and eviction are up to the
application; `write_to` serializes it as an analysis document, and
`TrackAnalysis::try_from(&[u8])` reads every artifact under the tag it was
written with. With `beat-cuda`, pass the caller-owned
ONNX Runtime environment through `BeatAnalysisConfig::builder().cuda_environment(...)`.

Binary v1 documents use fresh magic headers and bounded DEFLATE bodies (16 MiB
maximum decoded size). Grids use the lossless beat-run wire law; raw marker
confidence uses normalized u16 values. Waveform v1 transposes wrapping deltas
into eight band planes before document compression. Archives carry only their
variable-length tags. Older document and checkpoint versions are refused.

Energy section `0x03` holds the source layout (u8 tag: 0 absent, 1 speaker
bits, 2 unspecified count; then a u16), a u32 source-frame step, two f32 dB
limits, a u32 frame count, five wrapping-delta byte planes, and measured ranges.
Quantized values span -72 to 0 dBFS; uncovered ranges remain missing even when
their stored byte is zero. Native window powers and partial PCM survive resume,
so coarse bins continue without quantization drift. The 3 KiB document budget
is qualified on a fixed six-case synthetic PCM corpus.
Loudness section `0x04` stores two f32 levels plus an optional f32 loudness range;
active-bounds section `0x05` stores two u64 source frames and its f32 threshold.
Weighted section `0x08` stores native layout, clock revision, valid source prefix
and exact bar/window powers as optional f64 values. The composite fingerprint
identifies weighting, zero initial state, window geometry and prepared bounds.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-analysis) for the scheduling, ingest, waveform, and codec
contracts.
