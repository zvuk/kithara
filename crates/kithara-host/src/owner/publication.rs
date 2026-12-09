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
        let count = NonZeroUsize::MIN
            .checked_add(bounds.participants)
            .ok_or(PlayError::Full("tempo participants"))?;
        let (decision, mut participants) = Publication::new(count);
        let root = participants.swap_remove(0).without_notifications();
        if request.reserved.is_none() {
            return Err(PlayError::NotReady);
        }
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
        if error.is_some() || !participants.is_empty() {
            return Err(error.unwrap_or(PlayError::NotReady));
        }
        // A refusing deck leaves the reservation for synchronous cancellation.
        let reserved = request.reserved.take().ok_or(PlayError::NotReady)?;
        let seq = self
            .session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .propose_root(reserved, at, root)
            .map_err(|_| PlayError::Closed)?;
        self.session.publish_staged();
        let start = self.clock().map_or(at, |clock| clock.now);
        #[cfg(feature = "offline")]
        if let Some(crate::session::state::SessionStream::Offline(stream)) =
            &mut self.session.stream
        {
            stream.confirm_root(start, epoch)?;
        }
        let waker = DeckWake::waker(&self.inbox, DeckMsg::Receipts);
        if decision
            .poll_ready(&mut Context::from_waker(&waker))
            .is_ready()
        {
            waker.wake_by_ref();
        }
        Ok(Prepared {
            seq,
            at,
            participants: bounds.participants,
            decision,
            placement,
        })
    }

    pub(super) fn accept_tempo(&mut self, request: Request, mut prepared: Prepared) {
        let actual = self.tempo_bounds().map(|bounds| bounds.participants);
        if actual != Some(prepared.participants) || prepared.decision.publish().is_err() {
            tracing::debug!(
                expected = prepared.participants,
                ?actual,
                state = ?prepared.decision.state(),
                "tempo not published"
            );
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
            Some(request.epoch),
            &prepared.placement,
        );
        self.each_deck(&mut |_, deck, out, pass| {
            deck.accept_tempo(pass.planned_tempo);
            deck.tick(pass, out);
        });
    }
}
