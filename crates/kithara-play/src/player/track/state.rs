use std::{
    cell::RefCell,
    collections::{HashSet, VecDeque},
    num::{NonZeroU32, NonZeroU64, NonZeroU128},
};

use kithara_abr::AbrHandle;
use kithara_command::{Receipt, Sender, Seq, When};
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_render::{
    CrossfadeEnvelope, LaneCommand, LaneFrame, LaneId, LaneProtocol, LaneTarget, PcmReceiver,
    bridge::{FadeDir, PlaybackFault, Slot, SlotMark, TrackClock},
};
use kithara_signal::{AudioChunkInfo, FrameCount, SegmentId, SessionEpoch, SessionFrame};
use kithara_sync::SpeedCurve;

use super::super::settings::TrackSettingsChange;
use crate::{ResourceLoad, Settled};

/// A position in a track's media.
pub type Position = Duration;

/// What a track is told to do.
pub enum TrackCommand {
    GainProgram(kithara_render::bridge::SlotGainProgram),
    Load {
        item: ResourceLoad,
        position: Position,
    },
    Play {
        at: When<SessionFrame>,
    },
    Pause {
        at: When<SessionFrame>,
    },
    Seek {
        to: Position,
    },
    /// Places the new position on this session frame, after the lane's declick.
    Jump {
        to: Position,
        at: SessionFrame,
    },
    /// Sets speed and lands the jump on `at` as one lane batch.
    Align {
        to: Position,
        speed: SpeedCurve,
        at: SessionFrame,
    },
    Configure(TrackSettingsChange, When<SessionFrame>),
    /// Replaces the speed programme as one atomic lane batch.
    SetSpeed {
        speed: SpeedCurve,
        at: When<SessionFrame>,
    },
    /// Admits an exact speed edit before publishing its future projection.
    /// Successful conflicting transport cancels preparation; after publication
    /// conflicts are refused until the native receipt.
    AdmitSpeed {
        speed: SpeedCurve,
        at: SessionFrame,
    },
    /// Joins the operation owner's decision with one native lane vote.
    ProposeSpeed {
        speed: SpeedCurve,
        at: SessionFrame,
        participant: kithara_command::Participant,
    },
    /// Opens a new segment at the output route's rate.
    SetHostRate {
        rate: NonZeroU32,
    },
    Fade {
        at: When<SessionFrame>,
        envelope: CrossfadeEnvelope,
        dir: FadeDir,
    },
    PlayAfter {
        track: Slot,
    },
    /// Sets the clock the track keeps through a PCM dropout, for its seated
    /// slot and every later seat.
    Clock(TrackClock),
    /// Supersedes scheduled slot batches without stopping the sounding segment.
    Supersede,
    Release,
    /// Seats a track once: Next attaches its held PCM as soon as it opens;
    /// At(frame) replaces the slot's sounding consumer on that frame.
    Seat {
        slot: Slot,
        at: When<SessionFrame>,
    },
}

/// Where a track stands, as the receipts of its executors left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackStatus {
    Idle,
    Loading,
    Loaded,
    Playing {
        since: SessionFrame,
    },
    Paused {
        at: Position,
    },
    Faded {
        at: SessionFrame,
    },
    Ended {
        at: SessionFrame,
    },
    Failed {
        at: SessionFrame,
        fault: PlaybackFault,
    },
    Released,
}

/// The owner's settled track state and the latest mixer observation.
///
/// A track carries no effects; they belong to its deck:
/// ```compile_fail
/// fn count(snapshot: &kithara_play::TrackSnapshot) -> usize {
///     snapshot.effects.len()
/// }
/// ```
#[derive(Clone)]
pub struct TrackSnapshot {
    /// Ordinary tracks have no musical synchronization mode.
    pub sync: Option<SyncObservation>,
    /// Mixer epoch of a consumed mark with matching source geometry.
    pub consumed_epoch: Option<SessionEpoch>,
    /// Current source segment, even before its first consumed mark.
    pub segment: SegmentId,
    pub output: kithara_render::bridge::SlotOutputSnapshot,
    pub item: TrackId,
    /// None while a background load holds the track off the deck.
    pub slot: Option<Slot>,
    pub status: TrackStatus,
    /// Unconfirmed transport intent; `None` leaves the applied status authoritative.
    pub pending_playing: Option<bool>,
    /// Speed at the consumed frame, or the configured speed without a usable mark.
    pub speed: f32,
    /// Renderer controls confirmed by the lane's receipts.
    pub controls: kithara_warp::WarpControls,
    /// Last known media position; an unconsumed segment retains its exact entry mark.
    pub position: Position,
    /// End of the track on the same media clock as its grid and cues.
    pub duration: Option<Duration>,
    /// Source-cached coverage, independent of the rendered PCM frontier.
    pub cached: Duration,
    pub abr: Option<AbrHandle>,
    pub metadata: TrackMetadata,
    pub mark: Option<SlotMark>,
    pub engine_latency: FrameCount,
    pub ring_depth: FrameCount,
    pub lane_room: usize,
    pub pending_lane: bool,
    pub attached: bool,
    pub declick: FrameCount,
}

impl TrackSnapshot {
    /// A mixer pass can precede this track's next tick.
    /// Keep confirmed progress only for the current epoch and segment.
    pub fn retain_epoch(&mut self, epoch: Option<SessionEpoch>) {
        if self.consumed_epoch.is_some()
            && self.consumed_epoch == epoch
            && self
                .mark
                .is_some_and(|mark| mark.lane.segment == self.segment)
        {
            return;
        }
        self.mark = None;
        self.consumed_epoch = None;
        if let Some(sync) = &mut self.sync {
            sync.accepted = None;
            if matches!(sync.status, SyncStatus::On | SyncStatus::Correcting { .. }) {
                sync.status = SyncStatus::Preparing;
            }
        }
    }
}

impl std::fmt::Debug for TrackSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TrackSnapshot")
            .field("consumed_epoch", &self.consumed_epoch)
            .field("segment", &self.segment)
            .field("sync", &self.sync)
            .field("output", &self.output)
            .field("item", &self.item)
            .field("slot", &self.slot)
            .field("status", &self.status)
            .field("pending_playing", &self.pending_playing)
            .field("speed", &self.speed)
            .field("controls", &self.controls)
            .field("position", &self.position)
            .field("duration", &self.duration)
            .field("cached", &self.cached)
            .field("abr", &self.abr.is_some())
            .field("metadata", &self.metadata)
            .field("mark", &self.mark)
            .field("engine_latency", &self.engine_latency)
            .field("ring_depth", &self.ring_depth)
            .field("lane_room", &self.lane_room)
            .field("pending_lane", &self.pending_lane)
            .field("attached", &self.attached)
            .field("declick", &self.declick)
            .finish()
    }
}

/// The track owner reports intent separately from consumed progress.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyncObservation {
    pub requested: bool,
    pub status: SyncStatus,
    /// Host revision of the last operation the current mark reached.
    /// A track can start before the first Host tempo edit.
    pub accepted: Option<(SessionEpoch, Seq)>,
}

/// Only On and Correcting confirm consumption of the current program.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncStatus {
    Off,
    WaitingForGrid { required: Position },
    Preparing,
    Scheduled { at: SessionFrame },
    Correcting { remaining: FrameCount },
    On,
    Unsyncable,
}

impl AsMut<Self> for TrackSnapshot {
    fn as_mut(&mut self) -> &mut Self {
        self
    }
}

impl AsRef<Self> for TrackSnapshot {
    fn as_ref(&self) -> &Self {
        self
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Extent {
    pub(super) duration: Option<Duration>,
    /// Raw source time of content zero.
    pub(super) media_origin: Option<Duration>,
}

impl Extent {
    pub(super) fn of(source: Option<AudioChunkInfo>) -> Self {
        Self {
            duration: source.and_then(|info| info.media_end),
            media_origin: source.and_then(|info| info.media_origin),
        }
    }
}

/// Admission and dispatcher retirement of one source channel.
#[derive(Default)]
pub(super) enum Lane {
    #[default]
    None,
    Opening(Sender<LaneProtocol>),
    Registered {
        id: LaneId,
        sender: Sender<LaneProtocol>,
    },
    RetiringOpen(Sender<LaneProtocol>),
    Retiring {
        id: LaneId,
        sender: Sender<LaneProtocol>,
        release: Option<Seq>,
    },
}

impl Lane {
    pub(super) fn sender(&self) -> Option<&Sender<LaneProtocol>> {
        match self {
            Self::Opening(sender) | Self::Registered { sender, .. } => Some(sender),
            _ => None,
        }
    }

    pub(super) fn sender_mut(&mut self) -> Option<&mut Sender<LaneProtocol>> {
        match self {
            Self::Opening(sender) | Self::Registered { sender, .. } => Some(sender),
            _ => None,
        }
    }

    pub(super) fn available(&self) -> usize {
        self.sender().map_or(0, Sender::available)
    }

    pub(super) fn receipt(&mut self) -> Option<Receipt<LaneProtocol>> {
        match self {
            Self::None => None,
            Self::Opening(sender)
            | Self::Registered { sender, .. }
            | Self::RetiringOpen(sender)
            | Self::Retiring { sender, .. } => sender.receipts().next(),
        }
    }

    pub(super) fn resident(&self) -> Option<LaneId> {
        match self {
            Self::Registered { id, .. } => Some(*id),
            _ => None,
        }
    }

    pub(super) fn loaded(&mut self, id: LaneId) {
        *self = match std::mem::take(self) {
            Self::Opening(sender) => Self::Registered { id, sender },
            Self::RetiringOpen(sender) => Self::Retiring {
                id,
                sender,
                release: None,
            },
            state => state,
        };
    }

    pub(super) fn retire(&mut self) {
        *self = match std::mem::take(self) {
            Self::Opening(sender) => Self::RetiringOpen(sender),
            Self::Registered { id, sender } => Self::Retiring {
                id,
                sender,
                release: None,
            },
            state => state,
        };
    }

    pub(super) fn retiring(&self) -> bool {
        matches!(self, Self::RetiringOpen(_) | Self::Retiring { .. })
    }

    pub(super) fn release_needed(&self) -> Option<LaneId> {
        match self {
            Self::Retiring {
                id, release: None, ..
            } => Some(*id),
            _ => None,
        }
    }

    pub(super) fn release_seq(&self) -> Option<Seq> {
        match self {
            Self::Retiring { release, .. } => *release,
            _ => None,
        }
    }

    pub(super) fn releasing(&mut self, seq: Option<Seq>) {
        if let Self::Retiring { release, .. } = self {
            *release = seq;
        }
    }
}

pub(super) struct Loading {
    pub(super) seq: Seq,
    /// The opened source's consumer, until a deck batch takes it.
    pub(super) opened: Option<Box<PcmReceiver>>,
    pub(super) speed: Option<(SpeedCurve, f32)>,
    pub(super) host_rate: Option<NonZeroU32>,
}

pub(super) struct LaneOperation {
    pub(super) seq: Seq,
    pub(super) basis: Vec<(LaneTarget, Option<Seq>)>,
    pub(super) ordinal: usize,
    pub(super) when: When<LaneFrame>,
    pub(super) segment: SegmentId,
    pub(super) command: LaneCommand,
    pub(super) applied: bool,
}

impl LaneOperation {
    pub(super) fn is_projected(&self, current: &HashSet<Seq>) -> bool {
        self.applied || self.basis.is_empty() || current.contains(&self.seq)
    }

    fn effective_at(&self) -> Option<LaneFrame> {
        match self.command {
            LaneCommand::Segment { id, .. } => Some(LaneFrame {
                segment: id,
                frame: 0,
            }),
            _ => match self.when {
                When::At(at) => Some(at),
                _ => None,
            },
        }
    }

    pub(super) fn frame_for(&self, segment: SegmentId) -> Option<u64> {
        self.effective_at()
            .filter(|at| at.segment == segment)
            .map(|at| at.frame)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PlaybackAction {
    Start,
    Stop,
    Detach,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PlaybackQuery {
    Admission,
    Receipt,
}

pub(super) struct PlaybackOperation {
    pub(super) seq: Option<Seq>,
    pub(super) segment: SegmentId,
    pub(super) basis: Vec<(Slot, Option<Seq>)>,
    pub(super) action: Option<PlaybackAction>,
    pub(super) fade: Option<FadeDir>,
    /// A later applied transport already determines this operation's status.
    pub(super) obsolete: bool,
    /// The newest applied envelope descendant of this pending transport.
    pub(super) transparent: Option<Seq>,
}

pub(super) enum Configuring {
    Apply(TrackSettingsChange),
    Unchanged,
    Send(When<LaneFrame>, TrackSettingsChange),
}

/// Every end-projection input except the observation point.
/// Within one plan the exact source law reaches its endpoint at the same
/// lane frame from any last source observation.
#[derive(Clone, PartialEq)]
pub(super) struct EndPlan {
    pub(super) source: (Option<u64>, u64, Option<NonZeroU64>),
    pub(super) basis: AudioChunkInfo,
    pub(super) endpoint: (u128, NonZeroU128),
    pub(super) speed: u32,
    pub(super) sample_rate: NonZeroU32,
    pub(super) declick: FrameCount,
}

/// The lane frame where the source reaches its endpoint under one plan.
pub(super) struct ProjectedEnd {
    pub(super) plan: EndPlan,
    pub(super) frame: u64,
}

/// Live operations in lane order, with untimed operations first.
#[derive(Default)]
pub(super) struct LaneCommands {
    pub(super) admission: Option<super::super::publication::SpeedAdmission>,
    commands: Vec<LaneOperation>,
    pub(super) receipts: VecDeque<Settled<LaneFrame>>,
    projected_end: RefCell<Option<ProjectedEnd>>,
}

impl LaneCommands {
    pub(super) fn operations(&self) -> &[LaneOperation] {
        self.commands.as_slice()
    }

    pub(super) fn cached_end(&self, plan: &EndPlan, after: u64) -> Option<u64> {
        self.projected_end
            .borrow()
            .as_ref()
            .filter(|projected| &projected.plan == plan && projected.frame >= after)
            .map(|projected| projected.frame)
    }

    pub(super) fn cache_end(&self, plan: EndPlan, frame: u64) {
        *self.projected_end.borrow_mut() = Some(ProjectedEnd { plan, frame });
    }

    pub(super) fn timed(&self, segment: SegmentId) -> &[LaneOperation] {
        let first = self
            .commands
            .partition_point(|op| op.effective_at().is_none_or(|at| at.segment < segment));
        let rest = &self.commands[first..];
        let count = rest.partition_point(|op| op.frame_for(segment).is_some());
        &rest[..count]
    }

    pub(super) fn untimed(&self) -> impl Iterator<Item = &LaneOperation> {
        self.commands
            .iter()
            .take_while(|op| op.effective_at().is_none())
    }

    pub(super) fn invalidate_end(&mut self) {
        *self.projected_end.get_mut() = None;
    }

    fn order(&mut self) {
        self.commands
            .sort_unstable_by_key(|op| (op.effective_at(), op.seq, op.ordinal));
        self.invalidate_end();
    }

    pub(super) fn submit(&mut self, operations: impl IntoIterator<Item = LaneOperation>) {
        self.commands.extend(operations);
        self.order();
    }

    pub(super) fn clear(&mut self) {
        self.admission = None;
        self.commands.clear();
        *self.projected_end.get_mut() = None;
    }

    pub(super) fn retain(&mut self, keep: impl FnMut(&LaneOperation) -> bool) {
        let before = self.commands.len();
        self.commands.retain(keep);
        if self.commands.len() != before {
            *self.projected_end.get_mut() = None;
        }
    }

    /// Folds applied speed history that an applied constant speed of
    /// `segment` at or before the consumed lane frame `through` supersedes.
    /// Every projection reads from a consumed mark onwards.
    /// A constant law does not depend on the replaced law, so earlier
    /// speed operations no longer change any answer.
    /// The newest applied speed operation by sequence stays.
    /// The prepared start law reads it by sequence, not by frame, even after
    /// a pending speed is refused.
    pub(super) fn fold_superseded_speeds(&mut self, segment: SegmentId, through: u64) {
        let key = |operation: &LaneOperation| {
            let speed = operation.applied
                && operation.segment == segment
                && matches!(operation.command, LaneCommand::SetSpeed(_));
            speed
                .then(|| operation.frame_for(segment))
                .flatten()
                .map(|frame| (frame, operation.seq, operation.ordinal))
        };
        let Some(anchor) = self
            .commands
            .iter()
            .filter(|operation| {
                matches!(
                    operation.command,
                    LaneCommand::SetSpeed(SpeedCurve::Constant(_))
                )
            })
            .filter_map(key)
            .filter(|(frame, _, _)| *frame <= through)
            .max()
        else {
            return;
        };
        let newest = self
            .commands
            .iter()
            .filter(|operation| operation.applied)
            .filter(|operation| match operation.command {
                LaneCommand::Segment { id, .. } => id == segment,
                LaneCommand::SetSpeed(_) => operation.segment == segment,
                _ => false,
            })
            .map(|operation| (operation.seq, operation.ordinal))
            .max();
        self.retain(|operation| {
            key(operation).is_none_or(|key| key >= anchor)
                || Some((operation.seq, operation.ordinal)) == newest
        });
    }

    pub(super) fn applied(
        &mut self,
        seq: Seq,
        at: LaneFrame,
    ) -> impl Iterator<Item = (When<LaneFrame>, &LaneOperation)> {
        let mut requested = None;
        for operation in self
            .commands
            .iter_mut()
            .filter(|operation| operation.seq == seq)
        {
            requested = Some(std::mem::replace(&mut operation.when, When::At(at)));
            operation.applied = true;
        }
        self.order();
        self.commands
            .iter()
            .filter(move |operation| operation.seq == seq)
            .filter_map(move |operation| requested.map(|when| (when, operation)))
    }
}

pub(super) enum PlannedChange<'a> {
    Speed(&'a SpeedCurve),
    Jump(Position),
}
