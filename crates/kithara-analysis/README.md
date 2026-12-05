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

## Key Types

- `AnalyzerBuilder` / `AnalysisWorkerConfig` / `AnalysisWorker` — configure
  analysis and run progressive per-track passes on a domain dispatcher.
  `with_key()` turns on the key estimate.
- `AnalysisProducer` — non-blocking decoded-chunk ingress for an open pass.
- `TrackAnalysis` — self-contained published snapshot: token, revision, source
  axis, coverage, fingerprint, stored beat grid with optional raw markers,
  waveform, and key estimate
  (`KeyEstimate` from `kithara-key`, final once the snapshot is settled).
- `Waveform` / `BeatArtifact` — analysis artifacts with versioned byte codecs.
- `BlobError` - format, corruption, and pooled restore errors from the artifact
  and composite byte codecs.

## Features

- `analysis-waveform` (default) — three-band waveform analyzer.
- `analysis-beat` (default) — beat-analysis pass; pick a detector with
  `beat-dsp` (no model) or `beat-nn` (neural network). `beat-nn-small`,
  `beat-nn-full`, `beat-nn-full-int8` embed a model; `beat-cuda` runs it on
  CUDA.
- `symphonia` (default), `apple`, `android`, `webcodecs`, `fdk-aac` — decoder
  for the reader this crate opens.
- `client-reqwest` (default), `client-wreq`, `tls-rustls` (default),
  `tls-native` — HTTP and TLS.
- `mock`, `usdt` — test mocks and USDT probes.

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

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-analysis) for the scheduling, ingest, waveform, and codec
contracts.
