use std::task::{Context, Poll};

use kithara_bufpool::HasPool;
use kithara_command::{
    Batch, PublicationState, Rejection, RootReservation, ScopedSender, SendError, Seq, When,
};
use kithara_play::{HostedDeck, PlayError, TempoBounds};
use kithara_signal::{SessionEpoch, SessionFrame};

use super::HostCore;
use crate::{
    HostOwner, HostSettingsExec,
    api::Tempo,
    session::{
        cycle::launch::lead_frames,
        decks::{DeckMsg, DeckWake},
        queue::{HostPart, HostProtocol},
        tempo::{Prepared, Request},
    },
};

impl<S, D> HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: ?Sized + HostedDeck<S>,
{
    fn advance_tempo(
        &mut self,
        request: &mut Request,
    ) -> Result<Option<Prepared>, Rejection<PlayError>> {
        if self
            .session
            .channel
            .as_ref()
            .is_none_or(ScopedSender::is_closed)
        {
            return Err(Rejection::Unanswered);
        }
        let Some(epoch) = self.tempo_epoch() else {
            return Ok(None);
        };
        if let Some(prepared) = request.prepared.take() {
            if request.epoch == epoch {
                let waker = DeckWake::waker(&self.inbox, DeckMsg::Receipts);
                return match prepared
                    .decision
                    .poll_ready(&mut Context::from_waker(&waker))
                {
                    Poll::Ready(PublicationState::Ready | PublicationState::Published) => {
                        Ok(Some(prepared))
                    }
                    Poll::Ready(PublicationState::Aborted) if request.when == When::Next => {
                        drop(prepared);
                        Ok(None)
                    }
                    Poll::Ready(PublicationState::Aborted) => Err(Rejection::Aborted),
                    _ => {
                        request.prepared = Some(prepared);
                        Ok(None)
                    }
                };
            }
            tracing::debug!(seq = ?prepared.seq, ?epoch, "prepared tempo left its session axis");
            drop(prepared);
            if request.when != When::Next {
                return Err(Rejection::Stale);
            }
            request.epoch = epoch;
        }
        self.place_tempo(request, epoch)?;
        Ok(None)
    }

    /// Withdraws an unaccepted intent, or accepts it when its votes already
    /// published it.
    fn cancel_request(&mut self, mut request: Request, reason: Rejection<PlayError>) {
        if let Some(mut prepared) = request.prepared.take()
            && prepared.decision.withdraw().is_err()
        {
            self.accept_tempo(request, prepared);
            return;
        }
        self.retire_tempo(request, reason);
    }

    /// Withdraws every unaccepted intent once an affected member left.
    pub(super) fn cancel_tempo(&mut self) {
        for request in std::mem::take(&mut self.session.tempo_admission.requests) {
            self.cancel_request(request, Rejection::Aborted);
        }
    }

    pub(super) fn close_tempo_member(&mut self, id: crate::DeckId) -> Result<(), PlayError> {
        let mut result = Ok(());
        let mut affected = false;
        self.with_deck(id, &mut |deck, out, pass| {
            affected = deck.tempo_bounds(pass).participants > 0;
            result = deck.close(out);
        })?;
        if affected && (result.is_ok() || matches!(&result, Err(PlayError::SessionGone { .. }))) {
            self.cancel_tempo();
        }
        result
    }

    fn exec_unaffected_tempo(
        &mut self,
        value: Tempo,
        when: When<SessionFrame>,
    ) -> Result<Option<Seq>, PlayError> {
        let sent = self.session.exec_tempo(value, when, &mut ())?;
        self.each_deck(&mut |_, deck, out, pass| {
            deck.accept_tempo(pass.planned_tempo);
            deck.tick(pass, out);
        });
        Ok(sent)
    }

    fn ensure_tempo_reservation(
        &mut self,
        request: &mut Request,
        epoch: SessionEpoch,
    ) -> Result<bool, Rejection<PlayError>> {
        if request.epoch != epoch {
            if let Some((_, reserved)) = request.reserved.take()
                && let Some(channel) = &mut self.session.channel
            {
                channel.cancel_root(reserved);
            }
            request.epoch = epoch;
        }
        if request.reserved.is_none() {
            match self.reserve_tempo(request.value, epoch) {
                Ok(reserved) => request.reserved = Some(reserved),
                Err(PlayError::Full(_)) => return Ok(false),
                Err(_) => return Err(Rejection::Unanswered),
            }
        }
        Ok(true)
    }

    fn place_tempo(
        &mut self,
        request: &mut Request,
        epoch: SessionEpoch,
    ) -> Result<(), Rejection<PlayError>> {
        if request.epoch != epoch && request.when != When::Next {
            return Err(Rejection::Stale);
        }
        if !self.session.timeline.confirms(Some(epoch)) {
            return Ok(());
        }
        let Some(bounds) = self.tempo_bounds() else {
            return Ok(());
        };
        let at = match request.when {
            When::At(at) if at < bounds.earliest => return Err(Rejection::Late),
            When::At(at) => at,
            When::Next => bounds.earliest,
            When::Deferred => return Err(Rejection::Aborted),
        };
        if self.session.timeline.has_tempo(request.value, at) {
            return Err(Rejection::Refused(PlayError::Superseded));
        }
        if !bounds.ready || self.shared_after(at) {
            return Ok(());
        }
        if !self.ensure_tempo_reservation(request, epoch)? {
            return Ok(());
        }
        match self.prepare_tempo(request, bounds, at, epoch) {
            Ok(prepared) => {
                request.prepared = Some(prepared);
                Ok(())
            }
            Err(PlayError::NotReady | PlayError::Full(_)) if request.when == When::Next => Ok(()),
            Err(error) => {
                tracing::debug!(%error, "tempo preparation failed");
                Err(Rejection::Aborted)
            }
        }
    }

    /// Runs before receipts are routed: a unanimous decision runs without
    /// an owner turn, so the owner accepts it before its root receipt.
    pub(super) fn poll_tempo(&mut self) {
        self.adopt_tempo();
        let callers: Vec<Seq> = self
            .session
            .tempo_admission
            .requests
            .iter()
            .map(|request| request.caller)
            .collect();
        for caller in callers {
            let Some(mut request) = self.session.tempo_admission.take(caller) else {
                continue;
            };
            match self.advance_tempo(&mut request) {
                Ok(Some(prepared)) => self.accept_tempo(request, prepared),
                Ok(None) => self.session.tempo_admission.insert(request),
                Err(reason) => self.retire_tempo(request, reason),
            }
        }
    }

    pub(super) fn request_tempo(
        &mut self,
        value: Tempo,
        when: When<SessionFrame>,
    ) -> Result<Option<Seq>, PlayError> {
        if when == When::Deferred {
            return Err(PlayError::Untimed);
        }
        self.session.check_when(when)?;
        let shared = self.session.timeline.has_shared_pending();
        if !shared && (self.session.channel.is_none() || self.decks.0.is_empty()) {
            return self.exec_unaffected_tempo(value, when);
        }
        let bounds = self.tempo_bounds();
        let frame = match when {
            When::At(at) => Some(at),
            _ => bounds.map(|bounds| bounds.earliest),
        };
        if frame.is_some_and(|frame| self.session.timeline.has_tempo(value, frame)) {
            self.supersede_tempo(when);
            return Ok(None);
        }
        if !shared && bounds.is_some_and(|bounds| bounds.participants == 0 && bounds.ready) {
            self.supersede_tempo(when);
            return self.exec_unaffected_tempo(value, when);
        }
        let epoch = self.tempo_epoch().ok_or(PlayError::Untimed)?;
        let (batch, reserved) = self.reserve_tempo(value, epoch)?;
        let caller = self.session.edit_seq(batch);
        self.supersede_tempo(when);
        self.session.tempo_admission.insert(Request {
            caller,
            value,
            when,
            epoch,
            reserved: Some((batch, reserved)),
            prepared: None,
        });
        self.poll_tempo();
        Ok(Some(caller))
    }

    fn reserve_tempo(
        &mut self,
        value: Tempo,
        epoch: SessionEpoch,
    ) -> Result<(Seq, RootReservation<HostProtocol>), PlayError> {
        self.session
            .channel
            .as_mut()
            .ok_or(PlayError::Closed)?
            .reserve_root(Batch {
                basis: Vec::new(),
                commands: vec![HostPart::TempoProposal { value, epoch }],
            })
            .map_err(|error| match error {
                SendError::Full(_) => PlayError::Full("host"),
                SendError::Closed(_) => PlayError::Closed,
                SendError::Target(_) => {
                    PlayError::Internal("tempo proposal has a root target".into())
                }
            })
    }

    pub(super) fn retire_tempo(&mut self, request: Request, reason: Rejection<PlayError>) {
        self.session
            .tempo_admission
            .retire(request, reason, &mut self.session.channel);
    }

    /// Whether an older shared step, accepted or still in admission, lies
    /// after `at`: a shared step at `at` would make its children stale.
    fn shared_after(&self, at: SessionFrame) -> bool {
        self.session.timeline.has_shared_after(at)
            || self.session.tempo_admission.prepared_after(at)
    }

    /// Withdraws the unaccepted intents a new intent at `when` decides: older
    /// earliest intents, or an older intent on the same exact frame.
    fn supersede_tempo(&mut self, when: When<SessionFrame>) {
        let superseded: Vec<Request> = self
            .session
            .tempo_admission
            .requests
            .extract_if(.., |request| request.when == when)
            .collect();
        for request in superseded {
            self.cancel_request(request, Rejection::Refused(PlayError::Superseded));
        }
    }

    pub(super) fn tempo_bounds(&mut self) -> Option<TempoBounds> {
        let clock = self.clock()?;
        let lead = lead_frames(self.session.cycles.tempo_lead());
        let mut bounds = TempoBounds::empty_at(clock.now + clock.delivery + lead);
        self.each_deck(&mut |_, deck, _, pass| bounds.include(deck.tempo_bounds(pass)));
        Some(bounds)
    }

    fn tempo_epoch(&mut self) -> Option<SessionEpoch> {
        self.session
            .transport_observation
            .as_mut()
            .map(|view| view.read().session_grid().epoch())
    }
}
