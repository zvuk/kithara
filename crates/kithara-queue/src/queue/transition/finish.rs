use kithara_bufpool::HasPool;
use kithara_command::{Rejection, Seq, When};
use kithara_events::TrackId;
use kithara_play::{
    Bound, Outbox, PlayError, Player, SourceFailure, TrackCommand, TrackFactory,
    TrackStatus as PlayingStatus,
};
use kithara_signal::SessionFrame;
use kithara_test_utils::kithara;

use super::super::{
    Queue, Transition,
    command::play_error,
    slots::{LoadState, Role},
    types::{Continuation, Target, TargetBound},
};
use crate::{AdvanceReason, QueueError, RepeatMode, TrackStatus};

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(in crate::queue) fn cancel_auto(&mut self, out: &mut Outbox<'_>) -> Result<(), QueueError> {
        if self.target.is_some_and(|target| target.auto) {
            self.cancel_target(out)?;
        }
        for index in self.active.indices(|active| active.role == Role::Preloaded) {
            let id = self.active.get(index).ok_or(PlayError::NoActiveSlot)?.item;
            self.release_track(index, out)?;
            self.tracks.set_status(id, TrackStatus::Consumed);
        }
        self.reap_released();
        Ok(())
    }

    pub(in crate::queue) fn cancel_repeat(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let index = self.active_current_index().ok_or(PlayError::NoActiveSlot)?;
        self.active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .track
            .apply(TrackCommand::Supersede, out)?;
        Ok(())
    }

    pub(in crate::queue) fn cancel_target(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<(), QueueError> {
        let Some(target) = self.target else {
            return Ok(());
        };
        if self.seat_in_flight(target) {
            return Err(QueueError::NotReady(target.to));
        }
        let repeat = target.repeat.is_some();
        self.retire_replaced(target, out)?;
        self.target = None;
        if !repeat {
            self.reap_released();
        }
        Ok(())
    }

    fn cancel_target_record(&mut self, target: Target, had_incoming: bool, consumed: bool) {
        if self.tracks.is_changing_source(target.to) {
            if self
                .pending_handover
                .is_none_or(|pending| pending.item != target.to)
            {
                self.tracks.restore_source(target.to);
            }
        } else if (had_incoming || self.current != Some(target.to))
            && !matches!(self.tracks.status(target.to), Some(TrackStatus::Failed(_)))
        {
            self.tracks.set_status(
                target.to,
                if consumed {
                    TrackStatus::Consumed
                } else {
                    TrackStatus::Cancelled
                },
            );
        }
    }

    pub(in crate::queue) fn incoming_index(&self, id: TrackId) -> Option<usize> {
        self.active
            .position(|active| active.item == id && matches!(active.role, Role::Incoming))
    }

    pub(in crate::queue) fn loaded_tracks(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let failed = self.active.indices(|active| {
            matches!(active.role, Role::Incoming | Role::Preloaded)
                && matches!(
                    active.track.snapshot().as_ref().status,
                    PlayingStatus::Failed { .. }
                )
        });
        for index in failed.into_iter().rev() {
            let fault = {
                let Some(active) = self.active.get(index) else {
                    continue;
                };
                let PlayingStatus::Failed { fault, .. } = active.track.snapshot().as_ref().status
                else {
                    continue;
                };
                fault
            };
            let wanted = self
                .target
                .is_some_and(|target| self.incoming_index(target.to) == Some(index));
            self.reject_load_reason(
                index,
                Some(&Rejection::Refused(PlayError::ItemFailed(
                    SourceFailure::from(fault),
                ))),
                wanted,
                out,
            )?;
        }
        let announced = self.active.indices(|active| {
            matches!(active.role, Role::Incoming | Role::Preloaded)
                && !matches!(active.load, Some(LoadState::Opening(_)))
        });
        for index in announced {
            let Some(active) = self.active.get(index) else {
                continue;
            };
            let snapshot = active.track.snapshot();
            if !snapshot.as_ref().pending_lane
                && !matches!(
                    snapshot.as_ref().status,
                    PlayingStatus::Idle | PlayingStatus::Failed { .. } | PlayingStatus::Released
                )
            {
                self.announce_loaded(snapshot.as_ref());
            }
        }
        let ready = self.active.indices(|active| {
            matches!(active.load, Some(LoadState::Attaching(_)))
                && matches!(
                    active.track.snapshot().as_ref().status,
                    PlayingStatus::Loaded | PlayingStatus::Paused { .. }
                )
        });
        for index in ready {
            if self.finish_load(index)? {
                self.enter_armed(out)?;
            } else {
                self.cancel_target(out).map_err(play_error)?;
            }
        }
        Ok(())
    }

    /// Step 6: outgoing tracks keep their original tails until RT stops them.
    pub(in crate::queue) fn release_tails(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let ended = self.active.indices(|active| {
            active.role == Role::Outgoing
                && !matches!(
                    active.track.snapshot().as_ref().status,
                    PlayingStatus::Playing { .. }
                )
        });
        for index in ended {
            self.release_track(index, out)?;
        }
        Ok(())
    }

    pub(in crate::queue) fn repeat_one(
        &mut self,
        end: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        let seq = self.repeat_segment(out)?;
        let to = self.current.ok_or(PlayError::NoActiveSlot)?;
        self.target = Some(Target {
            playing: true,
            to,
            bound: Some(TargetBound::Flexible(Bound::AtOrBefore(end))),
            settings: Transition::None.settings(self.config.settings.crossfade()),
            transition: Transition::None,
            reason: AdvanceReason::NaturalEof,
            auto: true,
            stale: None,
            continued: None,
            repeat: Some(seq),
            chained: false,
            material: None,
        });
        Ok(())
    }

    pub(in crate::queue) fn repeat_segment(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<Seq, PlayError> {
        let index = self.active_current_index().ok_or(PlayError::NoActiveSlot)?;
        let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
        if active.track.snapshot().as_ref().lane_room == 0 {
            return Err(PlayError::Full("lane"));
        }
        active
            .track
            .apply(TrackCommand::PlayAfter { track: active.slot }, out)?
            .ok_or_else(|| {
                PlayError::Internal("a repeated segment must name its Adopt batch".into())
            })
    }

    /// Releases what `target` holds and records the items the queue no longer
    /// carries, leaving the armed target alone.
    pub(in crate::queue) fn retire_replaced(
        &mut self,
        target: Target,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let consumed = target.auto
            && self
                .incoming_index(target.to)
                .is_some_and(|index| !self.active.is_replacement(index))
            || target.reason == AdvanceReason::InitialLoad
                && self.tracks.status(target.to) == Some(&TrackStatus::Loaded);
        if target.repeat.is_some() {
            self.cancel_repeat(out)?;
            return Ok(());
        }
        let incoming = self.incoming_index(target.to);
        if let Some(index) = incoming {
            if target.chained {
                let status = self
                    .active
                    .get(index)
                    .ok_or(PlayError::NoActiveSlot)?
                    .track
                    .snapshot()
                    .as_ref()
                    .status;
                if matches!(status, PlayingStatus::Failed { .. }) {
                    self.release_track(index, out)?;
                } else {
                    match self
                        .active
                        .get_mut(index)
                        .ok_or(PlayError::NoActiveSlot)?
                        .track
                        .apply(TrackCommand::Pause { at: When::Next }, out)
                    {
                        Ok(_) => {}
                        Err(PlayError::Lane(_)) => {
                            self.release_track(index, out)?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            } else {
                self.release_track(index, out)?;
            }
        }
        self.cancel_target_record(target, incoming.is_some(), consumed);
        Ok(())
    }

    /// A seat exchanging the current receiver: it waits for its own receipt
    /// before `target` can be released.
    pub(in crate::queue) fn seat_in_flight(&self, target: Target) -> bool {
        matches!(target.continued, Some(Continuation::Seat(_)))
            && self
                .active_current_index()
                .and_then(|index| self.active.get(index))
                .is_some_and(|current| {
                    current.track.snapshot().as_ref().status != PlayingStatus::Released
                        && self
                            .incoming_index(target.to)
                            .and_then(|index| self.active.get(index))
                            .is_some_and(|incoming| current.slot == incoming.slot)
                })
    }

    pub(in crate::queue) fn single_slot_repeat(&self, id: TrackId) -> bool {
        self.config.mixer.slots().get() == 1
            && self.navigation.repeat_mode() == RepeatMode::One
            && self.current == Some(id)
    }

    pub(in crate::queue) fn withdraw_auto(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<(), QueueError> {
        if self.target.is_some_and(|target| target.auto) {
            self.withdraw_transition(out)?;
        }
        Ok(())
    }

    /// A late or stale handover can retry after withdrawal.
    pub(in crate::queue) fn withdraw_transition(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<(), QueueError> {
        let Some(target) = self.target.filter(|target| target.stale.is_none()) else {
            return Ok(());
        };
        let Some(index) = self.incoming_index(target.to) else {
            return Ok(());
        };
        if let Some(pending) = self
            .pending_handover
            .filter(|pending| pending.item == target.to)
        {
            let status = self
                .active
                .get(index)
                .ok_or(PlayError::NoActiveSlot)?
                .track
                .snapshot()
                .as_ref()
                .status;
            if let PlayingStatus::Failed { fault, .. } = status {
                self.reject_load_reason(
                    index,
                    Some(&Rejection::Refused(PlayError::ItemFailed(
                        SourceFailure::from(fault),
                    ))),
                    true,
                    out,
                )?;
                return Ok(());
            }
            let pause_seq = match self
                .active
                .get_mut(index)
                .ok_or(PlayError::NoActiveSlot)?
                .track
                .apply(TrackCommand::Pause { at: When::Next }, out)
            {
                Ok(pause_seq) => pause_seq,
                Err(PlayError::Lane(failure)) => {
                    self.reject_load_reason(
                        index,
                        Some(&Rejection::Refused(PlayError::Lane(failure))),
                        true,
                        out,
                    )?;
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            kithara::probe_event!(
                handover_withdrawal_submitted,
                pending_seq = pending.seq.get(),
                pause_seq = pause_seq.map(Seq::get),
                chained = target.chained
            );
            tracing::debug!(
                pending_seq = pending.seq.get(),
                ?pause_seq,
                chained = target.chained,
                "queue handover withdrawal submitted"
            );
            self.target.as_mut().ok_or(PlayError::NotReady)?.stale = Some(pending.seq);
        } else {
            let settings = target.transition.settings(self.config.settings.crossfade());
            self.target.as_mut().ok_or(PlayError::NotReady)?.settings = settings;
        }
        Ok(())
    }
}
