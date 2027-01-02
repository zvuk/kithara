use kithara_bufpool::HasPool;
use kithara_command::Seq;
use kithara_events::TrackId;
#[cfg(feature = "sources")]
use kithara_play::ResourceSrc;
use kithara_play::{Bound, CrossfadeSettings, Position, SeekBatch, Slot};
use kithara_signal::{SegmentId, SessionFrame};

use crate::{CrossfadeLength::Seconds, event::AdvanceReason, track::TrackSource};

#[derive(Clone, Copy)]
pub(super) enum SeekPosition {
    Held(Position),
    Opening {
        item: TrackId,
        signal_origin: u64,
        to: Position,
    },
    Pending {
        item: TrackId,
        signal_origin: u64,
        sent: Option<SeekBatch>,
        to: Position,
        segment: Option<SegmentId>,
    },
}

impl SeekPosition {
    pub(super) fn target(self) -> Position {
        match self {
            Self::Held(to) | Self::Opening { to, .. } | Self::Pending { to, .. } => to,
        }
    }

    pub(super) fn held(self) -> Option<Position> {
        match self {
            Self::Held(to) => Some(to),
            Self::Opening { .. } | Self::Pending { .. } => None,
        }
    }
}

/// One coherent view of the current track's published playback state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct PlaybackView {
    /// Seconds playable without further network access.
    pub buffered: Option<f64>,
    /// Total media duration in seconds; `None` while unknown.
    pub duration: Option<f64>,
    /// Playback position in seconds; `None` until a stable value exists.
    pub position: Option<f64>,
    /// Whether playback is active.
    pub playing: bool,
}

/// The profile a caller requests for a track switch.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum Transition {
    /// No crossfade; immediate cut.
    None,
    /// Use the queue's configured crossfade.
    Crossfade,
    /// Use an explicit crossfade profile.
    CrossfadeWith { settings: CrossfadeSettings },
}

impl Transition {
    /// Resolves the requested profile against the queue's default.
    #[must_use]
    pub const fn settings(self, default: CrossfadeSettings) -> CrossfadeSettings {
        match self {
            Self::None => CrossfadeSettings {
                duration: Seconds(0.0),
                ..default
            },
            Self::Crossfade => default,
            Self::CrossfadeWith { settings } => settings,
        }
    }
}

/// The submitted entry keeps its original item when a new target replaces it.
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingHandover {
    pub(super) seq: Seq,
    pub(super) item: TrackId,
    pub(super) slot: Slot,
    pub(super) replacement: bool,
    pub(super) reason: AdvanceReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Continuation {
    Load(Seq),
    Entry(Seq),
    Pause(Seq),
    /// A replacement seated stopped on its slot: the executor owns the
    /// exchange until its receipt settles.
    Seat(Seq),
    /// Retry the stopped exchange before applying the requested transport.
    RetrySeat(Seq),
    Removal {
        seq: Seq,
        handover: Seq,
        slot: Slot,
        applied: bool,
    },
}

impl Continuation {
    pub(super) fn seq(self) -> Seq {
        match self {
            Self::Load(seq)
            | Self::Entry(seq)
            | Self::Pause(seq)
            | Self::Seat(seq)
            | Self::RetrySeat(seq)
            | Self::Removal { seq, .. } => seq,
        }
    }
}

/// A flexible entry bound or one exact frame owned by the Queue target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TargetBound {
    Flexible(Bound),
    At(SessionFrame),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MaterialEntry {
    Unbound,
    /// Distinct material keeps its prepared media position.
    Origin,
    Held(Position),
    Bound(Position),
}

impl MaterialEntry {
    pub(super) fn for_reason(reason: AdvanceReason) -> Option<Self> {
        (reason == AdvanceReason::RemovedCurrent).then_some(Self::Origin)
    }

    pub(super) const fn held(self) -> Option<Position> {
        match self {
            Self::Held(to) => Some(to),
            Self::Unbound | Self::Origin | Self::Bound(_) => None,
        }
    }

    pub(super) const fn position(self) -> Option<Position> {
        match self {
            Self::Held(to) | Self::Bound(to) => Some(to),
            Self::Unbound | Self::Origin => None,
        }
    }
}

/// The transition the queue carries out, and why.
#[derive(Clone, Copy, Debug)]
pub(super) struct Target {
    pub(super) to: TrackId,
    pub(super) bound: Option<TargetBound>,
    pub(super) settings: CrossfadeSettings,
    pub(super) transition: Transition,
    pub(super) reason: AdvanceReason,
    pub(super) playing: bool,
    /// Scheduled ahead of the current track's end rather than pressed.
    pub(super) auto: bool,
    /// The withdrawn transition that awaits its receipt.
    pub(super) stale: Option<Seq>,
    pub(super) continued: Option<Continuation>,
    pub(super) repeat: Option<Seq>,
    pub(super) chained: bool,
    pub(super) material: Option<MaterialEntry>,
}

impl Target {
    pub(super) const fn needs_cut(&self) -> bool {
        matches!(
            self.material,
            Some(MaterialEntry::Bound(_) | MaterialEntry::Origin)
        )
    }

    pub(super) fn seated(&self) -> bool {
        matches!(self.continued, Some(Continuation::Seat(_)))
    }

    pub(super) fn awaits_seat(&self) -> bool {
        self.seated() || matches!(self.continued, Some(Continuation::RetrySeat(_)))
    }

    pub(super) fn set_playing(&mut self, playing: bool) {
        if self.playing != playing
            && !self.awaits_seat()
            && !matches!(self.continued, Some(Continuation::Removal { .. }))
        {
            self.continued = None;
        }
        self.playing = playing;
    }
}

/// Where a new track lands in the queue's internal `Vec`.
#[derive(Clone, Copy, Debug)]
pub(super) enum Placement {
    /// Push past the tail - used by `Queue::append`.
    Append,
    /// Insert at a caller-resolved position - used by `Queue::insert`
    /// after it looks up `after_id`.
    At(usize),
}

pub(super) fn extract_track_name<S>(source: &TrackSource<S>) -> String
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    match source {
        TrackSource::Opener { name, .. } => name.to_string(),
        #[cfg(feature = "sources")]
        TrackSource::Uri(s) => name_from_raw(s),
        #[cfg(feature = "sources")]
        TrackSource::Config(cfg) => name_from_src(cfg.source()),
    }
}

#[cfg(feature = "sources")]
fn name_from_src(src: &ResourceSrc) -> String {
    match src {
        ResourceSrc::Url(url) => {
            let path = url.path();
            name_from_raw(path)
        }
        ResourceSrc::Path(p) => p.file_name().map_or_else(
            || "Unknown".to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
    }
}

#[cfg(feature = "sources")]
fn name_from_raw(s: &str) -> String {
    s.rsplit('/')
        .find(|seg| !seg.is_empty())
        .unwrap_or("Unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn cached_position_known_nan_canonicalises_to_unknown() {
        assert!(Position::try_from_secs_f64(f64::NAN).is_err());
    }

    #[kithara::test]
    fn a_target_carries_its_transition_and_reason() {
        let bound = Some(TargetBound::Flexible(Bound::AtOrAfter(SessionFrame::new(
            64,
        ))));
        let target = Target {
            playing: true,
            to: TrackId(5),
            bound,
            settings: CrossfadeSettings::default(),
            transition: Transition::Crossfade,
            reason: AdvanceReason::UserSelect,
            auto: false,
            stale: None,
            continued: None,
            repeat: None,
            chained: false,
            material: None,
        };

        assert_eq!(target.to, TrackId(5));
        assert_eq!(target.bound, bound);
        assert_eq!(target.reason, AdvanceReason::UserSelect);
        assert!(!target.auto);
    }

    #[kithara::test]
    fn select_phase_pending_carries_captured_policy() {
        let target = Target {
            to: TrackId(5),
            bound: Some(TargetBound::Flexible(Bound::AtOrAfter(SessionFrame::new(
                64,
            )))),
            settings: CrossfadeSettings {
                duration: Seconds(0.0),
                ..CrossfadeSettings::default()
            },
            transition: Transition::None,
            playing: true,
            reason: AdvanceReason::UserSelect,
            auto: false,
            stale: None,
            continued: None,
            repeat: None,
            chained: false,
            material: None,
        };
        assert_eq!(target.to, TrackId(5));
        assert_eq!(target.settings.duration, Seconds(0.0));
        assert!(target.playing);
        assert_eq!(target.reason, AdvanceReason::UserSelect);
    }
}
