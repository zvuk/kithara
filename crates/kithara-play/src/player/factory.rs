use std::num::NonZeroU32;

use kithara_command::{Seq, When};
use kithara_render::{LaneFrame, bridge::DeckPart};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::SpeedCurve;

use super::{
    Player, PlayerConfig, PlayerImpl, Position, SeekBatch, Settled, TrackCommand, TrackSettings,
    TrackSettingsChange, TrackSnapshot, TrackStatus,
};
use crate::PlayError;

/// A player of one track: what a queue drives and builds the next track from.
pub trait Track:
    Player<Command = TrackCommand, Snapshot: AsRef<TrackSnapshot> + AsMut<TrackSnapshot>>
{
    /// Receives the Host trajectory after a tempo publication decision.
    fn accept_tempo(&mut self, _trajectory: &kithara_sync::TempoTrajectory) {}

    /// Checks a configuration change without sending it. Receipt intake can
    /// change admission before a subsequent apply. `Some` holds the deck
    /// credits needed for its immediate batch. `None` means no immediate batch,
    /// including unchanged settings and preparation deferred to a load receipt.
    ///
    /// # Errors
    /// Returns a checked change's refusal, Untimed, Late or a full lane or deck.
    fn admit(
        &mut self,
        change: TrackSettingsChange,
        at: When<SessionFrame>,
        out: &super::Outbox<'_>,
    ) -> Result<Option<usize>, PlayError>;

    /// Arbitrates that custody against an entry about to commit. An unpublished
    /// candidate yields and can no longer publish behind it; a published one
    /// stands. Returns whether the custody stands, so the
    /// caller can refuse before it changes anything else.
    fn arbitrate_tempo_custody(&mut self) -> bool {
        self.holds_tempo_custody()
    }

    /// Whether the track holds a deck slot or is joining one.
    fn attached(&self) -> bool {
        self.snapshot().as_ref().attached
    }

    /// Opens a silent cue segment with its synchronized speed in one operation.
    ///
    /// # Errors
    /// Returns a checked speed or an admission refusal before either send.
    fn cue(
        &mut self,
        position: Position,
        speed: SpeedCurve,
        out: &mut super::Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError>;

    /// Binds a staged attachment to its shared batch or restores returned parts.
    fn finish_group(&mut self, result: Result<Seq, &mut Vec<DeckPart>>);

    /// Whether the admitted fade starts playback. A staged batch has no sequence yet.
    fn fade_starts_playback(&self, _seq: Option<Seq>) -> bool {
        let snapshot = self.snapshot();
        let track = snapshot.as_ref();
        !matches!(track.status, TrackStatus::Playing { .. }) || track.pending_playing == Some(true)
    }

    /// Whether the host's tempo, rather than this track's settings, drives its speed.
    fn follows_host(&self) -> bool {
        false
    }

    /// Whether a published tempo child still stands between this track and a
    /// conflicting command. True while its lane receipt has not arrived, or
    /// votes published it before the track's owner turn. Reads the
    /// admission seam without sending anything.
    fn holds_tempo_custody(&self) -> bool {
        false
    }

    /// Whether lane work other than a published tempo child still awaits a receipt.
    ///
    /// The published child stays until its frame so a replacement can retire it.
    /// A seek, align, load, or any other unapplied lane command still blocks
    /// the next tempo vote. The default reads the coarse pending-lane flag for
    /// tracks that do not own per-command lane state.
    fn pending_outside_tempo(&self) -> bool {
        self.snapshot().as_ref().pending_lane
    }

    /// Takes one settled producer result in its lane clock. The driver drains these
    /// each turn, through every decorator that owns matching work.
    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>>;

    /// Projects media position and instantaneous speed on the output frame.
    ///
    /// # Errors
    /// Returns when no uninterrupted slot mark or effective lane clock is known.
    fn planned(
        &self,
        at: SessionFrame,
        sample_rate: NonZeroU32,
    ) -> Result<(Position, f64), PlayError>;

    /// Projects the first media end through accepted speed and jump history.
    ///
    /// # Errors
    /// Returns when the playing segment has no usable mark or effective clock.
    fn planned_end(&self, sample_rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError>;

    /// Projects the accepted speed law from the output frame on, in output
    /// frames after it, through every speed command still ahead.
    ///
    /// # Errors
    /// Returns when no uninterrupted slot mark is known or the law cannot be
    /// restated on another source.
    fn planned_law(&self, at: SessionFrame) -> Result<SpeedCurve, PlayError>;

    /// Prepares the actual entry before its owner's timed batch is assembled.
    /// Returns false until the current segment's readiness receipt arrives.
    ///
    /// # Errors
    /// Returns a cue or admission refusal without starting the track.
    fn prepare_entry(
        &mut self,
        at: SessionFrame,
        out: &mut super::Outbox<'_>,
    ) -> Result<bool, PlayError>;

    /// Prepares a linked equivalent-source entry without selecting a new beat.
    ///
    /// # Errors
    /// Returns the silent entry's preparation refusal.
    fn prepare_source_continuation(
        &mut self,
        at: SessionFrame,
        _position: Position,
        _speed: SpeedCurve,
        out: &mut super::Outbox<'_>,
    ) -> Result<bool, PlayError> {
        self.prepare_entry(at, out)
    }

    /// Submits the track's candidate without changing its accepted programme.
    /// # Errors
    /// Returns why the track could not retain its proposal.
    fn prepare_tempo(
        &mut self,
        _proposal: &mut super::TempoProposal<'_>,
        _out: &mut super::Outbox<'_>,
    ) -> Result<(), PlayError> {
        Ok(())
    }

    /// The accepted speed law at the current segment's origin, if still intact.
    fn prepared_speed(&self) -> Option<&SpeedCurve>;

    /// The settings a newly built track inherits, including accepted changes still in flight.
    fn projected(&self) -> TrackSettings;

    /// Seeks and names the batch whose answer settles the seek: the deck's
    /// while the track is attached, its lane's otherwise.
    ///
    /// # Errors
    /// Returns what applying `TrackCommand::Seek` returns.
    fn seek(
        &mut self,
        to: Position,
        out: &mut super::Outbox<'_>,
    ) -> Result<Option<SeekBatch>, PlayError> {
        let sent = self.apply(TrackCommand::Seek { to }, out)?;
        let batch = if self.attached() {
            SeekBatch::Deck
        } else {
            SeekBatch::Lane
        };
        Ok(sent.map(batch))
    }

    /// A jump waits for consumption past its declick. Other lane seeks wait
    /// for their receipt. A retired request returns false.
    fn seek_applied(&mut self, seq: Seq) -> Option<bool>;

    /// A seek can wait for a grid before it has a sequence number.
    /// A loading cue or replacement deck batch waits for PCM in the current epoch.
    fn has_pending_seek(&mut self, caller: Option<Seq>, _epoch: Option<SessionEpoch>) -> bool {
        caller.is_some_and(|seq| self.seek_applied(seq).is_none())
    }

    /// The source scope has completed retirement and its final intake.
    fn source_closed(&self) -> bool;

    /// The dispatcher request this source still awaits, on the shared dispatcher channel.
    fn source_request(&self) -> Option<Seq>;

    /// Bounds of this track's votes in a shared tempo change; none by default.
    fn tempo_bounds(&self, pass: super::DeckPass<'_>) -> super::TempoBounds {
        super::TempoBounds::empty_at(pass.earliest())
    }

    /// Whether playback or source preparation needs output progress.
    fn wants_output(&self) -> bool;
}

/// How a queue builds the track that plays one item.
pub trait TrackFactory {
    type Track: Track;

    /// SYNC intent for the next track. Ordinary tracks have no SYNC mode.
    fn sync_default(&self) -> Option<bool> {
        None
    }

    /// Observes only the Host's accepted trajectory for subsequently built tracks.
    fn observe_tempo(&mut self, _trajectory: &kithara_sync::TempoTrajectory) {}

    /// # Errors
    ///
    /// Returns the config's refusal.
    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError>;
}

/// Builds a bare `PlayerImpl`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlayerFactory;

impl TrackFactory for PlayerFactory {
    type Track = PlayerImpl;

    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError> {
        PlayerImpl::new(config)
    }
}
