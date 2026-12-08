use std::{num::NonZeroUsize, task::Context};

use kithara_bufpool::HasPool;
use kithara_command::{Publication, Rejection, When};
use kithara_play::{HostedDeck, PlayError, TempoBounds, TempoProposal};
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{
    HostCore, HostOwner,
    tempo::{Prepared, Request},
};
use crate::{
    HostSettingsChange,
    session::decks::{DeckMsg, DeckWake},
};

impl<S, D> HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: ?Sized + HostedDeck<S>,
{
    pub(super) fn prepare_tempo(
        &mut self,
        request: &mut Request,
        bounds: TempoBounds,
        at: SessionFrame,
        epoch: SessionEpoch,
    ) -> Result<Prepared, PlayError> {
        let mut placement = self
            .session
            .timeline
            .plan(
                Some(request.caller),
                HostSettingsChange::Tempo(request.value),
                When::At(at),
                request.when == When::Next,
                Some(epoch),
                Some(bounds.earliest),
            )?
            .ok_or(PlayError::Superseded)?;
        placement.shared = true;
        let trajectory = self.session.timeline.preview(&placement, request.value)?;
        let When::At(at) = placement.when() else {
            return Err(PlayError::Untimed);
        };
        let count = bounds
            .participants
            .checked_add(1)
            .and_then(NonZeroUsize::new)
            .ok_or(PlayError::Full("tempo participants"))?;
        let (decision, mut participants) = Publication::new(count);
        let root = participants
            .pop()
            .ok_or(PlayError::NotReady)?
            .without_notifications();
        let reserved = request.reserved.take().ok_or(PlayError::NotReady)?;
        let seq = self
            .session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .propose_root(reserved, at, root)
            .map_err(|_| PlayError::Closed)?;
        self.session.publish_staged();
        let mut error = None;
        let mut proposal = TempoProposal {
            trajectory: &trajectory,
            at,
            participants: &mut participants,
        };
        self.each_deck(&mut |_, deck, out, _| {
            if error.is_none() {
                error = deck.prepare_tempo(&mut proposal, out).err();
            }
        });
        if let Some(error) = error {
            self.session.tempo_admission.retired.push(seq);
            return Err(error);
        }
        if !participants.is_empty() {
            self.session.tempo_admission.retired.push(seq);
            return Err(PlayError::NotReady);
        }
        let waker = DeckWake::waker(&self.inbox, DeckMsg::Receipts);
        if decision
            .poll_ready(&mut Context::from_waker(&waker))
            .is_ready()
        {
            waker.wake_by_ref();
        }
        let start = self.clock().map_or(at, |clock| clock.now);
        #[cfg(feature = "offline")]
        if let Some(crate::session::state::SessionStream::Offline(stream)) =
            &mut self.session.stream
        {
            stream.confirm_root(start, epoch)?;
        }
        Ok(Prepared {
            seq,
            at,
            epoch,
            participants: bounds.participants,
            decision,
            placement,
        })
    }

    pub(super) fn accept_tempo(&mut self, request: Request, mut prepared: Prepared) {
        if self
            .tempo_bounds()
            .is_none_or(|bounds| bounds.participants != prepared.participants)
            || prepared.decision.publish().is_err()
        {
            self.session.tempo_admission.retired.push(prepared.seq);
            self.retire_tempo(request, Rejection::Aborted);
            return;
        }
        let change = HostSettingsChange::Tempo(request.value);
        self.session
            .settings
            .track(prepared.seq, When::At(prepared.at), change);
        self.session.timeline.accept(
            Some(request.caller),
            prepared.seq,
            change,
            request.when == When::Next,
            Some(prepared.epoch),
            &prepared.placement,
        );
        self.each_deck(&mut |_, deck, out, pass| {
            deck.accept_tempo(pass.planned_tempo);
            deck.tick(pass, out);
        });
    }
}
