use std::{
    collections::VecDeque,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_audio::{Fetch, TrackStep, WaitingReason};
use kithara_bufpool::PoolRegion;
use kithara_command::{Batch, ChannelConfig, Inbox, Sender, channel};
use kithara_platform::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use kithara_signal::AudioChunkInfo;
use kithara_sync::SpeedCurve;
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
use kithara_test_fixtures::signal::{mean_abs, rms};
use kithara_test_utils::{bufpool::TestPools, kithara};
use kithara_warp::{StretchKind, WarpCapabilities, WarpControls};

use super::{consts, *};
use crate::{LaneCommand, LaneProtocol};

pub(in crate::source) fn keylock_backends() -> impl Iterator<Item = StretchKind> {
    StretchKind::supporting(WarpCapabilities::KEYLOCK)
}

pub(in crate::source) fn flush_deferred<S>(source: &mut S)
where
    S: AudioSource,
{
    let _ = source.prepare_deferred();
    source.finish_deferred();
}

/// The inbox of a lane no player sends to.
pub(in crate::source) fn idle_inbox() -> Inbox<LaneProtocol> {
    channel::<LaneProtocol>(ChannelConfig::builder().build()).1
}

pub(in crate::source) fn source_stage<T>(
    pools: &PoolRegion<TestPools>,
    source: T,
    spec: AudioSpec,
) -> WarpSource<T, TestPools>
where
    T: AudioSource<Chunk = AudioChunk>,
{
    source_stage_with_quantum(pools, source, spec, 128)
}

pub(in crate::source) fn source_stage_with_quantum<T>(
    pools: &PoolRegion<TestPools>,
    source: T,
    spec: AudioSpec,
    quantum_frames: usize,
) -> WarpSource<T, TestPools>
where
    T: AudioSource<Chunk = AudioChunk>,
{
    let config = kithara_warp::WarpConfig::builder()
        .render_quantum_frames(NonZeroUsize::new(quantum_frames).expect("test quantum is non-zero"))
        .build();
    let warp = kithara_warp::Warp::new((), &config);
    let renderer = warp.renderer(spec, pools.clone());
    WarpSource::new(
        source,
        renderer,
        spec,
        pools.clone(),
        LaneSetup {
            inbox: idle_inbox(),
            preload_chunks: NonZeroUsize::new(1).expect("preload"),
            declick: consts::DEFAULT_DECLICK,
        },
    )
}

pub(in crate::source) struct RawSource {
    pub(in crate::source) head: Arc<AtomicU64>,
    pub(in crate::source) chunks: VecDeque<AudioChunk>,
}

impl AudioSource for RawSource {
    type Chunk = AudioChunk;

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        Ok(SeekOutcome::Landed {
            target,
            landed_at: target,
        })
    }

    fn seek_for_render(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seek(target)
    }

    fn set_host_sample_rate(&mut self, _rate: NonZeroU32) {}

    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        None
    }

    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        let Some(chunk) = self.chunks.pop_front() else {
            return TrackStep::Eof;
        };
        self.head.store(
            chunk
                .meta
                .frame_offset
                .saturating_add(u64::from(chunk.meta.frames)),
            Ordering::Release,
        );
        TrackStep::Produced(Fetch::data(chunk))
    }
}

#[cfg(any(
    feature = "stretch-identity",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
pub(in crate::source) struct FailedSource {
    pub(in crate::source) failure: TrackFailureKind,
    pub(in crate::source) chunks: VecDeque<AudioChunk>,
}

#[cfg(any(
    feature = "stretch-identity",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
impl AudioSource for FailedSource {
    type Chunk = AudioChunk;

    fn set_host_sample_rate(&mut self, _rate: NonZeroU32) {}

    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        None
    }

    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        Ok(SeekOutcome::Landed {
            target: position,
            landed_at: position,
        })
    }

    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        self.chunks
            .pop_front()
            .map_or(TrackStep::Failed(self.failure), |chunk| {
                TrackStep::Produced(Fetch::data(chunk))
            })
    }
}

pub(in crate::source) struct RevisionSource {
    pub(in crate::source) discontinuity: Arc<Mutex<SourceDiscontinuity>>,
    pub(in crate::source) chunks: VecDeque<AudioChunk>,
}

impl AudioSource for RevisionSource {
    type Chunk = AudioChunk;

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        Ok(SeekOutcome::Landed {
            target,
            landed_at: target,
        })
    }

    fn set_host_sample_rate(&mut self, _rate: NonZeroU32) {}

    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        None
    }

    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        Some(*self.discontinuity.lock())
    }

    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        self.chunks
            .pop_front()
            .map_or(TrackStep::Blocked(WaitingReason::Waiting), |chunk| {
                TrackStep::Produced(Fetch::data(chunk))
            })
    }
}

pub(in crate::source) struct CountingEofSource {
    pub(in crate::source) discontinuity: Arc<Mutex<Option<SourceDiscontinuity>>>,
    pub(in crate::source) steps: Arc<AtomicU64>,
}

impl AudioSource for CountingEofSource {
    type Chunk = AudioChunk;

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let revision = self
            .discontinuity
            .lock()
            .map_or(0, |stamp| stamp.revision())
            + 1;
        *self.discontinuity.lock() = Some(SourceDiscontinuity::new(
            revision,
            AudioSpec::stereo(NonZeroU32::new(44_100).expect("rate")),
        ));
        Ok(SeekOutcome::Landed {
            target,
            landed_at: target,
        })
    }

    fn set_host_sample_rate(&mut self, _rate: NonZeroU32) {}

    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        None
    }

    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        *self.discontinuity.lock()
    }

    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        self.steps.fetch_add(1, Ordering::AcqRel);
        TrackStep::Eof
    }
}

pub(in crate::source) fn chunk(
    pools: &PoolRegion<TestPools>,
    spec: AudioSpec,
    frame_offset: u64,
    input: &[f32],
) -> AudioChunk {
    const FRAMES: usize = 128;
    chunk_with_frames(
        pools,
        spec,
        frame_offset,
        u32::try_from(FRAMES).expect("fixture frames fit u32"),
        input,
    )
}

pub(in crate::source) fn chunk_with_frames(
    pools: &PoolRegion<TestPools>,
    spec: AudioSpec,
    frame_offset: u64,
    frames: u32,
    input: &[f32],
) -> AudioChunk {
    let samples = usize::try_from(frames)
        .expect("fixture frames fit usize")
        .checked_mul(usize::from(spec.channels()))
        .expect("fixture sample count fits usize");
    let mut buffer = pools
        .get_with_len::<f32>(samples)
        .unwrap_or_else(|error| panic!("test sample buffer: {error}"));
    buffer.copy_from_slice(&input[..samples]);
    AudioChunk::new(
        AudioChunkInfo {
            spec,
            frames,
            frame_offset,
            timestamp: spec
                .duration_for(frame_offset)
                .expect("fixture timestamp fits"),
            end_timestamp: spec
                .duration_for(frame_offset.saturating_add(u64::from(frames)))
                .expect("fixture end timestamp fits"),
            ..Default::default()
        },
        buffer,
    )
}

/// One emitted chunk on the lane axis and the source span it renders.
pub(in crate::source) struct Emitted {
    pub(in crate::source) lane_start: u64,
    pub(in crate::source) source_start: u64,
    pub(in crate::source) revision: u64,
    pub(in crate::source) samples: Vec<f32>,
}

pub(in crate::source) fn speed_batch(speed: f32) -> Batch<LaneProtocol> {
    command_batch(LaneCommand::SetSpeed(SpeedCurve::Constant(speed)))
}

pub(in crate::source) fn command_batch(command: LaneCommand) -> Batch<LaneProtocol> {
    Batch {
        basis: Vec::new(),
        commands: vec![command],
    }
}

/// A lane over constant source audio at unity speed, with the player end
/// of its channel.
pub(in crate::source) fn speed_lane(
    pools: &PoolRegion<TestPools>,
    quarter: &[f32],
) -> (WarpSource<RawSource, TestPools>, Sender<LaneProtocol>) {
    lane_over(pools, 3, |_| quarter, 1.0, (StretchKind::default(), false))
}

/// A lane over `signal` at unity speed, rendered by `backend` with keylock
/// when `keylock`.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn stretch_lane(
    pools: &PoolRegion<TestPools>,
    (backend, keylock): (StretchKind, bool),
    signal: &[f32],
) -> (WarpSource<RawSource, TestPools>, Sender<LaneProtocol>) {
    let chunks = signal.len() / (2 * consts::LANE_CHUNK_FRAMES as usize);
    lane_over(
        pools,
        u32::try_from(chunks).expect("test chunk count fits u32"),
        |index| &signal[index as usize * 2 * consts::LANE_CHUNK_FRAMES as usize..],
        1.0,
        (backend, keylock),
    )
}

/// A lane over `chunks` source chunks of [`consts::LANE_CHUNK_FRAMES`] frames, the
/// `index`th copied from the front of `samples(index)`, starting at `speed` on
/// `backend`, with keylock when `keylock`.
pub(in crate::source) fn lane_over<'a>(
    pools: &PoolRegion<TestPools>,
    chunks: u32,
    samples: impl Fn(u32) -> &'a [f32],
    speed: f32,
    (backend, keylock): (StretchKind, bool),
) -> (WarpSource<RawSource, TestPools>, Sender<LaneProtocol>) {
    let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("test sample rate"));
    let chunks = (0..chunks)
        .map(|index| {
            chunk_with_frames(
                pools,
                spec,
                u64::from(index * consts::LANE_CHUNK_FRAMES),
                consts::LANE_CHUNK_FRAMES,
                samples(index),
            )
        })
        .collect();
    let raw = RawSource {
        chunks,
        head: Arc::new(AtomicU64::new(0)),
    };
    let (lane, inbox) = channel::<LaneProtocol>(ChannelConfig::builder().build());
    let config = kithara_warp::WarpConfig::builder()
        .speed(speed)
        .maybe_controls(
            (keylock.then_some(kithara_warp::Pitch::HELD))
                .map(|pitch| WarpControls::builder().pitch(pitch).build()),
        )
        .backend(backend)
        .render_quantum_frames(NonZeroUsize::new(256).expect("test quantum is non-zero"))
        .build();
    let renderer = kithara_warp::Warp::new((), &config).renderer(spec, pools.clone());
    let source = WarpSource::new(
        raw,
        renderer,
        spec,
        pools.clone(),
        LaneSetup {
            inbox,
            preload_chunks: NonZeroUsize::new(1).expect("preload"),
            declick: consts::DEFAULT_DECLICK,
        },
    );
    (source, lane)
}

/// Steps the lane from output frame `from` until it emitted `until`.
#[kithara::hang_watchdog]
pub(in crate::source) fn emit(
    source: &mut WarpSource<RawSource, TestPools>,
    from: u64,
    until: u64,
) -> Vec<Emitted> {
    let mut emitted = Vec::new();
    let mut cursor = from;
    for _ in 0..4096 {
        hang_tick!();
        if cursor >= until {
            return emitted;
        }
        match source.step_track() {
            TrackStep::Produced(Fetch::Data { data, .. }) => {
                emitted.push(Emitted {
                    lane_start: cursor,
                    source_start: data.meta.frame_offset,
                    revision: data.meta.render_revision,
                    samples: data.samples.to_vec(),
                });
                cursor += u64::from(data.meta.frames);
                if data.meta.frames > 0 {
                    hang_reset!();
                }
            }
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            TrackStep::Eof => panic!(
                "the lane ended at frame {cursor} before {until}; mappings={:?}; raw_head={}; rendered_end={:?}; pending_input={}",
                emitted
                    .iter()
                    .map(|chunk| (
                        chunk.lane_start,
                        chunk.source_start,
                        chunk.samples.len() / 2
                    ))
                    .collect::<Vec<_>>(),
                source.source.head.load(Ordering::Acquire),
                source.warp.rendered_source_end(),
                source.pending_input.is_some(),
            ),
            _ => panic!("the lane failed at frame {cursor} before {until}"),
        }
        flush_deferred(source);
    }
    panic!("the lane stalled at frame {cursor} before {until}");
}

/// A stereo linear chirp, 220 Hz to 1760 Hz: every source frame sounds a
/// frequency of its own, so audio rendered from another frame decorrelates.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn chirp(frames: usize) -> Vec<f32> {
    let signal = kithara_test_fixtures::unit_fixtures::render_chirp();
    assert_eq!(signal.len(), frames * 2);
    signal
}

/// A lane frame as an index into [`lane_pcm`].
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn pcm_index(frame: u64) -> usize {
    usize::try_from(frame).expect("test lane frame fits usize")
}

/// The left channel the lane emitted, indexed by lane frame.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn lane_pcm(emitted: &[Emitted]) -> Vec<f32> {
    emitted
        .iter()
        .flat_map(|chunk| chunk.samples.iter().step_by(2).copied())
        .collect()
}

/// The offset of `rendered` within `reference` around `center` that
/// correlates best, within `reach` frames, and that correlation.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn alignment(
    rendered: &[f32],
    reference: &[f32],
    center: usize,
    reach: usize,
) -> (i64, f64) {
    let energy = |samples: &[f32]| {
        samples
            .iter()
            .map(|&sample| f64::from(sample) * f64::from(sample))
            .sum::<f64>()
    };
    let rendered_energy = energy(rendered);
    (0..=2 * reach)
        .map(|shift| {
            let window = &reference[center - reach + shift..][..rendered.len()];
            let product = rendered
                .iter()
                .zip(window)
                .map(|(&left, &right)| f64::from(left) * f64::from(right))
                .sum::<f64>();
            let correlation = product / (rendered_energy * energy(window)).sqrt();
            (shift as i64 - reach as i64, correlation)
        })
        .fold(
            (0, f64::MIN),
            |best, next| {
                if next.1 > best.1 { next } else { best }
            },
        )
}

/// A stereo train of kicks 24000 frames apart, the first on frame 4800, in
/// silence: each kick sounds on the lane frame its source frame renders on.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn kicks() -> Vec<f32> {
    kithara_test_fixtures::unit_fixtures::stretch_kick_body()
}

/// The frame near `expected` on which a kick of mono `samples` rises to half
/// its peak level.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn kick_onset(samples: &[f32], expected: f64) -> f64 {
    const REACH: usize = 6_000;
    const ENVELOPE_FRAMES: usize = 32;
    let frame: usize = expected.round().as_();
    let start = frame.saturating_sub(REACH);
    let mut envelope = samples[start..frame + REACH]
        .windows(ENVELOPE_FRAMES)
        .map(mean_abs);
    let peak = envelope.clone().fold(0.0_f32, f32::max);
    assert!(peak > 0.1, "the kick must survive rendering");
    let onset = envelope
        .position(|level| level >= peak * 0.5)
        .expect("the kick reaches half its peak");
    (start + onset).as_()
}

/// The widest level change, in dB, of mono `rendered` over 50 ms windows
/// against the left channel of the stereo `tone` it renders.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn tone_level_db(rendered: &[f32], tone: &[f32]) -> f32 {
    const WINDOW: usize = 2_205;
    const HOP: usize = 441;
    let reference = rms(&tone.iter().step_by(2).copied().collect::<Vec<_>>());
    rendered
        .windows(WINDOW)
        .step_by(HOP)
        .map(|window| 20.0 * (rms(window) / reference).log10())
        .fold(0.0, |widest: f32, level| {
            if level.abs() > widest.abs() {
                level
            } else {
                widest
            }
        })
}

/// A stereo 440 Hz sine at half scale: a keylock engine keeps its pitch at
/// any speed, so its output moves between two samples by at most the
/// sine's own step.
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
pub(in crate::source) fn sine(frames: usize) -> Vec<f32> {
    let signal = kithara_test_fixtures::unit_fixtures::render_sine();
    assert_eq!(signal.len(), frames * 2);
    signal
}
