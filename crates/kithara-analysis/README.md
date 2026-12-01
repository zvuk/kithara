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

```rust
use std::num::NonZeroU32;

use kithara_analysis::{AnalysisDemand, AnalysisOutcome, AnalysisWorker, AnalysisWorkerConfig, AnalyzerBuilder};
use kithara_audio::{AudioControl, AudioRead, AudioReadError, AudioSession, ChunkOutcome, ReadOutcome, SeekOutcome};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot, SampleBuffer};
use kithara_decode::TrackMetadata;
use kithara_events::EventBus;
use kithara_platform::{time::Duration, tokio::runtime::Builder};
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};

#[derive(Pool)]
struct AnalysisPools {
    samples: PoolSlot<f32>,
}

struct OneChunk {
    samples: Option<SampleBuffer>,
    spec: AudioSpec,
    bus: EventBus,
    meta: TrackMetadata,
}
impl AudioRead for OneChunk {
    fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        let Some(samples) = self.samples.take() else { return Ok(ChunkOutcome::Eof { position: self.position() }); };
        let info = AudioChunkInfo { spec: self.spec, frames: 8192, end_of_track: true, end_timestamp: Duration::from_millis(186), ..Default::default() };
        Ok(ChunkOutcome::Chunk(Box::new(AudioChunk::new(info, samples))))
    }
    fn position(&self) -> Duration { if self.samples.is_some() { Duration::ZERO } else { Duration::from_millis(186) } }
    fn read(&mut self, _buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError> { Ok(ReadOutcome::Eof { position: self.position() }) }
    fn read_planar<'a>(&mut self, _out: &'a mut [&'a mut [f32]]) -> Result<ReadOutcome, AudioReadError> { Ok(ReadOutcome::Eof { position: self.position() }) }
    fn spec(&self) -> AudioSpec { self.spec }
}
impl AudioSession for OneChunk {
    fn duration(&self) -> Option<Duration> { Some(Duration::from_millis(186)) }
    fn event_bus(&self) -> &EventBus { &self.bus }
    fn metadata(&self) -> &TrackMetadata { &self.meta }
}
impl AudioControl for OneChunk {
    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> { Ok(SeekOutcome::Landed { target, landed_at: Duration::ZERO }) }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rate = NonZeroU32::new(44_100).expect("non-zero rate");
    let pools = AnalysisPools::builder(OverallBudget(16 * 1024 * 1024)).samples(PoolConfig::builder().max_buffers(64).build()).build()?;
    let mut samples = pools.get_with_len::<f32>(8192 * 2)?;
    for (i, slot) in samples.iter_mut().enumerate() { *slot = ((i / 2) as f32 * 0.05).sin() * 0.5; }
    let reader = OneChunk { samples: Some(samples), spec: AudioSpec::new(2, rate), bus: EventBus::new(16), meta: TrackMetadata::default() };
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools).with_waveform(NonZeroU32::MIN);
    let worker = AnalysisWorker::new(AnalysisWorkerConfig::for_builder(builder).build());
    let (_rx, _producer, done) = worker.analyze(Box::new(reader), "track-1".into(), rate, 0, AnalysisDemand::WAVEFORM)?;

    let AnalysisOutcome::Complete(progress) = Builder::new_current_thread().enable_all().build()?.block_on(done.outcome()) else {
        panic!("expected complete waveform pass");
    };
    assert!(!progress.analysis().waveform().expect("waveform computed").is_empty());
    Ok(())
}
```

## Key Types

- `AnalyzerBuilder` / `AnalysisWorkerConfig` / `AnalysisWorker` — configure
  analysis and run progressive per-track passes on a domain dispatcher.
  `with_key()` turns on the key estimate.
- `AnalysisProducer` — non-blocking decoded-chunk ingress for an open pass.
- `TrackAnalysis` — self-contained published snapshot: token, revision, source
  axis, coverage, fingerprint, waveform, beat artifact, and key estimate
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

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-analysis) for the scheduling, ingest, waveform, and codec
contracts.
