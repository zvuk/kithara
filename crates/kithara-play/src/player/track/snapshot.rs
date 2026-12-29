use kithara_abr::AbrHandle;
use kithara_command::Seq;
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_render::bridge::{Slot, SlotMark};
use kithara_signal::{FrameCount, SegmentId, SessionEpoch, SessionFrame};

use super::state::{Position, TrackStatus};

/// Settled track state and the latest mixer observation.
///
/// The deck owns the effects.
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
    /// Pending transport intent. With `None`, use the applied status.
    pub pending_playing: Option<bool>,
    /// Speed at the consumed frame, or the configured speed without a usable mark.
    pub speed: f32,
    /// Renderer controls confirmed by the lane's receipts.
    pub controls: kithara_warp::WarpControls,
    /// Last media position. A new segment keeps its entry mark until consumption.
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
