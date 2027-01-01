use kithara_bufpool::HasPool;
use kithara_command::{Refused, Seq, When};
use kithara_events::TrackId;
use kithara_platform::time::{Duration, Instant};
use kithara_play::{
    CrossfadeSettings, DeckFxChange, DeckMixSettingsChange, EqBandConfig, InterruptionKind,
    LayoutRevision, PitchStep, PlayError, Position, TrackSettingsChange,
};
use kithara_signal::SessionFrame;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{QueueCommand, QueueControl, QueueTicket, Transition};
use crate::{
    ActionAtItemEnd, PlaybackOrder, QueueError, QueueSettingsChange, RepeatMode, TrackSource,
};

impl<S> QueueControl<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[kithara::hang_watchdog(ctx = String, timeout = kithara_test_utils::hang::default_timeout().min(Duration::from_secs(4)))]
    fn admit(&self, command: QueueCommand<S>) -> Result<Option<Seq>, QueueError> {
        let mut ticket = self.post(command)?;
        let seq = ticket.seq().get();
        loop {
            let remaining = __hang_detector.remaining();
            let now = Instant::now();
            match ticket.wait_until(now + remaining) {
                Ok(answer) => {
                    hang_reset!();
                    return answer.map_err(|refused| match refused {
                        Refused::Owner(error) => error,
                        Refused::Unanswered => PlayError::Closed.into(),
                    });
                }
                Err(pending) => {
                    ticket = pending;
                    hang_tick!(format!("queue post {seq} wait_outcome=timeout"));
                }
            }
        }
    }

    /// Appends an item; only a transition target or automatic preload is opened.
    /// # Errors
    /// Returns the queue's refusal or a closed mailbox.
    pub fn append<T: Into<TrackSource<S>>>(&self, source: T) -> Result<TrackId, QueueError> {
        self.append_at(source, Position::ZERO)
    }

    /// Appends an item whose initial load starts at the given media position.
    /// # Errors
    /// Returns the queue's refusal or a closed mailbox.
    pub fn append_at<T: Into<TrackSource<S>>>(
        &self,
        source: T,
        position: Position,
    ) -> Result<TrackId, QueueError> {
        let id = TrackId::allocate();
        self.call(QueueCommand::Append {
            id,
            source: source.into(),
            position,
        })?;
        Ok(id)
    }

    /// Appends an item using an identity allocated by the caller.
    /// # Errors
    /// Returns the queue's refusal or a closed mailbox.
    pub fn append_with_id<T: Into<TrackSource<S>>>(
        &self,
        id: TrackId,
        source: T,
    ) -> Result<TrackId, QueueError> {
        self.call(QueueCommand::Append {
            id,
            source: source.into(),
            position: Position::ZERO,
        })?;
        Ok(id)
    }

    pub(super) fn call(&self, command: QueueCommand<S>) -> Result<(), QueueError> {
        self.admit(command).map(drop)
    }

    /// Removes all items and releases every active track.
    /// # Errors
    /// Returns a release refusal or a closed mailbox.
    pub fn clear(&self) -> Result<(), QueueError> {
        self.call(QueueCommand::RemoveAll)
    }

    /// Releases the tracks and cancels queue-owned work.
    /// # Errors
    /// Returns a release refusal or a closed mailbox.
    pub fn close(&self) -> Result<(), QueueError> {
        self.call(QueueCommand::Close)
    }

    /// Changes one setting on active and subsequent tracks.
    /// # Errors
    /// Returns the broadcast's refusal or a closed mailbox.
    pub fn configure_track(&self, change: TrackSettingsChange) -> Result<(), QueueError> {
        self.call(QueueCommand::ConfigureTrack(change, When::Next))
    }

    /// Forwards `changes` of the deck's FX units, applied at `at`, to the host owner.
    /// # Errors
    /// Returns the host's refusal or a closed mailbox.
    pub fn fx(
        &self,
        at: When<SessionFrame>,
        changes: Vec<DeckFxChange>,
    ) -> Result<Option<Seq>, QueueError> {
        self.admit(QueueCommand::Fx { at, changes })
    }

    /// Inserts an item after an identity, or at the head.
    /// # Errors
    /// Returns an unknown identity, the queue's refusal or a closed mailbox.
    pub fn insert<T: Into<TrackSource<S>>>(
        &self,
        source: T,
        after: Option<TrackId>,
    ) -> Result<TrackId, QueueError> {
        self.insert_with_id(TrackId::allocate(), source, after)
    }

    /// Inserts an item using an identity allocated by the caller.
    /// # Errors
    /// Returns an unknown identity, the queue's refusal or a closed mailbox.
    pub fn insert_with_id<T: Into<TrackSource<S>>>(
        &self,
        id: TrackId,
        source: T,
        after: Option<TrackId>,
    ) -> Result<TrackId, QueueError> {
        self.call(QueueCommand::Insert {
            id,
            source: source.into(),
            after,
        })?;
        Ok(id)
    }

    /// Whether the queue is gone, so no command reaches it.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.postbox.is_closed()
    }

    /// Forwards one mix change to the deck owner at `at`.
    /// # Errors
    /// Returns the owner's refusal or a closed mailbox.
    pub fn mix(
        &self,
        at: When<SessionFrame>,
        change: DeckMixSettingsChange,
    ) -> Result<Option<Seq>, QueueError> {
        self.admit(QueueCommand::Mix(change, at))
    }

    /// Moves after the last requested target.
    /// Answers once the owner accepted and sent it; effects publish on receipts.
    /// # Errors
    /// Returns an admission refusal or a closed mailbox.
    pub fn next(&self, transition: Transition) -> Result<(), QueueError> {
        self.call(QueueCommand::Next {
            transition,
            at: When::Next,
        })
    }

    /// Posts an interruption to the deck owner.
    /// # Errors
    /// Returns [`QueueError::Play`] with [`PlayError::Closed`] if the queue or
    /// mailbox is closed, or with [`PlayError::NotReady`] if the outbox has no
    /// host session binding.
    pub fn notify_interruption(&self, kind: InterruptionKind) -> Result<(), QueueError> {
        self.call(QueueCommand::NotifyInterruption(kind))
    }

    pub fn pause(&self) {
        let _ = self.call(QueueCommand::Pause { at: When::Next });
    }

    pub fn play(&self) {
        let _ = self.call(QueueCommand::Play { at: When::Next });
    }

    /// Posts to the owner without waiting for admission or execution.
    /// The ticket reports the owner's outcome; dropping it does not cancel the command.
    ///
    /// # Errors
    /// Returns `StaleGeneration` after the source's replacement, or a closed
    /// mailbox. Observe the ticket off the owner's executor thread.
    pub fn post(&self, command: QueueCommand<S>) -> Result<QueueTicket, QueueError> {
        self.source_lifetime.check()?;
        self.postbox
            .post(command)
            .map_err(|_| PlayError::Closed.into())
    }

    /// Selects the previous identity in navigation history.
    /// Answers once the owner accepted and sent it; effects publish on receipts.
    /// # Errors
    /// Returns an admission refusal or a closed mailbox.
    pub fn previous(&self, transition: Transition) -> Result<(), QueueError> {
        self.call(QueueCommand::Previous(transition))
    }

    /// Removes an item.
    /// # Errors
    /// Returns an unknown identity, a release refusal or a closed mailbox.
    pub fn remove(&self, id: TrackId) -> Result<(), QueueError> {
        self.call(QueueCommand::Remove(id))
    }

    /// Admits a replacement for the indexed occurrence.
    /// The entry changes when its turn starts after earlier replacements.
    /// The current receiver reserves its ID until the handover completes.
    /// # Errors
    /// Returns an invalid index, duplicate identity, admission or release refusal, or closed mailbox.
    pub fn replace_at_with_id<T: Into<TrackSource<S>>>(
        &self,
        index: usize,
        id: TrackId,
        source: T,
    ) -> Result<(), QueueError> {
        let source = source.into();
        self.call(QueueCommand::ReplaceAt { index, id, source })
    }

    /// Replaces the current track with another source of the same media.
    /// The logical track retains its identity, media position and known duration
    /// while the incoming source has yet to report its extent.
    /// The accepted source changes when the replacement enters the deck.
    /// Replacements wait in order. Pause and navigation drop waiting replacements.
    /// # Errors
    /// Returns an unknown or non-current identity, an admission refusal or a closed mailbox.
    pub fn replace_source<T: Into<TrackSource<S>>>(
        &self,
        id: TrackId,
        source: T,
    ) -> Result<(), QueueError> {
        self.call(QueueCommand::ReplaceSource {
            id,
            source: source.into(),
        })
    }

    /// Requests neutral gains and clears kill in the deck's EQ layout.
    /// # Errors
    /// Returns the host's refusal or a closed mailbox.
    pub fn reset_eq(&self) -> Result<(), QueueError> {
        self.call(QueueCommand::ResetEq)
    }

    /// Seeks the shown track in media seconds. An empty queue holds the target.
    /// A pending replacement blocks this seek. Use one `QueueCommand::Seek` for its entry.
    /// # Errors
    /// Returns an invalid finite position, the track's refusal or a closed mailbox.
    pub fn seek(&self, seconds: f64) -> Result<(), QueueError> {
        self.call(self.snapshot().seek_command(seconds)?)
    }

    pub(super) fn seek_position(
        seconds: f64,
        duration: Option<Duration>,
    ) -> Result<Position, PlayError> {
        let seconds = if seconds.is_finite() {
            seconds
        } else if seconds == f64::INFINITY {
            duration.unwrap_or_default().as_secs_f64()
        } else {
            0.0
        };
        let value = seconds.to_f32().ok_or_else(|| {
            PlayError::Internal("position diagnostic cannot be represented as f32".into())
        })?;
        Position::try_from_secs_f64(seconds).map_err(|_| PlayError::InvalidParameter {
            value,
            name: "position".into(),
        })
    }

    /// Selects an identity; the published current item changes on its receipt.
    /// Answers once the owner accepted and sent it, not when RT applies it.
    /// # Errors
    /// Returns an unknown identity, an admission refusal or a closed mailbox.
    pub fn select(&self, id: TrackId, transition: Transition) -> Result<(), QueueError> {
        self.call(QueueCommand::Select { id, transition })
    }

    pub fn set_action_at_item_end(&self, action: ActionAtItemEnd) {
        let _ = self.call(QueueCommand::SetActionAtItemEnd(action));
    }

    /// Changes the next transition's crossfade profile.
    /// # Errors
    /// Returns an invalid profile or a closed mailbox.
    pub fn set_crossfade_settings(&self, settings: CrossfadeSettings) -> Result<(), QueueError> {
        self.call(QueueCommand::ConfigureQueue(
            QueueSettingsChange::Crossfade(settings),
            When::Next,
        ))
    }

    /// Forwards an EQ gain to the host owner.
    /// # Errors
    /// Returns the host's refusal or a closed mailbox.
    pub fn set_eq_gain(&self, band: usize, gain_db: f32) -> Result<(), QueueError> {
        self.call(QueueCommand::SetEqGain { band, gain_db })
    }

    /// Changes a band's kill state in the observed EQ layout at a mixer frame.
    ///
    /// `layout` is the revision `eq_layout` reports and `eq_killed` answers for.
    /// Like a manual gain, a kill addresses the command-receiving layout.
    /// A pending layout holds the kill until it sounds.
    /// # Errors
    /// Returns an admission refusal or a closed mailbox.
    pub fn set_eq_kill(
        &self,
        at: When<SessionFrame>,
        band: usize,
        layout: LayoutRevision,
        on: bool,
    ) -> Result<(), QueueError> {
        self.call(QueueCommand::SetEqKill {
            at,
            band,
            layout,
            on,
        })
    }

    /// Forwards an EQ layout to the host owner.
    /// # Errors
    /// Returns the host's refusal or a closed mailbox.
    pub fn set_eq_layout(&self, layout: Vec<EqBandConfig>) -> Result<(), QueueError> {
        self.call(QueueCommand::SetEqLayout(layout))
    }

    pub fn set_playback_order(&self, order: PlaybackOrder) {
        let _ = self.call(QueueCommand::SetPlaybackOrder(order));
    }

    pub fn set_repeat(&self, mode: RepeatMode) {
        let _ = self.call(QueueCommand::SetRepeat(mode));
    }

    /// Replaces the queue's items.
    /// # Errors
    /// Returns a release refusal or a closed mailbox.
    pub fn set_tracks<I, T>(&self, sources: I) -> Result<(), QueueError>
    where
        I: IntoIterator<Item = T>,
        T: Into<TrackSource<S>>,
    {
        self.call(QueueCommand::SetTracks(
            sources.into_iter().map(Into::into).collect(),
        ))
    }

    /// Moves the deck's pitch by `step`; every active track and every later
    /// track plays the pitch it lands on.
    /// # Errors
    /// Returns the broadcast's refusal or a closed mailbox.
    pub fn step_pitch(&self, step: PitchStep) -> Result<(), QueueError> {
        self.call(QueueCommand::StepPitch(step))
    }

    /// Requests an owner pass.
    /// # Errors
    /// Returns the queue's refusal or a closed mailbox.
    pub fn tick(&self) -> Result<(), QueueError> {
        self.call(QueueCommand::Tick)
    }
}
