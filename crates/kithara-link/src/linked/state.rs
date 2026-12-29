use kithara_beat::BeatGridModel;
use kithara_command::{Seq, When};
use kithara_config::Config;
use kithara_platform::time::Duration;
pub use kithara_play::SyncStatus;
use kithara_play::{
    Outbox, PlayError, Player, Position, SeekBatch, Settled, Track, TrackClock, TrackCommand,
    TrackSnapshot,
};
use kithara_render::bridge::{Slot, SlotMark};
use kithara_signal::{FrameCount, SegmentId, SessionEpoch, SessionFrame};
use kithara_sync::Coverage;

use crate::{GridAnswer, LinkError, LinkedConfig, TempoTrajectory};

pub trait LinkedPlayer: Player {
    /// Accepts analysis for the current item only: resumes grid waits, applies
    /// silent refinements immediately, and closes sounding phase by the law of
    /// [`LinkConfig`].
    fn grid(&mut self, answer: GridAnswer, out: &mut Outbox<'_>);

    fn lane_room(&self) -> usize;

    /// The lane's required lead while sounding in SYNC; silent players return None.
    fn lead(&self, delivery: FrameCount) -> Option<FrameCount>;

    fn realign(&mut self, trajectory: &TempoTrajectory, at: SessionFrame, out: &mut Outbox<'_>);

    /// Replaces the Host trajectory, changing sounding lanes on each of `frames`,
    /// silent lanes on Next, and withdrawing and replanning any waiting start.
    /// Sounding lanes preserve their media position.
    fn retime(
        &mut self,
        trajectory: &TempoTrajectory,
        frames: &[SessionFrame],
        out: &mut Outbox<'_>,
    );

    fn scope_parts(&self) -> usize;

    /// Enables alignment, including an explicit phase jump while sounding;
    /// an aligned track keeps its alignment and sends nothing. Disabling
    /// alignment sends nothing and preserves in-flight speeds.
    ///
    /// # Errors
    /// Returns the refusal of the speed or jump batch, if one is sent.
    fn sync(&mut self, on: bool, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError>;

    fn synced(&self) -> bool;

    /// A grid refusal can suspend playback alignment without clearing intent.
    fn sync_requested(&self) -> bool {
        self.synced()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(default, check(error = LinkError), fields(value, get(copy)))]
pub struct LinkConfig {
    /// Maximum adjacent speed step used for inaudible phase correction.
    #[config(check = check_epsilon, builder(default = 0.001))]
    epsilon: f32,
    #[config(builder(default = Duration::from_millis(60)))]
    preparation: Duration,
    /// Output window for long corrections, or time planned past a short correction.
    /// The deck renews the plan half this time before it ends.
    #[config(check = check_horizon, builder(default = Duration::from_secs(4)))]
    horizon: Duration,
}

fn check_horizon(horizon: Duration) -> Result<Duration, LinkError> {
    (!horizon.is_zero())
        .then_some(horizon)
        .ok_or(LinkError::Horizon { horizon })
}

fn check_epsilon(epsilon: f32) -> Result<f32, LinkError> {
    positive(epsilon, LinkError::Epsilon { epsilon })
}

fn positive(value: f32, refusal: LinkError) -> Result<f32, LinkError> {
    (value.is_finite() && value > 0.0)
        .then_some(value)
        .ok_or(refusal)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncMode {
    Off,
    On,
    Unsyncable,
    NoGrid,
}

#[derive(Clone, Copy, Debug)]
pub enum Waiting {
    Load {
        required: Position,
    },
    Play {
        required: Position,
        at: When<SessionFrame>,
    },
    Sync {
        required: Position,
    },
    Align {
        required: Position,
    },
    Seek {
        required: Position,
    },
}

impl Waiting {
    pub(super) fn cued(self, position: Position) -> Option<Self> {
        match self {
            Self::Load { .. } => Some(Self::Load { required: position }),
            Self::Play { at, .. } => Some(Self::Play {
                required: position,
                at,
            }),
            Self::Sync { .. } | Self::Align { .. } => None,
            Self::Seek { .. } => Some(self),
        }
    }

    pub(super) fn required(self) -> Position {
        match self {
            Self::Load { required }
            | Self::Play { required, .. }
            | Self::Sync { required }
            | Self::Align { required }
            | Self::Seek { required } => required,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LinkedSnapshot<T> {
    pub track: T,
    pub sync: SyncStatus,
}

impl<T: AsRef<TrackSnapshot>> AsRef<TrackSnapshot> for LinkedSnapshot<T> {
    fn as_ref(&self) -> &TrackSnapshot {
        self.track.as_ref()
    }
}

impl<T: AsMut<TrackSnapshot>> AsMut<TrackSnapshot> for LinkedSnapshot<T> {
    fn as_mut(&mut self) -> &mut TrackSnapshot {
        self.track.as_mut()
    }
}

pub struct Linked<P> {
    pub(super) inner: P,
    pub(super) config: LinkConfig,
    pub(super) grid: Option<BeatGridModel>,
    pub(super) host: TempoTrajectory,
    pub(crate) mode: SyncMode,
    pub(super) clock: TrackClock,
    pub(super) waiting: Option<Waiting>,
    pub(super) correction: Option<(Seq, RunningCorrection)>,
    pub(super) alignment: Option<Cause>,
    pub(super) plan_end: Option<SessionFrame>,
    pub(super) speeds: Vec<(Seq, SpeedOperation)>,
    pub(super) tempo: Option<super::tempo::PendingTempo>,
    pub(super) entries: Vec<Entry>,
    pub(super) staged: Option<Entry>,
    pub(super) continuation: Option<SourceContinuation>,
    pub(super) cue: Option<Cue>,
    pub(super) relocation: Option<Relocation>,
    pub(super) paused_in_place: bool,
}

pub(super) struct SourceContinuation {
    pub(super) admission: ContinuationAdmission,
}

#[derive(Clone, Copy)]
pub(super) enum ContinuationAdmission {
    Preparing,
    Staged(Slot),
    Submitted { to: Slot, seq: Seq },
}

#[derive(Clone, Copy)]
pub(super) struct Relocation {
    pub(super) caller: Seq,
    pub(super) required: Position,
    pub(super) sent: Option<Reissued>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Reissued {
    Lane(Seq),
    Cue(Seq),
    Deck { seq: Seq, applied: Option<bool> },
}

impl From<SeekBatch> for Reissued {
    fn from(batch: SeekBatch) -> Self {
        match batch {
            SeekBatch::Lane(seq) => Self::Lane(seq),
            SeekBatch::Deck(seq) => Self::Deck { seq, applied: None },
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Cue {
    Covered(Position),
    Beat(Position),
    Seek(Position),
}

#[derive(Clone, Copy)]
pub(super) struct Program {
    pub(super) epoch: Option<SessionEpoch>,
    pub(super) revision: Option<(SessionEpoch, Seq)>,
}

impl Program {
    pub(super) fn sent(out: &Outbox<'_>) -> Self {
        Self {
            epoch: out.pass().and_then(|pass| pass.deck.epoch),
            revision: out.pass().and_then(|pass| pass.tempo_revision),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) program: Program,
    pub(super) segment: SegmentId,
    pub(super) admission: EntryAdmission,
}

#[derive(Clone, Copy)]
pub(super) enum EntryAdmission {
    StagedPlay(SessionFrame),
    StagedFade(Option<SessionFrame>),
    Chain(Seq),
    Play(Seq, SessionFrame),
    Replaced(Seq),
    Sent(Seq, Option<SessionFrame>),
    Applied(SessionFrame),
}

#[derive(Clone, Copy)]
pub(super) struct RunningCorrection {
    pub(super) program: Program,
    pub(super) at: SessionFrame,
    pub(super) frames: FrameCount,
    pub(super) segment: SegmentId,
}

pub(super) enum CorrectionState {
    Pending(RunningCorrection, SlotMark),
    Applied(RunningCorrection, u64),
}

#[derive(Clone, Copy)]
pub(super) enum Cause {
    Commanded,
    Drift,
}

pub(super) enum SpeedOperation {
    Correction {
        cause: Cause,
        state: CorrectionState,
    },
    Alignment {
        state: CorrectionState,
        declick: FrameCount,
        coverage: Coverage,
    },
    Relocation {
        state: CorrectionState,
        declick: FrameCount,
        coverage: Coverage,
    },
}

impl<P> Linked<P> {
    #[must_use]
    pub fn new(config: LinkedConfig<P>) -> Self {
        let LinkedConfig {
            inner,
            settings: config,
            trajectory: host,
        } = config;
        Self {
            inner,
            config,
            grid: None,
            host,
            mode: SyncMode::Off,
            clock: TrackClock::Media,
            waiting: None,
            correction: None,
            alignment: None,
            plan_end: None,
            speeds: Vec::new(),
            tempo: None,
            entries: Vec::new(),
            staged: None,
            continuation: None,
            cue: None,
            relocation: None,
            paused_in_place: false,
        }
    }

    pub(super) fn answer_reissued(&mut self, settled: &Settled) {
        if let Some(Relocation {
            sent: Some(Reissued::Deck { seq: sent, applied }),
            ..
        }) = &mut self.relocation
        {
            match settled {
                Settled::Applied { seq, .. } if seq == sent => *applied = Some(true),
                Settled::Rejected { seq, .. } if seq == sent => *applied = Some(false),
                _ => {}
            }
        }
    }

    pub(super) fn keep_clock(&mut self, out: &mut Outbox<'_>)
    where
        P: Track,
    {
        let clock = if self.synced() {
            TrackClock::Session
        } else {
            TrackClock::Media
        };
        if clock == self.clock {
            return;
        }
        match self.inner.apply(TrackCommand::Clock(clock), out) {
            Ok(_) => self.clock = clock,
            Err(error) => tracing::debug!(%error, "the track clock waits for the next pass"),
        }
    }
}

impl SpeedOperation {
    pub(super) fn state(&self) -> &CorrectionState {
        match self {
            Self::Correction { state, .. }
            | Self::Alignment { state, .. }
            | Self::Relocation { state, .. } => state,
        }
    }
}

impl CorrectionState {
    pub(super) fn operation(&self) -> RunningCorrection {
        match self {
            Self::Pending(operation, _) | Self::Applied(operation, _) => *operation,
        }
    }
}
