use std::{collections::VecDeque, num::NonZeroU32};

#[cfg(feature = "analysis-waveform")]
use kithara_audio::PendingReason;
use kithara_audio::{
    AudioControl, AudioRead, AudioReadError, AudioSession, ChunkOutcome, ReadOutcome, SeekOutcome,
};
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::EventBus;
#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
use kithara_platform::sync::Arc;
#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
use kithara_platform::thread;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_utils::bufpool::{Pools, sample_buffer};
#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
use kithara_test_utils::kithara;
#[cfg(feature = "analysis-beat")]
use unimock::Unimock;
#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
use unimock::{MockFn, matching};

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
use crate::{
    Waveform,
    analyzer::TrackAnalysis,
    beat::{BeatDetector, BeatDetectorMock, BeatMark, RawBeats},
    blob::to_bytes,
};

/// The source axis every fixture in this suite is written on.
pub(super) mod consts {
    pub(in crate::tests) const FIXTURES_SR: u32 = 44_100;
    pub(in crate::tests) const CH: u16 = 2;
    pub(in crate::tests) const CHUNK: u64 = 8820;
}

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(super) type Artifacts = (Waveform, Vec<u64>);

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
struct OneBeatPerWindow;

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
impl BeatDetector for OneBeatPerWindow {
    fn detect(&self, _mono_window: &[f32]) -> Result<RawBeats, kithara_beat::BeatDetectError> {
        Ok(RawBeats::new(
            vec![BeatMark::new(0.25, 0.9)],
            vec![BeatMark::new(0.25, 0.9)],
        ))
    }
}

/// Hand a mocked detector to a component that shares it with a compute pool.
///
/// The analysis node clones its detector into a rayon task and nothing joins
/// that pool, so the last reference dies on whichever thread finishes last.
/// A unimock original verifies in drop and belongs to the thread that built
/// it: reached from a pool thread it panics instead of verifying, which is how
/// run 33752112563 lost
/// `a_scheduled_route_and_a_linear_one_produce_the_same_artifacts`. What the
/// clause would have verified, each of these tests asserts for itself.
#[cfg(feature = "analysis-beat")]
pub(super) fn shareable(mock: Unimock) -> Unimock {
    mock.no_verify_in_drop()
}

/// The node drops its detector wherever the compute pool ends, so a mock
/// [`shareable`] hands out must outlive the thread that built it.
#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
#[kithara::test(native)]
fn a_detector_survives_a_drop_off_the_thread_that_built_it() {
    let detector = shareable(Unimock::new(
        BeatDetectorMock
            .each_call(matching!(_))
            .answers_arc(Arc::new(|_, _| {
                Ok(RawBeats::new(
                    vec![BeatMark::new(0.25, 0.9)],
                    vec![BeatMark::new(0.25, 0.9)],
                ))
            })),
    ));

    thread::spawn(move || drop(detector))
        .join()
        .expect("dropping a detector off-thread must not panic");
}

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(crate) fn beat_detector() -> Box<dyn BeatDetector> {
    Box::new(OneBeatPerWindow)
}

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(super) fn artifacts(snapshot: &TrackAnalysis) -> Artifacts {
    (
        snapshot
            .waveform()
            .cloned()
            .expect("the waveform slot is configured"),
        snapshot
            .beat()
            .map_or_else(Default::default, |beat| beat.artifact().beats().to_vec()),
    )
}

#[cfg(all(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(super) fn assert_agrees(want: &Artifacts, got: &Artifacts, what: &str) {
    assert_eq!(
        to_bytes(&got.0),
        to_bytes(&want.0),
        "{what}: the waveform must be identical"
    );
    assert_eq!(
        got.1.len(),
        want.1.len(),
        "{what}: the same markers must be found"
    );
    for (a, b) in want.1.iter().zip(got.1.iter()) {
        assert!(
            a.abs_diff(*b) <= crate::consts::MARKER_TOLERANCE,
            "{what}: marker moved from {a} to {b}"
        );
    }
}

pub(super) fn spec() -> AudioSpec {
    AudioSpec {
        layout: ChannelLayout::STEREO,
        sample_rate: NonZeroU32::new(consts::FIXTURES_SR).expect("fixture sample rate is non-zero"),
    }
}

pub(super) fn info(frame_offset: u64) -> AudioChunkInfo {
    AudioChunkInfo {
        spec: spec(),
        frame_offset,
        media_origin: Some(Duration::ZERO),
        visible_origin: Some(Duration::ZERO),
        ..Default::default()
    }
}

pub(super) fn sine(pcm: &[f32], frames: usize) -> &[f32] {
    sine_from(pcm, 0, frames)
}

pub(super) fn sine_from(pcm: &[f32], at: u64, frames: usize) -> &[f32] {
    let start = usize::try_from(at).expect("prepared frame offset fits usize");
    &pcm[start * usize::from(consts::CH)..(start + frames) * usize::from(consts::CH)]
}

pub(super) fn chunk(pools: &Pools, samples: &[f32], frame_offset: u64) -> AudioChunk {
    let frames = samples.len() / usize::from(consts::CH);
    AudioChunk::new(
        AudioChunkInfo {
            frames: u32::try_from(frames).unwrap_or(0),
            ..info(frame_offset)
        },
        sample_buffer(pools, samples),
    )
}

pub(super) struct FakeReader {
    bus: EventBus,
    metadata: TrackMetadata,
    outcomes: VecDeque<Result<ChunkOutcome, DecodeError>>,
    #[cfg(feature = "analysis-waveform")]
    wake: Option<kithara_worker::Wake>,
}

impl FakeReader {
    pub(super) fn new(outcomes: VecDeque<Result<ChunkOutcome, DecodeError>>) -> Self {
        Self {
            outcomes,
            bus: EventBus::default(),
            metadata: TrackMetadata::default(),
            #[cfg(feature = "analysis-waveform")]
            wake: None,
        }
    }

    pub(super) fn chunked(pools: &Pools, samples: &[f32], parts: usize) -> Self {
        let per = samples.len().div_ceil(parts.max(1)) / usize::from(consts::CH)
            * usize::from(consts::CH);
        let mut frame_offset = 0;
        let mut outcomes: VecDeque<_> = samples
            .chunks(per.max(usize::from(consts::CH)))
            .map(|part| {
                let at = frame_offset;
                frame_offset += u64::try_from(part.len() / usize::from(consts::CH)).unwrap_or(0);
                Ok(ChunkOutcome::Chunk(Box::new(chunk(pools, part, at))))
            })
            .collect();
        outcomes.push_back(Ok(eof()));
        Self::new(outcomes)
    }

    #[cfg(feature = "analysis-waveform")]
    pub(super) fn pending_with_wake(mut self, wake: kithara_worker::Wake) -> Self {
        self.wake = Some(wake);
        self
    }

    #[cfg(feature = "analysis-waveform")]
    pub(super) fn chunked_with_pending(pools: &Pools, samples: &[f32], parts: usize) -> Self {
        let mut with_pending = VecDeque::new();
        for outcome in Self::chunked(pools, samples, parts).outcomes {
            with_pending.push_back(Ok(pending()));
            with_pending.push_back(outcome);
        }
        Self::new(with_pending)
    }

    #[cfg(feature = "analysis-waveform")]
    pub(super) fn empty() -> Self {
        Self::new(VecDeque::from([Ok(eof())]))
    }

    #[cfg(feature = "analysis-waveform")]
    pub(super) fn failing() -> Self {
        Self::new(VecDeque::from([Err(DecodeError::InvalidData {
            detail: "scripted failure",
        })]))
    }

    #[cfg(feature = "analysis-waveform")]
    pub(super) fn stalled(stalls: usize) -> Self {
        let mut outcomes: VecDeque<_> = (0..stalls).map(|_| Ok(pending())).collect();
        outcomes.push_back(Ok(eof()));
        Self::new(outcomes)
    }
}

pub(super) fn idle_ingest() -> crate::producer::ring::Reader {
    crate::producer::ring::open_for(&kithara_test_utils::bufpool::pools(), spec().sample_rate)
        .expect("test ring fits the pools")
        .1
}

pub(super) fn eof() -> ChunkOutcome {
    ChunkOutcome::Eof {
        position: Duration::ZERO,
    }
}

#[cfg(feature = "analysis-waveform")]
pub(super) fn pending() -> ChunkOutcome {
    ChunkOutcome::Pending {
        reason: PendingReason::Buffering,
        position: Duration::ZERO,
    }
}

impl AudioSession for FakeReader {
    fn duration(&self) -> Option<Duration> {
        None
    }

    fn event_bus(&self) -> &EventBus {
        &self.bus
    }

    fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }
}

impl AudioRead for FakeReader {
    fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        #[cfg(feature = "analysis-waveform")]
        if let Some(wake) = self.wake.take() {
            wake.wake();
            return Ok(pending());
        }
        self.outcomes
            .pop_front()
            .unwrap_or_else(|| Ok(eof()))
            .map_err(Into::into)
    }

    fn position(&self) -> Duration {
        Duration::ZERO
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
}

impl AudioControl for FakeReader {
    fn seek(&mut self, _position: Duration) -> Result<SeekOutcome, AudioReadError> {
        unreachable!("analysis never seeks")
    }
}
