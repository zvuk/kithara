use std::{io::Cursor, num::NonZeroUsize, sync::OnceLock};

use futures_lite::future::block_on;
use kithara_analysis::{
    AnalysisDemand, AnalysisFingerprint, AnalysisOutcome, AnalysisToken, AnalysisWorker,
    AnalysisWorkerConfig, AnalyzerBuilder, BeatGridModel, BeatSnapshot, BeatState, RangeSet,
    TrackAnalysis,
};
use kithara_audio::{
    AudioControl, AudioRead, AudioReadError, AudioSession, ChunkOutcome, DecodeError, ReadOutcome,
    SeekOutcome,
};
use kithara_decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory, TrackMetadata};
use kithara_events::EventBus;
use kithara_platform::{thread, time::Duration};
use kithara_resampler::{NoResamplerBackend, rubato::RubatoBackend};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};
use kithara_test_utils::bufpool::{Pools, TestPools, pools};
use num_traits::ToPrimitive;

mod consts {
    pub(super) const CHUNK_FRAMES: usize = 4_096;
    /// Same thresholds as `library_contract.rs`.
    pub(super) const TEMPO_TOLERANCE: f64 = 1e-3;
    pub(super) const LINE_TOLERANCE_SECONDS: f64 = 0.005;
}

#[derive(Debug, Clone)]
pub(crate) struct TrackAnalysisReport {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) duration_secs: f64,
    pub(crate) grid: Option<GridReport>,
}

#[derive(Debug, Clone)]
pub(crate) struct GridReport {
    pub(crate) bpm: f64,
    pub(crate) regressed_bpm: f64,
    pub(crate) beats: usize,
    pub(crate) downbeats: usize,
    pub(crate) meter: Option<(u16, i64)>,
    pub(crate) stray_intervals: usize,
    pub(crate) max_off_line_secs: f64,
    pub(crate) steady: bool,
    pub(crate) beat_64_secs: Option<f64>,
    pub(crate) beat_96_secs: Option<f64>,
    pub(crate) beat_128_secs: Option<f64>,
}

pub(crate) fn analyze_encoded(bytes: &[u8], hint: &str) -> Result<TrackAnalysisReport, String> {
    let reader = PcmReader::decode(bytes, hint)?;
    let spec = reader.spec;
    let total_frames =
        u32::try_from(reader.total_frames()).map_err(|_| "total frames exceed u32")?;
    let duration_secs = f64::from(total_frames) / f64::from(spec.sample_rate.get());
    let grid = run_beat_analysis(reader)?;
    Ok(TrackAnalysisReport {
        sample_rate: spec.sample_rate.get(),
        channels: spec.channels,
        duration_secs,
        grid,
    })
}

fn run_beat_analysis(reader: PcmReader) -> Result<Option<GridReport>, String> {
    let rate = reader.spec.sample_rate;
    let (_results, _producer, completion) = worker()
        .analyze(
            Box::new(reader),
            AnalysisToken::from("measure-candidates"),
            rate,
            0,
            AnalysisDemand::ALL,
        )
        .map_err(|error| format!("open beat analysis: {error:?}"))?;
    let progress = match block_on(completion.outcome()) {
        AnalysisOutcome::Complete(progress) | AnalysisOutcome::Incomplete(progress) => progress,
        outcome => return Err(format!("beat analysis did not settle: {outcome:?}")),
    };
    let analysis = progress.analysis();
    let frames = analysis
        .extent()
        .ok_or("settled rhythm analysis has no extent")?;
    let artifact = analysis.beat().map(|beat| beat.artifact().clone());
    let mut coverage = RangeSet::new();
    coverage.insert(0..frames);
    let normalized = TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token(AnalysisToken::from("measure-candidates"))
        .revision(1)
        .source_sample_rate(rate)
        .extent(frames)
        .coverage(coverage)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("rhythm-fixture:v1")
                .build(),
        )
        .settled(true)
        .maybe_waveform(None)
        .maybe_beat(
            artifact.map(|artifact| BeatSnapshot::new(artifact, BeatState::Final, Vec::new())),
        )
        .build();
    match BeatGridModel::try_from(&normalized) {
        Ok(grid) => Ok(Some(evaluate_grid(&grid)?)),
        Err(kithara_analysis::BeatGridUnavailable::NoBeats) => Ok(None),
        Err(error) => Err(format!("beat grid unavailable: {error:?}")),
    }
}

fn evaluate_grid(grid: &BeatGridModel) -> Result<GridReport, String> {
    let raw = grid.as_raw();
    let beats = &raw.beats;
    if beats.len() <= 2 {
        return Ok(GridReport {
            bpm: raw.bpm,
            regressed_bpm: raw.bpm,
            beats: beats.len(),
            downbeats: raw.downbeats.len(),
            meter: raw
                .meter
                .map(|m| (m.beats_per_bar.get(), m.origin_beat_ordinal)),
            stray_intervals: beats.len(),
            max_off_line_secs: f64::INFINITY,
            steady: false,
            beat_64_secs: None,
            beat_96_secs: None,
            beat_128_secs: None,
        });
    }

    let count = f64::from(u32::try_from(beats.len()).map_err(|_| "beat count overflow")?);
    let mean_ordinal = beats
        .iter()
        .map(|beat| beat.ordinal.to_f64().unwrap_or(0.0))
        .sum::<f64>()
        / count;
    let mean_at = beats.iter().map(|beat| beat.at).sum::<f64>() / count;
    let (covariance, variance) = beats.iter().fold((0.0, 0.0), |(cov, var), beat| {
        let ordinal = beat.ordinal.to_f64().unwrap_or(0.0) - mean_ordinal;
        (cov + ordinal * (beat.at - mean_at), var + ordinal * ordinal)
    });
    let period = covariance / variance;
    let tempo = 60.0 / period;

    let stray_intervals = beats
        .windows(2)
        .filter(|pair| {
            let delta_ord = (pair[1].ordinal - pair[0].ordinal).to_f64().unwrap_or(0.0);
            let local = 60.0 * delta_ord / (pair[1].at - pair[0].at);
            (local / tempo - 1.0).abs() > consts::TEMPO_TOLERANCE
        })
        .count();
    let max_off_line_secs = beats
        .iter()
        .map(|beat| {
            (beat.at - mean_at - (beat.ordinal.to_f64().unwrap_or(0.0) - mean_ordinal) * period)
                .abs()
        })
        .fold(0.0, f64::max);

    let beat_at = |ord: i64| beats.iter().find(|b| b.ordinal == ord).map(|b| b.at);
    Ok(GridReport {
        bpm: raw.bpm,
        regressed_bpm: tempo,
        beats: beats.len(),
        downbeats: raw.downbeats.len(),
        meter: raw
            .meter
            .map(|m| (m.beats_per_bar.get(), m.origin_beat_ordinal)),
        stray_intervals,
        max_off_line_secs,
        steady: stray_intervals == 0 && max_off_line_secs <= consts::LINE_TOLERANCE_SECONDS,
        beat_64_secs: beat_at(64),
        beat_96_secs: beat_at(96),
        beat_128_secs: beat_at(128),
    })
}

fn worker() -> &'static AnalysisWorker {
    static WORKER: OnceLock<AnalysisWorker> = OnceLock::new();
    WORKER.get_or_init(|| {
        let builder = AnalyzerBuilder::<RubatoBackend, TestPools>::new(pools()).with_beat();
        let compute_tasks = thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
        AnalysisWorker::new(
            AnalysisWorkerConfig::for_builder(builder)
                .max_compute_tasks(compute_tasks)
                .build(),
        )
    })
}

struct PcmReader {
    spec: AudioSpec,
    bus: EventBus,
    pools: Pools,
    metadata: TrackMetadata,
    samples: Vec<f32>,
    cursor: usize,
}

impl PcmReader {
    fn decode(bytes: &[u8], hint: &str) -> Result<Self, String> {
        let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
            .gapless(true)
            .pools(pools())
            .build();
        let mut decoder =
            DecoderFactory::create_with_probe(Cursor::new(bytes.to_vec()), Some(hint), config)
                .map_err(|error| format!("open {hint}: {error}"))?;
        let spec = decoder.spec();
        let mut samples = Vec::new();
        loop {
            match decoder
                .next_chunk()
                .map_err(|error| format!("decode {hint}: {error}"))?
            {
                DecoderChunkOutcome::Chunk(chunk) => samples.extend_from_slice(&chunk.samples),
                DecoderChunkOutcome::Pending(reason) => {
                    return Err(format!("in-memory decoder pending: {reason:?}"));
                }
                DecoderChunkOutcome::Eof => break,
            }
        }
        Ok(Self {
            spec,
            bus: EventBus::default(),
            pools: pools(),
            metadata: TrackMetadata::default(),
            samples,
            cursor: 0,
        })
    }

    fn position_at(&self, frame: usize) -> Duration {
        let frame_u64 = u64::try_from(frame).unwrap_or(u64::MAX);
        self.spec.duration_for(frame_u64).unwrap_or(Duration::ZERO)
    }

    fn total_frames(&self) -> usize {
        self.samples.len() / usize::from(self.spec.channels)
    }
}

impl AudioSession for PcmReader {
    fn duration(&self) -> Option<Duration> {
        Some(self.position_at(self.total_frames()))
    }

    fn event_bus(&self) -> &EventBus {
        &self.bus
    }

    fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }
}

impl AudioRead for PcmReader {
    fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        if self.cursor >= self.total_frames() {
            return Ok(ChunkOutcome::Eof {
                position: self.position_at(self.cursor),
            });
        }
        let start = self.cursor;
        let end = start
            .saturating_add(consts::CHUNK_FRAMES)
            .min(self.total_frames());
        let channels = usize::from(self.spec.channels);
        let sample_start = start * channels;
        let sample_end = end * channels;
        let mut samples = self
            .pools
            .get_with_len::<f32>(sample_end - sample_start)
            .map_err(DecodeError::from)?;
        samples.copy_from_slice(&self.samples[sample_start..sample_end]);
        self.cursor = end;
        Ok(ChunkOutcome::Chunk(Box::new(AudioChunk::new(
            AudioChunkInfo {
                end_timestamp: self.position_at(end),
                frame_offset: u64::try_from(start).map_err(|_| DecodeError::InvalidData {
                    detail: "frame offset overflow",
                })?,
                frames: u32::try_from(end - start).map_err(|_| DecodeError::InvalidData {
                    detail: "chunk frame count overflow",
                })?,
                spec: self.spec,
                timestamp: self.position_at(start),
                ..AudioChunkInfo::default()
            },
            samples,
        ))))
    }

    fn position(&self) -> Duration {
        self.position_at(self.cursor)
    }

    fn read(&mut self, _buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
        Err(DecodeError::InvalidData {
            detail: "rhythm analysis reads whole chunks",
        }
        .into())
    }

    fn read_planar<'a>(
        &mut self,
        _output: &'a mut [&'a mut [f32]],
    ) -> Result<ReadOutcome, AudioReadError> {
        Err(DecodeError::InvalidData {
            detail: "rhythm analysis reads whole chunks",
        }
        .into())
    }

    fn spec(&self) -> AudioSpec {
        self.spec
    }
}

impl AudioControl for PcmReader {
    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let frame = usize::try_from(self.spec.frame_at(target).map_err(DecodeError::from)?)
            .map_err(|_| DecodeError::SeekOutOfRange {
                detail: "seek frame overflow",
            })?;
        let total = self.total_frames();
        self.cursor = frame.min(total);
        if frame >= total {
            return Ok(SeekOutcome::PastEof {
                target,
                duration: self.position_at(total),
            });
        }
        Ok(SeekOutcome::Landed {
            target,
            landed_at: self.position_at(self.cursor),
        })
    }
}
