use std::num::NonZeroU32;

use kithara_bufpool::HasPool;
use kithara_command::{Seq, When};
use kithara_play::{
    CrossfadeSettings, FadeDir, Outbox, PlayError, Player, Slot, Track, TrackCommand, TrackFactory,
    TrackStatus as PlayingStatus,
};
use kithara_signal::{FrameCount, SessionFrame};

use super::super::{
    Queue,
    types::{PendingHandover, Target, TargetBound},
};
use crate::consts;

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn chain_predecessor(&self, target: Target, replacement: bool) -> Option<Slot> {
        let predecessor = self
            .active_current_index()
            .and_then(|index| self.active.get(index))
            .filter(|active| {
                matches!(
                    active.track.snapshot().as_ref().status,
                    PlayingStatus::Playing { .. }
                )
            })
            .map(|active| active.slot);
        let chain = target.auto
            && (self.config.settings.gapless() || target.settings.duration.is_zero())
            && predecessor.is_some()
            && !replacement;
        if chain { predecessor } else { None }
    }

    fn continuation_slot(&self, incoming: usize) -> Result<Option<Slot>, PlayError> {
        let source = self
            .active
            .get(incoming)
            .ok_or(PlayError::NoActiveSlot)?
            .item;
        if !self.continues_source(source) {
            return Ok(None);
        }
        let current = self.active_current_index().ok_or(PlayError::NoActiveSlot)?;
        Ok(Some(
            self.active
                .get(current)
                .ok_or(PlayError::NoActiveSlot)?
                .slot,
        ))
    }

    pub(super) fn material_cut_slot(&self) -> Option<Slot> {
        self.target.filter(|target| {
            target.has_entry()
                && !target.auto
                && target.settings.duration.is_zero()
                && !matches!(target.bound, Some(TargetBound::At(_)))
        })?;
        self.active
            .get(self.active_current_index()?)
            .filter(|active| {
                active.track.attached()
                    && !matches!(
                        active.track.snapshot().as_ref().status,
                        PlayingStatus::Failed { .. } | PlayingStatus::Released
                    )
            })
            .map(|active| active.slot)
    }

    pub(super) fn material_ramp_frames(&self) -> Result<FrameCount, PlayError> {
        let rate = NonZeroU32::new(self.deck.mixer.sample_rate).ok_or(PlayError::Untimed)?;
        Ok(FrameCount::for_seconds(consts::MATERIAL_CUT_SECONDS, rate))
    }

    fn fade_transition(
        &mut self,
        incoming: usize,
        outgoing: Option<usize>,
        at: When<SessionFrame>,
        settings: CrossfadeSettings,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let start = match at {
            When::At(frame) => frame,
            When::Next => self.earliest()?,
            When::Deferred => return Err(PlayError::Untimed),
        };
        let cut = self.material_cut_slot();
        let settings = if cut.is_some() {
            consts::MATERIAL_RAMP
        } else {
            settings
        };
        let envelope = settings
            .admit(start, out.pass().map(|pass| pass.planned_tempo))
            .ok_or(PlayError::Untimed)?;
        let at = if envelope.beats().is_some() {
            When::At(start)
        } else {
            at
        };
        let slot = self
            .active
            .get(incoming)
            .ok_or(PlayError::NoActiveSlot)?
            .slot;
        let replacement = self.active.is_replacement(incoming);
        let continuation = self.continuation_slot(incoming)?;
        let result = out.together_owned(at, |out| {
            if let Some(from) = cut {
                out.material_cut(from)?;
            }
            if let Some(from) = continuation {
                out.continue_source(from, slot)?;
            }
            let active = self
                .active
                .get_mut(incoming)
                .ok_or(PlayError::NoActiveSlot)?;
            if replacement {
                active.track.apply(TrackCommand::Seat { slot, at }, out)?;
            }
            active.track.apply(
                TrackCommand::Fade {
                    at,
                    envelope,
                    dir: FadeDir::In,
                },
                out,
            )?;
            if let Some(index) = outgoing {
                let stop = if cut.is_some() {
                    TrackCommand::Pause { at }
                } else {
                    TrackCommand::Fade {
                        at,
                        envelope,
                        dir: FadeDir::Out,
                    }
                };
                self.active
                    .get_mut(index)
                    .ok_or(PlayError::NoActiveSlot)?
                    .track
                    .apply(stop, out)?;
            }
            Ok(())
        });
        let track = &mut self
            .active
            .get_mut(incoming)
            .ok_or(PlayError::NoActiveSlot)?
            .track;
        match result {
            Ok(((), Some(seq))) => {
                track.finish_group(Ok(seq));
                if let Some(index) = outgoing {
                    self.active
                        .get_mut(index)
                        .ok_or(PlayError::NoActiveSlot)?
                        .track
                        .finish_group(Ok(seq));
                }
                Ok(Some(seq))
            }
            Ok(((), None)) => Ok(None),
            Err((error, mut parts)) => {
                track.finish_group(Err(&mut parts));
                if let Some(index) = outgoing {
                    self.active
                        .get_mut(index)
                        .ok_or(PlayError::NoActiveSlot)?
                        .track
                        .finish_group(Err(&mut parts));
                }
                Err(error)
            }
        }
    }

    fn prepare_transition(
        &mut self,
        incoming: usize,
        frame: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        let id = self
            .active
            .get(incoming)
            .ok_or(PlayError::NoActiveSlot)?
            .item;
        let anchor = if self.continues_source(id)
            && let Some(current) = self.current_track().filter(|track| track.follows_host())
        {
            let rate = NonZeroU32::new(self.deck.mixer.sample_rate).ok_or(PlayError::Untimed)?;
            let (position, _) = current.planned(frame, rate)?;
            Some((position, current.planned_law(frame)?))
        } else {
            None
        };
        let track = &mut self
            .active
            .get_mut(incoming)
            .ok_or(PlayError::NoActiveSlot)?
            .track;
        match anchor {
            Some((position, law)) => track.prepare_source_continuation(frame, position, law, out),
            None => track.prepare_entry(frame, out),
        }
    }

    pub(in crate::queue) fn send_transition(
        &mut self,
        incoming: usize,
        frame: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if self.pending_handover.is_some() {
            return Ok(None);
        }
        let target = self.target.ok_or(PlayError::NotReady)?;
        if !self.prepare_transition(incoming, frame, out)? {
            return Ok(None);
        }
        let slot = self
            .active
            .get(incoming)
            .ok_or(PlayError::NoActiveSlot)?
            .slot;
        let replacement = self.active.is_replacement(incoming);
        let current = self.active_current_index();
        let outgoing = current.filter(|index| {
            self.active.get(*index).is_some_and(|current| {
                current.slot != slot
                    && !matches!(
                        current.track.snapshot().as_ref().status,
                        PlayingStatus::Failed { .. } | PlayingStatus::Released
                    )
            })
        });
        let predecessor = self.chain_predecessor(target, replacement);
        let chain = predecessor.is_some();
        let at = self.transition_when(incoming, frame)?;
        let sent = if chain {
            self.active
                .get_mut(incoming)
                .ok_or(PlayError::NoActiveSlot)?
                .track
                .apply(
                    TrackCommand::PlayAfter {
                        track: predecessor.ok_or(PlayError::NoActiveSlot)?,
                    },
                    out,
                )?
        } else {
            self.fade_transition(incoming, outgoing, at, target.settings, out)?
        };
        if let Some(seq) = sent {
            if self.tracks.is_changing_source(target.to) {
                tracing::debug!(id = ?target.to, ?seq, ?slot, ?at, "source continuation submitted");
            }
            self.pending_handover = Some(PendingHandover {
                seq,
                item: target.to,
                slot,
                replacement,
                reason: target.reason,
            });
            if let Some(target) = &mut self.target {
                target.chained = chain;
            }
        }
        Ok(sent)
    }

    fn transition_when(
        &self,
        incoming: usize,
        frame: SessionFrame,
    ) -> Result<When<SessionFrame>, PlayError> {
        Ok(
            if self.initial_attachment(incoming)? && frame == self.earliest()? {
                When::Next
            } else {
                When::At(frame)
            },
        )
    }
}
