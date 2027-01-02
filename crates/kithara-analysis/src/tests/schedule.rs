use std::num::{NonZeroU32, NonZeroUsize};

use kithara_audio::{
    AudioControl, AudioRead, AudioReadError, AudioSession, ChunkOutcome, ReadOutcome, SeekOutcome,
};
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::EventBus;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, mpsc},
    time::{self, Duration, Instant},
    tokio::sync::watch,
};
use kithara_resampler::{NoResamplerBackend, ResamplerBackend};
use kithara_signal::{AudioChunk, AudioSpec, FrameCoverage, FrameSpan};
use kithara_test_fixtures::analysis_fixtures::analysis_pcm;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_worker::TickResult;
use num_traits::cast::ToPrimitive;

use super::{
    super::{
        AnalysisDemand,
        analyzer::{AnalyzerBuilder, TrackAnalysis},
        producer::{AnalysisProducer, ring},
        worker::Job,
    },
    fixtures::{self, chunk, sine_from, spec},
    node::NodeHarness,
};
use crate::{AnalysisCompletion, AnalysisOutcome, AnalysisProgress, BeatAnalysisConfig};

mod consts {
    pub(super) const SCHEDULE_EXTENT: u64 = 4 * 44_100;
    pub(super) const TICKS: usize = 8192;
    pub(super) const SCHEDULE_TOKEN: &str = "scheduled-track";
    pub(super) const SCHEDULE_WINDOW_SECONDS: u32 = 1;
}

fn duration_for_frames(_rate: u32, frames: u64) -> Duration {
    spec()
        .duration_for(frames)
        .expect("test frame duration is representable")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Call {
    Seek { to: u64, landed: u64 },
    PastEof { to: u64 },
    Chunk { at: u64 },
    Eof,
}

type Log = Arc<Mutex<Vec<Call>>>;

struct Source {
    pcm: &'static [f32],
    bus: EventBus,
    log: Log,
    fails_after: Option<u64>,
    pools: Option<kithara_bufpool::PoolRegion<TestPools>>,
    reports: Option<u64>,
    metadata: TrackMetadata,
    media_origin: Option<Duration>,
    visible_origin: Option<Duration>,
    echoes: bool,
    refines: bool,
    stalls: bool,
    at: u64,
    chunk: u64,
    chunks: u64,
    floor: u64,
    frames: u64,
    snap: u64,
}

impl Source {
    fn new(pcm: &'static [f32], frames: u64) -> Self {
        Self {
            pcm,
            frames,
            reports: Some(frames),
            chunk: fixtures::consts::CHUNK,
            snap: 1,
            floor: 0,
            refines: false,
            stalls: false,
            echoes: false,
            fails_after: None,
            at: 0,
            chunks: 0,
            bus: EventBus::default(),
            log: Log::default(),
            metadata: TrackMetadata::default(),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            pools: None,
        }
    }

    #[cfg(feature = "analysis-loudness")]
    fn chunking(self, chunk: u64) -> Self {
        Self { chunk, ..self }
    }

    fn echoing(self) -> Self {
        Self {
            echoes: true,
            ..self
        }
    }

    fn failing_after(self, chunks: u64) -> Self {
        Self {
            fails_after: Some(chunks),
            ..self
        }
    }

    fn flooring(self, floor: u64) -> Self {
        Self { floor, ..self }
    }

    fn log(&self) -> Log {
        Arc::clone(&self.log)
    }

    fn push(&self, call: Call) {
        self.log.lock().push(call);
    }

    fn refining(self) -> Self {
        Self {
            refines: true,
            ..self
        }
    }

    fn reporting(self, frames: Option<u64>) -> Self {
        Self {
            reports: frames,
            ..self
        }
    }

    fn snapping(self, snap: u64) -> Self {
        Self { snap, ..self }
    }

    fn stalling(self) -> Self {
        Self {
            stalls: true,
            ..self
        }
    }
}

impl AudioSession for Source {
    fn duration(&self) -> Option<Duration> {
        let reports = self.reports?;
        let frames = if self.refines && self.at > 0 {
            self.frames
        } else {
            reports
        };
        Some(duration_for_frames(fixtures::consts::FIXTURES_SR, frames))
    }

    fn event_bus(&self) -> &EventBus {
        &self.bus
    }

    fn media_origin(&self) -> Option<Duration> {
        self.media_origin
    }

    fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }

    fn visible_origin(&self) -> Option<Duration> {
        self.visible_origin
    }
}

impl AudioRead for Source {
    fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        if self.stalls {
            return Ok(ChunkOutcome::Pending {
                reason: kithara_audio::PendingReason::Buffering,
                position: self.position(),
            });
        }
        if self.fails_after.is_some_and(|after| self.chunks >= after) {
            return Err(DecodeError::InvalidData {
                detail: "scripted decode failure",
            }
            .into());
        }
        if self.at >= self.frames {
            self.push(Call::Eof);
            return Ok(ChunkOutcome::Eof {
                position: self.position(),
            });
        }

        let at = self.at;
        let frames = self.chunk.min(self.frames.saturating_sub(at));
        self.at = at.saturating_add(frames);
        self.chunks = self.chunks.saturating_add(1);
        self.push(Call::Chunk { at });
        let pools = self.pools.as_ref().expect("test pass installs pool region");
        let mut chunk = decoded(self.pcm, pools, at, frames);
        chunk.meta.media_origin = self.media_origin;
        chunk.meta.visible_origin = self.visible_origin;
        Ok(ChunkOutcome::Chunk(Box::new(chunk)))
    }

    fn position(&self) -> Duration {
        duration_for_frames(fixtures::consts::FIXTURES_SR, self.at)
    }

    fn read(&mut self, _buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
        unreachable!("analysis uses next_chunk")
    }

    fn read_planar<'a>(
        &mut self,
        _output: &'a mut [&'a mut [f32]],
    ) -> Result<ReadOutcome, AudioReadError> {
        unreachable!("analysis uses next_chunk")
    }

    fn spec(&self) -> AudioSpec {
        spec()
    }

    fn supports_chunks(&self) -> bool {
        true
    }
}

impl AudioControl for Source {
    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        let target = spec().frame_at(position).unwrap_or(0);
        if target >= self.frames {
            self.push(Call::PastEof { to: target });
            return Ok(SeekOutcome::PastEof {
                target: position,
                duration: duration_for_frames(fixtures::consts::FIXTURES_SR, self.frames),
            });
        }

        let landed = target
            .saturating_div(self.snap)
            .saturating_mul(self.snap)
            .max(self.floor);
        self.at = landed;
        self.push(Call::Seek { landed, to: target });
        let reported = if self.echoes { target } else { landed };
        Ok(SeekOutcome::Landed {
            target: position,
            landed_at: duration_for_frames(fixtures::consts::FIXTURES_SR, reported),
        })
    }
}

fn decoded(
    pcm: &[f32],
    pools: &kithara_bufpool::PoolRegion<TestPools>,
    at: u64,
    frames: u64,
) -> AudioChunk {
    chunk(
        pools,
        sine_from(pcm, at, frames.to_usize().unwrap_or(0)),
        at,
    )
}

fn scheduled(window_seconds: u32) -> AnalyzerBuilder<NoResamplerBackend, TestPools> {
    AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_beat_config(
        BeatAnalysisConfig::builder()
            .resampler_backend(NoResamplerBackend)
            .detector_window_seconds(window_seconds)
            .detector_overlap_seconds(0)
            .build(),
    )
}

/// Analyser virtual-time budget before a refusing node fails without taking work.
///
/// Each returned turn parks the drive so flash advances to the next deadline.
/// The budget measures virtual time, not turns or wall time. One finishing pass
/// took 1 turn eagerly and over 4000 lazily, for the same virtual time.
///
/// It bounds a stall, so any turn taking work restarts it. A whole-pass budget
/// fails moving passes. A stress run refused 12573 turns once and 1955 again,
/// each in ~0.3 s.
const ANALYSER_BUDGET: Duration = Duration::from_secs(2);

/// Why a drive stopped, so a pass that does not end says which bound it hit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Drive {
    /// The pass ended on its own.
    Ended,
    /// The tick budget ran out with the pass still open.
    Ticks { spent: usize },
    /// The node refused work for this many turns in a row.
    Backpressured { yields: usize },
}

struct Pass<B, S>
where
    B: ResamplerBackend,
{
    pcm: &'static [f32],
    producer: AnalysisProducer,
    log: Log,
    node: NodeHarness<B, S>,
    results: watch::Receiver<Option<AnalysisProgress>>,
    completion: Option<AnalysisCompletion>,
    _jobs: mpsc::Sender<Job>,
}

impl<B> Pass<B, TestPools>
where
    B: ResamplerBackend,
{
    fn analysis(&self) -> TrackAnalysis {
        self.results
            .borrow()
            .as_ref()
            .map(|progress| progress.analysis().clone())
            .expect("the pass publishes what it covered")
    }

    fn calls(&self) -> Vec<Call> {
        self.log.lock().clone()
    }

    /// Ticks the node until the pass ends, the tick budget runs out, or the
    /// node refuses work for a whole [`ANALYSER_BUDGET`] without taking any.
    ///
    /// The refusal count gives consecutive turns bought with that budget. It
    /// tells whether the node was starved or wedged.
    async fn drive(&mut self, ticks: usize) -> Drive {
        let mut deadline = Instant::now() + ANALYSER_BUDGET;
        let mut remaining = ticks;
        let mut yields = 0usize;
        while remaining > 0 && !self.has_ended() {
            match self.node.tick() {
                TickResult::Backpressured if Instant::now() < deadline => {
                    yields = yields.saturating_add(1);
                    time::sleep(Duration::ZERO).await;
                }
                TickResult::Backpressured => return Drive::Backpressured { yields },
                _ => {
                    remaining -= 1;
                    yields = 0;
                    deadline = Instant::now() + ANALYSER_BUDGET;
                }
            }
        }
        if self.has_ended() {
            Drive::Ended
        } else {
            Drive::Ticks { spent: ticks }
        }
    }

    fn has_ended(&self) -> bool {
        self.results.has_changed().is_err()
    }

    fn offer(&mut self, at: u64, frames: u64) {
        let frames = frames.to_usize().unwrap_or(0);
        assert_eq!(
            self.producer
                .offer(sine_from(self.pcm, at, frames), &fixtures::info(at)),
            Ok(()),
            "the transport takes a range on its own axis"
        );
    }

    #[cfg(feature = "analysis-loudness")]
    fn offer_with_origins(
        &mut self,
        at: u64,
        frames: u64,
        media_origin: Option<Duration>,
        visible_origin: Option<Duration>,
    ) {
        let frames = frames.to_usize().unwrap_or(0);
        let mut info = fixtures::info(at);
        info.media_origin = media_origin;
        info.visible_origin = visible_origin;
        assert_eq!(
            self.producer.offer(sine_from(self.pcm, at, frames), &info),
            Ok(()),
            "the transport takes a range on its own axis"
        );
    }

    fn open(source: Source, builder: AnalyzerBuilder<B, TestPools>) -> Self {
        Self::open_with_resume(source, builder, None)
    }

    fn open_with_resume(
        source: Source,
        builder: AnalyzerBuilder<B, TestPools>,
        resume: Option<AnalysisProgress>,
    ) -> Self {
        Self::open_with_settings(
            source,
            builder,
            resume,
            NonZeroU32::new(consts::SCHEDULE_WINDOW_SECONDS)
                .expect("test chunk duration is non-zero"),
            NonZeroUsize::new(8).expect("test drain limit is non-zero"),
            NonZeroU32::new(5).expect("test publish duration is non-zero"),
        )
    }

    fn open_with_settings(
        mut source: Source,
        builder: AnalyzerBuilder<B, TestPools>,
        resume: Option<AnalysisProgress>,
        chunk_seconds: NonZeroU32,
        producer_drain_limit: NonZeroUsize,
        publish_seconds: NonZeroU32,
    ) -> Self {
        let pcm = source.pcm;
        let rate = spec().sample_rate;
        source.pools = Some(builder.pools().clone());
        let log = source.log();
        let (jobs, receiver) = mpsc::channel();
        let (tx, results) = watch::channel(None);
        let (report, reported) = kithara_platform::tokio::sync::oneshot::channel();
        let cancel = CancelToken::root();
        let completion = AnalysisCompletion::new(reported, results.clone(), cancel.clone());
        let (writer, ingest) = ring::open_for(&pools(), rate).expect("test ring fits the pools");
        jobs.send(Job {
            tx,
            rate,
            ingest,
            cancel,
            demand: AnalysisDemand::ALL,
            token: consts::SCHEDULE_TOKEN.into(),
            revision: 0,
            reader: Box::new(source),
            resume,
            report: Some(report),
        })
        .expect("analysis node accepts the test job");

        Self {
            pcm,
            log,
            results,
            completion: Some(completion),
            _jobs: jobs,
            node: NodeHarness::with_settings(
                builder,
                receiver,
                chunk_seconds,
                producer_drain_limit,
                publish_seconds,
            ),
            producer: AnalysisProducer::new(writer, rate, consts::SCHEDULE_TOKEN.into()),
        }
    }

    fn tick(&mut self) {
        let _ = self.node.tick();
    }
}

#[cfg(feature = "analysis-waveform")]
pub(super) fn assert_reader_visible_length_basis(analysis_pcm: &'static [f32]) {
    let source = spec();
    let original_visible_origin = source
        .duration_for(529)
        .expect("visible origin is representable");
    let media_origin = source
        .duration_for(1105)
        .expect("media origin is representable");
    for visible_origin in [None, Some(original_visible_origin)] {
        let mut reader = Source::new(analysis_pcm, 132_829)
            .reporting(Some(132_300))
            .flooring(529);
        reader.at = 529;
        reader.chunk = 44_100;
        reader.media_origin = Some(media_origin);
        reader.visible_origin = visible_origin;
        let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools())
            .with_waveform(crate::consts::NODE_FOLD);
        let mut pass = Pass::open_with_settings(
            reader,
            builder,
            None,
            NonZeroU32::new(16).expect("chunk seconds are non-zero"),
            NonZeroUsize::MIN,
            NonZeroU32::MIN,
        );

        if visible_origin.is_some() {
            assert_eq!(pass.node.tick(), TickResult::Progress);
            assert_eq!(
                pass.calls(),
                [Call::Seek { to: 0, landed: 529 }],
                "a known raw extent schedules before decoding"
            );
            assert!(
                pass.results.borrow().is_none(),
                "seeking does not claim decoded coverage"
            );
        }
        assert_eq!(pass.node.tick(), TickResult::Progress);
        let before = pass.analysis();
        assert_eq!(
            before.extent(),
            visible_origin.map(|_| 132_829),
            "only the original visible basis translates the reported length"
        );
        assert_eq!(
            before.coverage().iter().collect::<Vec<_>>(),
            [&(529..44_629)]
        );
        if visible_origin.is_some() {
            assert_eq!(
                pass.calls(),
                [Call::Seek { to: 0, landed: 529 }, Call::Chunk { at: 529 },],
                "coverage starts at the actual source landing"
            );
        } else {
            assert_eq!(pass.calls(), [Call::Chunk { at: 529 }]);
        }
        assert_eq!(pass.node.tick(), TickResult::Progress);
        let after = pass.analysis();
        assert_eq!(after.extent(), visible_origin.map(|_| 132_829));
        assert_eq!(
            decoded_at(&pass.calls()),
            [529, 44_629],
            "both published spans came from the reader"
        );
        assert_eq!(
            targets(&pass.calls()),
            if visible_origin.is_some() {
                vec![0]
            } else {
                Vec::new()
            },
            "only a known visible basis permits scheduled raw access"
        );
        assert_eq!(
            after.coverage().iter().collect::<Vec<_>>(),
            [&(529..88_729)]
        );
        assert_eq!(after.media_origin(), Some(media_origin));
        assert!(after.waveform().is_some());
    }
}

fn targets(calls: &[Call]) -> Vec<u64> {
    calls
        .iter()
        .filter_map(|call| match call {
            Call::Seek { to, .. } => Some(*to),
            _ => None,
        })
        .collect()
}

fn decoded_at(calls: &[Call]) -> Vec<u64> {
    calls
        .iter()
        .filter_map(|call| match call {
            Call::Chunk { at } => Some(*at),
            _ => None,
        })
        .collect()
}

fn least_runs() -> usize {
    let chunk = u64::from(fixtures::consts::FIXTURES_SR)
        .saturating_mul(u64::from(consts::SCHEDULE_WINDOW_SECONDS));
    usize::try_from(consts::SCHEDULE_EXTENT.div_ceil(chunk)).unwrap_or(usize::MAX)
}

fn run_lengths(calls: &[Call]) -> Vec<usize> {
    let mut out = Vec::new();
    for call in calls {
        match call {
            Call::Seek { .. } => out.push(0),
            Call::Chunk { .. } => {
                if let Some(last) = out.last_mut() {
                    *last += 1;
                }
            }
            _ => {}
        }
    }
    out
}

#[kithara::test]
async fn a_scheduled_pass_seeks_before_it_decodes_anything(analysis_pcm: &'static [f32]) {
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.drive(2).await;

    // Four fixed one-second chunks start with chunk one, the midpoint of the
    // first half of the track.
    assert_eq!(
        pass.calls().first(),
        Some(&Call::Seek {
            to: 44_100,
            landed: 44_100,
        }),
        "the source reports its length, so where the run goes is known before \
         the first chunk is decoded"
    );
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn partially_removed_priming_preserves_media_zero(analysis_pcm: &'static [f32]) {
    for (chunk, prefix) in [(256, 0), (8_820, 0), (256, 256), (8_820, 256)] {
        let mut source = Source::new(analysis_pcm, 2_105)
            .flooring(529)
            .reporting(Some(1_576))
            .chunking(chunk);
        source.media_origin = Some(spec().duration_for(1_105).expect("media origin"));
        source.visible_origin = Some(spec().duration_for(529).expect("visible origin"));
        let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_local_peak_rms();
        let media = source.media_origin;
        let visible = source.visible_origin;
        let mut pass = Pass::open(source, builder);
        if prefix > 0 {
            pass.offer_with_origins(0, prefix, media, visible);
        }
        assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
        let completion = pass.completion.take().expect("completion");
        let AnalysisOutcome::Incomplete(progress) = completion.outcome().await else {
            panic!("only the removed priming must remain uncovered");
        };
        let analysis = progress.analysis();
        assert_eq!(analysis.missing(), vec![prefix..529]);
        let series = analysis.local_peak_rms().expect("local result");
        assert_eq!(series.mapping_offset(), 1_105);
        assert_eq!(series.processed_frames(), 4_000);
        assert_eq!(series.blocks()[0].range(), 0..4_000);
        progress.write_to(&mut Vec::new()).expect("valid archive");
    }
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn short_reader_cannot_erase_or_retry_producer_coverage(analysis_pcm: &'static [f32]) {
    let origin = spec().duration_for(1_024).expect("origin");
    for resumed in [false, true] {
        let mut source = Source::new(analysis_pcm, 4_096);
        source.media_origin = Some(origin);
        let bars = std::iter::once(1_024..9_844).collect();
        let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools())
            .with_local_peak_rms()
            .with_weighted_loudness(crate::WeightedPreparation::new(7, bars).expect("bar"));
        let resume = resumed.then(|| {
            let rate = spec().sample_rate;
            let mut pass = builder
                .build(rate, consts::SCHEDULE_TOKEN.into(), 0, AnalysisDemand::ALL)
                .expect("combined pass");
            for (at, frames) in [(1_024, 8_820), (0, 4_096)] {
                let mut audio = decoded(analysis_pcm, builder.pools(), at, frames);
                audio.meta.media_origin = Some(origin);
                audio.meta.visible_origin = Some(Duration::ZERO);
                pass.push(&audio, &mut crate::analyzer::Extent::default(), None)
                    .expect("checkpoint input");
            }
            pass.progress(None, false, rate.into(), Some(45_124))
                .expect("checkpoint")
        });
        let mut pass = Pass::open_with_resume(source, builder, resume);
        if !resumed {
            pass.offer_with_origins(1_024, 8_820, Some(origin), Some(Duration::ZERO));
        }
        assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
        assert_eq!(pass.calls().last(), Some(&Call::PastEof { to: 4_096 }));
        let completion = pass.completion.take().expect("completion");
        let AnalysisOutcome::Incomplete(progress) = completion.outcome().await else {
            panic!("the weighted prefix must remain incomplete");
        };
        let analysis = progress.analysis();
        assert_eq!(analysis.extent(), Some(9_844));
        assert_eq!(
            analysis
                .weighted_loudness()
                .expect("prefix")
                .covered_frames(),
            4_096
        );
        assert_eq!(
            analysis.local_peak_rms().expect("local").source_frames(),
            9_844
        );
        progress.write_to(&mut Vec::new()).expect("valid archive");
    }
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn local_pass_skips_removed_priming_after_seek_to_zero(analysis_pcm: &'static [f32]) {
    let origin = spec().duration_for(1_024).expect("origin");
    for prepared in [false, true] {
        let mut source = Source::new(analysis_pcm, 1_152)
            .flooring(1_024)
            .reporting(Some(128));
        source.media_origin = Some(origin);
        source.visible_origin = Some(origin);
        let mut builder =
            AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_local_peak_rms();
        if prepared {
            let bars = std::iter::once(1_024..1_152).collect();
            let preparation = crate::WeightedPreparation::new(7, bars).expect("bar");
            builder = builder.with_weighted_loudness(preparation);
        }
        let mut pass = Pass::open(source, builder);
        assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
        assert_eq!(targets(&pass.calls()), vec![0]);
        let completion = pass.completion.take().expect("completion");
        let AnalysisOutcome::Incomplete(progress) = completion.outcome().await else {
            panic!("removed priming must remain uncovered");
        };
        let analysis = progress.analysis();
        assert_eq!(analysis.missing(), vec![0..1_024]);
        let series = analysis.local_peak_rms().expect("local result");
        assert_eq!(series.blocks().len(), 1);
        assert_eq!(series.blocks()[0].range(), 0..512);
        assert!(series.coverage().covers(&(1_024..1_152)));
        if prepared {
            let weighted = analysis.weighted_loudness().expect("prepared powers");
            assert_eq!(weighted.covered_frames(), 0);
            assert_eq!(weighted.bars()[0].power(), None);
            assert!(analysis.loudness().is_none());
        }
    }
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn trimmed_producer_offer_still_backfills_reachable_priming(analysis_pcm: &'static [f32]) {
    let origin = spec().duration_for(1_024).expect("origin");
    for prepared in [false, true] {
        let mut source = Source::new(analysis_pcm, 45_124)
            .chunking(512)
            .reporting(Some(45_124));
        source.media_origin = Some(origin);
        source.visible_origin = Some(Duration::ZERO);
        let mut builder =
            AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_local_peak_rms();
        if prepared {
            builder = builder.with_weighted_loudness(
                crate::WeightedPreparation::new(7, std::iter::once(1_024..45_124).collect())
                    .expect("bar"),
            );
        } else {
            builder = builder.with_loudness();
        }
        let mut pass = Pass::open(source, builder);
        pass.offer_with_origins(1_024, 8_820, Some(origin), Some(Duration::ZERO));
        assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
        assert!(targets(&pass.calls()).contains(&0));
        let completion = pass.completion.take().expect("completion");
        let AnalysisOutcome::Complete(progress) = completion.outcome().await else {
            panic!("reachable priming must complete");
        };
        let analysis = progress.analysis();
        assert!(analysis.missing().is_empty());
        let series = analysis.local_peak_rms().expect("local result");
        assert_eq!(series.mapping_offset(), 1_024);
        assert_eq!(series.blocks().len(), 2);
        assert!(analysis.loudness().is_some());
        if prepared {
            let weighted = analysis.weighted_loudness().expect("prepared powers");
            assert_eq!(weighted.covered_frames(), 45_124);
            assert!(weighted.bars()[0].power().is_some());
        }
    }
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn trimmed_producer_offer_on_stripped_priming_retires_zero_once(
    analysis_pcm: &'static [f32],
) {
    let origin = spec().duration_for(1_024).expect("origin");
    let mut source = Source::new(analysis_pcm, 1_152)
        .flooring(1_024)
        .reporting(Some(128));
    source.media_origin = Some(origin);
    source.visible_origin = Some(origin);
    let bars = std::iter::once(1_024..1_152).collect();
    let preparation = crate::WeightedPreparation::new(7, bars).expect("bar");
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools())
        .with_local_peak_rms()
        .with_weighted_loudness(preparation);
    let mut pass = Pass::open(source, builder);
    pass.offer_with_origins(1_024, 64, Some(origin), Some(origin));
    assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
    assert_eq!(targets(&pass.calls()), vec![0]);
    let completion = pass.completion.take().expect("completion");
    let AnalysisOutcome::Incomplete(progress) = completion.outcome().await else {
        panic!("stripped priming must remain uncovered");
    };
    let analysis = progress.analysis();
    assert_eq!(analysis.missing(), vec![0..1_024]);
    let series = analysis.local_peak_rms().expect("local result");
    assert_eq!(series.blocks().len(), 1);
    assert_eq!(series.blocks()[0].range(), 0..512);
    let weighted = analysis.weighted_loudness().expect("prepared powers");
    assert_eq!(weighted.covered_frames(), 0);
    assert_eq!(weighted.bars()[0].power(), None);
    assert!(analysis.loudness().is_none());
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn weighted_preparation_starts_at_zero_and_refuses_a_producer_island(
    analysis_pcm: &'static [f32],
) {
    let frames = consts::SCHEDULE_EXTENT;
    for opening in [0, frames / 2] {
        let preparation = crate::WeightedPreparation::new(7, std::iter::once(0..frames).collect())
            .expect("exact bounds");
        let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools())
            .with_weighted_loudness(preparation);
        let mut pass = Pass::open(Source::new(analysis_pcm, frames), builder);
        if opening > 0 {
            pass.offer(0, opening);
        }
        pass.offer(frames / 2 + 1024, 1024);
        assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
        let calls = pass.calls();
        assert_eq!(targets(&calls).first(), Some(&opening));
        let decoded = decoded_at(&calls);
        assert!(decoded.iter().all(|at| *at >= opening));
        assert!(decoded.windows(2).all(|pair| pair[0] <= pair[1]));
        let analysis = pass.analysis();
        assert!(analysis.is_complete());
        assert!(analysis.energy().is_none());
        assert_eq!(
            analysis
                .weighted_loudness()
                .expect("weighted result")
                .covered_frames(),
            frames
        );
    }
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn ordered_runs_cross_coarse_seek_preroll(analysis_pcm: &'static [f32]) {
    let frames = consts::SCHEDULE_EXTENT;
    let second = u64::from(spec().sample_rate.get());
    let preparation =
        crate::WeightedPreparation::new(7, std::iter::once(0..frames).collect()).expect("bounds");
    let builder =
        AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_weighted_loudness(preparation);
    let mut pass = Pass::open(
        Source::new(analysis_pcm, frames).snapping(2 * second),
        builder,
    );
    pass.offer(0, second);
    assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
    assert_eq!(
        pass.calls().first(),
        Some(&Call::Seek {
            to: second,
            landed: 0
        })
    );
    let analysis = pass.analysis();
    assert!(analysis.is_complete());
    assert_eq!(
        analysis
            .weighted_loudness()
            .expect("weighted")
            .covered_frames(),
        frames
    );
}

#[kithara::test]
async fn a_growing_duration_replaces_the_one_the_schedule_had(analysis_pcm: &'static [f32]) {
    // The source holds twice what it first reports, the way a decode path
    // refines a duration upward as it learns more.
    let short = consts::SCHEDULE_EXTENT / 2;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT)
            .reporting(Some(short))
            .refining(),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.drive(2).await;
    assert_eq!(
        targets(&pass.calls()),
        vec![0],
        "the first run is a fixed chunk inside the length reported so far"
    );

    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );
    assert!(
        pass.analysis().coverage().frontier() > short,
        "a larger report must be planned against, not the cached one"
    );
}

#[kithara::test]
async fn a_run_starts_where_the_seek_landed_before_the_next_progressive_chunk(
    analysis_pcm: &'static [f32],
) {
    const SNAP: u64 = 30_000;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).snapping(SNAP),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.drive(8).await;

    let calls = pass.calls();
    assert_eq!(
        calls.first(),
        Some(&Call::Seek {
            to: 44_100,
            landed: 30_000,
        })
    );
    assert_eq!(
        decoded_at(&calls).first(),
        Some(&30_000),
        "decoding starts where the seek landed, not where it was asked to go"
    );

    // The first fixed chunk touched its identity even though the seek landed
    // earlier, so the second half's fixed identity is next.
    pass.drive(consts::TICKS).await;
    let next = targets(&pass.calls()).get(1).copied().unwrap_or(0);
    assert_eq!(next, 132_300);
}

#[kithara::test]
async fn covering_a_track_costs_the_runs_its_chunk_divides_it_into(analysis_pcm: &'static [f32]) {
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );

    let analysis = pass.analysis();
    assert!(
        analysis.is_complete(),
        "a reader that can seek anywhere leaves nothing behind: {:?}",
        analysis.missing()
    );
    let runs = targets(&pass.calls()).len();
    assert!(
        runs <= 2 * least_runs(),
        "{runs} runs for a track {least} of them cover: the schedule is \
         approaching its gaps rather than closing them",
        least = least_runs()
    );
}

#[kithara::test]
async fn a_run_length_is_independent_of_the_detector_window(analysis_pcm: &'static [f32]) {
    let lengths = async |seconds: u32| {
        let mut pass = Pass::open(
            Source::new(analysis_pcm, consts::SCHEDULE_EXTENT),
            scheduled(seconds),
        );
        pass.drive(64).await;
        run_lengths(&pass.calls()).first().copied().unwrap_or(0)
    };

    // The configured one-second schedule chunk is five decoder chunks.
    assert_eq!(lengths(1).await, 5, "a run carries one schedule chunk");
    assert_eq!(
        lengths(2).await,
        5,
        "changing the detector window does not change scheduling"
    );
}

#[kithara::test]
async fn a_covered_opening_is_not_decoded_a_second_time(analysis_pcm: &'static [f32]) {
    let covered = consts::SCHEDULE_EXTENT / 2;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.offer(0, covered);

    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );
    let decoded = decoded_at(&pass.calls());
    assert!(!decoded.is_empty(), "the rest of the track is decoded");
    assert!(
        decoded.iter().all(|at| *at >= covered),
        "a covered range must not be decoded again: {decoded:?}"
    );

    let analysis = pass.analysis();
    assert!(
        analysis.missing().is_empty(),
        "between the producer and the schedule the track is covered: {:?}",
        analysis.missing()
    );
}

#[kithara::test]
async fn a_source_with_no_length_is_decoded_in_order(analysis_pcm: &'static [f32]) {
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).reporting(None),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );

    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );
    let calls = pass.calls();
    assert!(
        targets(&calls).is_empty(),
        "a source with no length is never repositioned"
    );
    assert_eq!(
        pass.analysis().coverage().iter().collect::<Vec<_>>(),
        [&(0..consts::SCHEDULE_EXTENT)],
        "its coverage grows as one run"
    );
    assert!(calls.contains(&Call::Eof), "end of stream ends such a pass");
}

#[kithara::test]
async fn a_pass_ends_when_a_producer_covers_the_last_of_it(analysis_pcm: &'static [f32]) {
    // The reader never delivers, so everything covered came from the
    // producer and nothing can have reached end of stream.
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).stalling(),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.offer(0, consts::SCHEDULE_EXTENT / 2);
    pass.drive(8).await;
    assert!(!pass.has_ended(), "half a track is not a finished pass");

    pass.offer(consts::SCHEDULE_EXTENT / 2, consts::SCHEDULE_EXTENT / 2);
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends on its own"
    );

    let analysis = pass.analysis();
    assert!(
        analysis.is_complete(),
        "the final snapshot covers the whole extent"
    );
    assert!(
        !pass.calls().contains(&Call::Eof),
        "the pass did not wait for its reader to reach the end"
    );
}

#[kithara::test]
async fn a_source_that_over_reports_its_length_still_ends(analysis_pcm: &'static [f32]) {
    // Reports four seconds, holds two.
    let held = consts::SCHEDULE_EXTENT / 2;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, held).reporting(Some(consts::SCHEDULE_EXTENT)),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );

    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "a length that cannot be covered must not hold a pass open"
    );
    let analysis = pass.analysis();
    assert!(
        analysis.coverage().frames() > 0,
        "the pass publishes what it did cover"
    );
    assert!(
        analysis.coverage().frontier() <= held,
        "nothing past what the source holds can be covered"
    );
}

#[kithara::test]
async fn a_snapshot_published_early_describes_the_whole_track(analysis_pcm: &'static [f32]) {
    const EXTENT: u64 = 20 * 44_100;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, EXTENT),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.drive(40).await;
    assert!(!pass.has_ended(), "the pass must still be decoding");

    let analysis = pass.analysis();
    assert!(
        !analysis.missing().is_empty(),
        "this is a snapshot published while coverage is still growing"
    );

    let runs = analysis.coverage().iter().collect::<Vec<_>>();
    assert!(
        runs.len() > 1,
        "coverage must be spread over the source, not one run: {runs:?}"
    );
    assert!(
        runs.first().is_some_and(|run| run.start > 0),
        "an early snapshot must describe more than the opening: {runs:?}"
    );
    assert!(
        runs.last().is_some_and(|run| run.end > EXTENT / 2),
        "coverage must reach the far half of the track: {runs:?}"
    );
}

#[kithara::test]
async fn a_snapping_source_has_its_gaps_closed_rather_than_halved(analysis_pcm: &'static [f32]) {
    // Seeks land on whole 30 000 frames, so a run aimed at a gap's start
    // begins in covered audio and has to read through it to get there.
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).snapping(30_000),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );

    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );
    let analysis = pass.analysis();
    assert!(
        analysis.is_complete(),
        "a gap one run can span must be closed, not halved: {:?}",
        analysis.missing()
    );
    let runs = targets(&pass.calls()).len();
    assert!(
        runs <= 2 * least_runs(),
        "closing the track must cost runs, not a halving sequence: {runs} runs"
    );
}

#[kithara::test]
async fn a_source_that_snaps_out_of_its_own_gaps_still_finishes(analysis_pcm: &'static [f32]) {
    // Seeks land on whole 88 200 frames, so the two gaps left between them
    // are further from a landing than a run is long: the run spends its
    // chunk on covered audio and never reaches them. Each such position
    // costs one run to find out and is then retired, which bounds this.
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).snapping(88_200),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );

    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "a pass that cannot reach a gap must end rather than keep asking"
    );
    let analysis = pass.analysis();
    assert!(
        analysis.coverage().frames() >= consts::SCHEDULE_EXTENT / 2,
        "what the reader can reach is still covered: {}",
        analysis.coverage().frames()
    );
    let runs = targets(&pass.calls()).len();
    assert!(
        runs <= 2 * least_runs(),
        "an unreachable position must be retired, not retried: {runs} runs"
    );
}

#[kithara::test]
async fn a_head_the_source_cannot_reach_is_retired_after_one_chunk(analysis_pcm: &'static [f32]) {
    const FLOOR: u64 = 1000;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).flooring(FLOOR),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );

    assert_eq!(
        pass.analysis().missing(),
        vec![0..FLOOR],
        "only what the source cannot deliver is left over"
    );
    let lengths = run_lengths(&pass.calls());
    assert_eq!(
        lengths.last().copied().unwrap_or(0),
        1,
        "one chunk is enough to learn the aim cannot be met: {lengths:?}"
    );
}

#[kithara::test]
async fn a_pass_with_nothing_left_to_reach_is_settled(analysis_pcm: &'static [f32]) {
    const FLOOR: u64 = 1000;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).flooring(FLOOR),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );

    let analysis = pass.analysis();
    assert!(
        !analysis.is_complete(),
        "the head of this source is out of its own reach"
    );
    assert!(
        analysis.is_settled(),
        "a pass with nowhere left to go holds what the content gives"
    );
}

#[kithara::test]
async fn a_pass_its_reader_cut_short_is_not_settled(analysis_pcm: &'static [f32]) {
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).failing_after(3),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the failed reader ends the pass"
    );

    assert!(
        !pass.analysis().is_settled(),
        "a pass that still had ranges to reach must not pass for a finished one"
    );
}

#[kithara::test(cfg(feature = "analysis-loudness"))]
async fn interrupted_weighted_preparation_keeps_unfinished_bars_unavailable(
    analysis_pcm: &'static [f32],
) {
    let frames = consts::SCHEDULE_EXTENT;
    let preparation = crate::WeightedPreparation::new(7, std::iter::once(0..frames).collect())
        .expect("exact bounds");
    let builder =
        AnalyzerBuilder::<NoResamplerBackend, _>::new(pools()).with_weighted_loudness(preparation);
    let mut pass = Pass::open(Source::new(analysis_pcm, frames).failing_after(3), builder);
    assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
    let analysis = pass.analysis();
    assert!(!analysis.is_complete());
    assert!(!analysis.is_settled());
    let weighted = analysis.weighted_loudness().expect("measured prefix");
    assert!(weighted.covered_frames() < frames);
    assert_eq!(
        weighted.bar(0..frames, 7).expect("prepared bar").power(),
        None
    );
    assert!(weighted.windows().is_empty());
}

#[kithara::test]
async fn a_pass_that_gave_up_still_reports_what_it_never_reached(analysis_pcm: &'static [f32]) {
    // Seeks land on whole 88 200 frames, so the schedule retires positions
    // it cannot reach and ends with the track only partly covered.
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).snapping(88_200),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );

    let analysis = pass.analysis();
    let covered = analysis.coverage().frames();
    assert!(
        covered < consts::SCHEDULE_EXTENT,
        "this source cannot reach all of its own track: {covered}"
    );
    assert!(
        !analysis.is_complete(),
        "a pass that gave up on a range is not a complete one"
    );
    let missing: u64 = analysis.missing().iter().map(FrameSpan::frames).sum();
    assert_eq!(
        missing,
        consts::SCHEDULE_EXTENT - covered,
        "every frame the pass never reached is reported missing: {:?}",
        analysis.missing()
    );
}

#[kithara::test]
fn a_producer_does_not_keep_an_unreachable_position_alive(analysis_pcm: &'static [f32]) {
    // Seeks snap down to whole 88 200 frames, and the opening is already
    // covered, so the position chosen for the middle gap lands back inside
    // covered audio and its run can decode nothing new.
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).snapping(88_200),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    pass.offer(0, 100_000);

    // A producer growing a range at the far end of the track on every tick.
    // That is the producer's coverage, not the run's, and must not keep the
    // position the run cannot reach eligible.
    let mut tail = 160_000;
    for _ in 0..consts::TICKS {
        if pass.has_ended() {
            break;
        }
        if tail < 164_000 {
            pass.offer(tail, 441);
            tail += 441;
        }
        pass.tick();
    }

    assert!(pass.has_ended(), "the pass ends while a producer feeds it");
    let asked = targets(&pass.calls());
    let mut repeats = std::collections::BTreeMap::new();
    for at in &asked {
        *repeats.entry(*at).or_insert(0_usize) += 1;
    }
    let worst = repeats.values().copied().max().unwrap_or(0);
    assert_eq!(
        worst, 1,
        "a position whose run decoded nothing new is retired once, not re-asked \
         for every range a producer happens to fold: {repeats:?}"
    );
}

#[kithara::test]
async fn a_decode_error_still_publishes_what_the_pass_covered(analysis_pcm: &'static [f32]) {
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).failing_after(3),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "a reader that failed ends the pass"
    );

    let analysis = pass.analysis();
    assert!(
        analysis.coverage().frames() > 0,
        "what was decoded before the failure is still an analysis"
    );
    assert!(
        !analysis.missing().is_empty(),
        "the rest of the track is reported missing, not silently dropped"
    );
    let completion = pass.completion.take().expect("the pass has a completion");
    let AnalysisOutcome::Failed {
        error: crate::AnalysisError::Read(_),
        last: Some(last),
    } = completion.outcome().await
    else {
        panic!("read failure carries the last partial publication");
    };
    assert!(!last.analysis().is_settled());
    assert_eq!(last.analysis().revision(), analysis.revision());
    assert_eq!(last.analysis().missing(), analysis.missing());
}

#[kithara::test]
async fn a_run_is_measured_from_where_it_decoded_not_where_it_asked(analysis_pcm: &'static [f32]) {
    // The readers this runs against answer a seek with the position they
    // were asked for while the decoder resumes at a boundary of its own, so
    // a run sized against the seek's answer outlasts its chunk.
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT)
            .snapping(30_000)
            .echoing(),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(
        pass.drive(consts::TICKS).await,
        Drive::Ended,
        "the pass ends"
    );

    let lengths = run_lengths(&pass.calls());
    // A one-second schedule chunk is five decoder chunks.
    assert!(
        lengths.contains(&5),
        "a run must carry the chunk it was sized for: {lengths:?}"
    );
    assert!(
        lengths.iter().all(|len| *len <= 5),
        "no run may outlast the chunk it was sized for: {lengths:?}"
    );
}

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
mod artifacts {
    use kithara_resampler::rubato::RubatoBackend;
    use kithara_signal::FrameSpan;
    use kithara_test_fixtures::analysis_fixtures::analysis_pcm;
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };

    use super::{
        super::{
            super::{analyzer::AnalyzerBuilder, beat::GridParams},
            fixtures::{self, Artifacts, artifacts, assert_agrees, beat_detector},
        },
        Drive, Pass, Source, consts, targets,
    };
    use crate::BeatAnalysisConfig;

    struct Route {
        artifacts: Artifacts,
        lost: u64,
        seeks: usize,
    }

    fn least_runs() -> usize {
        let chunk = u64::from(fixtures::consts::FIXTURES_SR)
            .saturating_mul(u64::from(consts::SCHEDULE_WINDOW_SECONDS));
        usize::try_from(crate::consts::ARTIFACTS_EXTENT.div_ceil(chunk)).unwrap_or(usize::MAX)
    }

    fn beat_pass() -> AnalyzerBuilder<RubatoBackend, TestPools> {
        AnalyzerBuilder::<RubatoBackend, _>::new(pools())
            .with_waveform(crate::consts::HOLD_FOLD)
            .with_beat_config(
                BeatAnalysisConfig::builder()
                    .resampler_backend(RubatoBackend::default())
                    .detector_window_seconds(crate::consts::ARTIFACTS_WINDOW_SECONDS)
                    .detector_overlap_seconds(0)
                    .build(),
            )
            .with_beat_detector(beat_detector(), GridParams::default())
    }

    #[kithara::test(cfg(feature = "analysis-loudness"))]
    async fn weighted_pass_revisits_the_producer_beat_prefix(analysis_pcm: &'static [f32]) {
        let frames = consts::SCHEDULE_EXTENT;
        let mut reference = None;
        for opening in [0, frames / 2, frames] {
            let preparation =
                crate::WeightedPreparation::new(7, std::iter::once(0..frames).collect())
                    .expect("bounds");
            let mut pass = Pass::open(
                Source::new(analysis_pcm, frames),
                beat_pass().with_weighted_loudness(preparation),
            );
            if opening > 0 {
                pass.offer(0, opening);
            }
            assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
            let analysis = pass.analysis();
            assert!(analysis.is_complete());
            let beat = analysis.beat().expect("enabled beat analyzer");
            assert!(beat.unanalysed().is_empty());
            assert!(!beat.artifact().beats().is_empty());
            let weighted = analysis.weighted_loudness().expect("weighted result");
            assert_eq!(weighted.covered_frames(), frames);
            if let Some(expected) = &reference {
                assert_eq!(
                    weighted, expected,
                    "replayed beat PCM must not advance K twice"
                );
                assert_eq!(targets(&pass.calls()).first(), Some(&0));
            } else {
                reference = Some(weighted.clone());
            }
        }
    }

    async fn covered(source: Source, offer: &[(u64, u64)]) -> Route {
        let mut pass = Pass::open(source, beat_pass());
        for (at, frames) in offer {
            pass.offer(*at, *frames);
            pass.drive(2).await;
        }
        assert_eq!(
            pass.drive(consts::TICKS).await,
            Drive::Ended,
            "the pass covers the track"
        );

        let analysis = pass.analysis();
        assert!(
            analysis.missing().is_empty(),
            "this comparison is only about the route, not about coverage: {:?}",
            analysis.missing()
        );
        Route {
            artifacts: artifacts(&analysis),
            seeks: targets(&pass.calls()).len(),
            lost: analysis.beat().map_or(0, |beat| {
                beat.unanalysed().iter().map(FrameSpan::frames).sum()
            }),
        }
    }

    #[kithara::test]
    async fn a_scheduled_route_and_a_linear_one_produce_the_same_artifacts(
        analysis_pcm: &'static [f32],
    ) {
        // The same source, once decoded in order because it reports no
        // length, and once scheduled because it does.
        let linear = covered(
            Source::new(analysis_pcm, crate::consts::ARTIFACTS_EXTENT).reporting(None),
            &[],
        )
        .await;
        assert!(
            !linear.artifacts.1.is_empty(),
            "the harness must find markers at all"
        );
        assert_eq!(linear.seeks, 0, "a source with no length is read in order");

        let scheduled = covered(
            Source::new(analysis_pcm, crate::consts::ARTIFACTS_EXTENT),
            &[],
        )
        .await;
        assert!(
            scheduled.seeks > 1,
            "the other route must really have been scheduled, not read in order"
        );
        assert!(
            scheduled.seeks <= 2 * least_runs(),
            "the same artifacts must not cost a halving sequence to reach: {} runs",
            scheduled.seeks
        );
        // The track is longer than the audio the beat pass can hold, and either
        // route waits for room rather than giving audio up.
        assert_eq!(
            linear.lost, 0,
            "read in order, a track longer than the hold reaches its end whole"
        );
        assert_eq!(
            scheduled.lost, 0,
            "scheduled into fragments, the track still reaches its end whole"
        );
        assert_agrees(
            &linear.artifacts,
            &scheduled.artifacts,
            "scheduled against linear",
        );
    }

    #[kithara::test]
    async fn a_track_half_covered_by_a_producer_agrees_with_one_covered_alone(
        analysis_pcm: &'static [f32],
    ) {
        let linear = covered(
            Source::new(analysis_pcm, crate::consts::ARTIFACTS_EXTENT).reporting(None),
            &[],
        )
        .await;

        // Playback covered the first half in its own decode blocks; the
        // schedule has to take up the rest.
        let block = crate::consts::ARTIFACTS_EXTENT / 16;
        let offered: Vec<(u64, u64)> = (0..8).map(|index| (index * block, block)).collect();
        let mixed = covered(
            Source::new(analysis_pcm, crate::consts::ARTIFACTS_EXTENT),
            &offered,
        )
        .await;
        assert!(mixed.seeks > 0, "the rest of the track had to be scheduled");
        assert_agrees(
            &linear.artifacts,
            &mixed.artifacts,
            "half offered, half scheduled",
        );
    }
}

#[kithara::test]
async fn a_source_hole_reports_incomplete(analysis_pcm: &'static [f32]) {
    const FLOOR: u64 = 1000;
    let mut pass = Pass::open(
        Source::new(analysis_pcm, consts::SCHEDULE_EXTENT).flooring(FLOOR),
        scheduled(consts::SCHEDULE_WINDOW_SECONDS),
    );
    assert_eq!(pass.drive(consts::TICKS).await, Drive::Ended);
    let last = pass.analysis();
    let completion = pass.completion.take().expect("the pass has a completion");
    let AnalysisOutcome::Incomplete(progress) = completion.outcome().await else {
        panic!("unreachable source coverage must report incomplete");
    };
    assert!(progress.analysis().is_settled());
    assert!(!progress.analysis().is_complete());
    assert_eq!(progress.analysis().missing(), vec![0..FLOOR]);
    assert_eq!(progress.analysis().missing(), last.missing());
    assert_eq!(progress.analysis().revision(), last.revision());
}
