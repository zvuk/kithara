use std::task::{Context, Poll};

use kithara_bufpool::HasPool;
use kithara_command::{
    Batch, Outcome, Publication, PublicationState, Receipt, Rejection, RootReservation, Seq, When,
};
use kithara_play::{HostedDeck, PlayError, TempoBounds};
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{HostCore, HostOwner, HostSettled};
use crate::{
    HostSettingsChange, HostSettingsExec,
    api::Tempo,
    session::{
        decks::{DeckMsg, DeckWake},
        queue::{HostPart, HostProtocol},
        timeline::Placement,
    },
};

enum Progress {
    Waiting,
    Prepare,
    Publish(Prepared),
}

pub(super) struct Prepared {
    pub(super) seq: Seq,
    pub(super) at: SessionFrame,
    pub(super) epoch: SessionEpoch,
    pub(super) participants: usize,
    pub(super) decision: Publication,
    pub(super) placement: Placement,
}

pub(crate) struct Request {
    pub(super) caller: Seq,
    pub(super) value: Tempo,
    pub(super) when: When<SessionFrame>,
    pub(super) epoch: SessionEpoch,
    pub(super) reserved: Option<RootReservation<HostProtocol>>,
    pub(super) prepared: Option<Prepared>,
}

#[derive(Default)]
pub(crate) struct TempoAdmission {
    pending: Option<Request>,
    pub(super) retired: Vec<Seq>,
    answers: Vec<HostSettled>,
}

impl TempoAdmission {
    pub(crate) fn pending(&self) -> bool {
        self.pending.is_some() || !self.retired.is_empty()
    }

    pub(crate) fn drain_answers(&mut self, target: &mut Vec<HostSettled>) {
        target.append(&mut self.answers);
    }

    pub(crate) fn receipt(&mut self, receipt: &Receipt<HostProtocol>) -> bool {
        if let Some(index) = self.retired.iter().position(|seq| *seq == receipt.seq()) {
            self.retired.remove(index);
            return true;
        }
        let Some(mut request) = self.pending.take_if(|request| {
            request
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.seq == receipt.seq())
        }) else {
            return false;
        };
        request.prepared = None;
        let restarted = matches!(
            receipt.outcome(),
            Outcome::Rejected(Rejection::Refused(
                crate::session::transport::TransportProcessError::SessionAxisRestarted
            ))
        );
        if restarted && request.when == When::Next {
            self.pending = Some(request);
        } else {
            self.answer(&request, Err(Rejection::Aborted));
        }
        true
    }

    fn answer(&mut self, request: &Request, outcome: Result<SessionFrame, Rejection<PlayError>>) {
        self.answers.push(HostSettled::Settings {
            seq: request.caller,
            change: HostSettingsChange::Tempo(request.value),
            outcome,
        });
    }

    pub(crate) fn replay(
        &mut self,
        caller: Seq,
        value: Tempo,
        epoch: SessionEpoch,
    ) -> Option<Request> {
        self.pending.replace(Request {
            caller,
            value,
            when: When::Next,
            epoch,
            reserved: None,
            prepared: None,
        })
    }

    pub(crate) fn retire(
        &mut self,
        mut request: Request,
        reason: Rejection<PlayError>,
        channel: &mut Option<
            kithara_command::ScopedSender<HostProtocol, kithara_render::bridge::DeckProtocol>,
        >,
    ) {
        if let Some(reserved) = request.reserved.take()
            && let Some(channel) = channel
        {
            channel.cancel_root(reserved);
        }
        if let Some(prepared) = request.prepared.take() {
            self.retired.push(prepared.seq);
            drop(prepared);
        }
        self.answer(&request, Err(reason));
    }
}

impl<S, D> HostCore<S, D>
where
    S: HasPool<f32> + Send + Sync + 'static,
    D: ?Sized + HostedDeck<S>,
{
    fn tempo_epoch(&mut self) -> Option<SessionEpoch> {
        self.session
            .transport_observation
            .as_mut()
            .map(|view| view.read().session_grid().epoch())
    }

    pub(super) fn tempo_bounds(&mut self) -> Option<TempoBounds> {
        let clock = self.clock()?;
        let mut bounds = TempoBounds {
            participants: 0,
            earliest: clock.now + clock.delivery,
            ready: true,
        };
        self.each_deck(&mut |_, deck, _, pass| bounds.include(deck.tempo_bounds(pass)));
        Some(bounds)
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
        if self.session.channel.is_none() || self.decks.0.is_empty() {
            return self.exec_unaffected_tempo(value, when);
        }
        let bounds = self.tempo_bounds();
        if self
            .session
            .tempo_admission
            .pending
            .as_ref()
            .is_some_and(|old| old.when != When::Next || when != When::Next)
        {
            return Err(PlayError::Full("tempo admission"));
        }
        let frame = match when {
            When::At(at) => Some(at),
            _ => bounds.map(|bounds| bounds.earliest),
        };
        if frame.is_some_and(|frame| self.session.timeline.has_tempo(value, frame)) {
            self.cancel_tempo(Rejection::Refused(PlayError::Superseded));
            return Ok(None);
        }
        if bounds.is_some_and(|bounds| bounds.participants == 0 && bounds.ready) {
            self.cancel_tempo(Rejection::Refused(PlayError::Superseded));
            return self.exec_unaffected_tempo(value, when);
        }
        let epoch = self.tempo_epoch().ok_or(PlayError::Untimed)?;
        let (caller, reserved) = self.reserve_tempo(value, epoch)?;
        self.cancel_tempo(Rejection::Refused(PlayError::Superseded));
        self.session.tempo_admission.pending = Some(Request {
            caller,
            value,
            when,
            epoch,
            reserved: Some(reserved),
            prepared: None,
        });
        self.poll_tempo();
        Ok(Some(caller))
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
                kithara_command::SendError::Full(_) => PlayError::Full("host"),
                kithara_command::SendError::Closed(_) => PlayError::Closed,
                kithara_command::SendError::Target(_) => {
                    PlayError::Internal("tempo proposal has a root target".into())
                }
            })
    }

    pub(super) fn retire_tempo(&mut self, request: Request, reason: Rejection<PlayError>) {
        self.session
            .tempo_admission
            .retire(request, reason, &mut self.session.channel);
    }

    pub(super) fn cancel_tempo(&mut self, reason: Rejection<PlayError>) {
        if let Some(request) = self.session.tempo_admission.pending.take() {
            self.retire_tempo(request, reason);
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
            self.cancel_tempo(Rejection::Aborted);
        }
        result
    }

    pub(super) fn poll_tempo(&mut self) {
        let Some(mut request) = self.session.tempo_admission.pending.take() else {
            return;
        };
        if self
            .session
            .channel
            .as_ref()
            .is_none_or(kithara_command::ScopedSender::is_closed)
        {
            self.retire_tempo(request, Rejection::Unanswered);
            return;
        }
        let Some(epoch) = self.tempo_epoch() else {
            self.session.tempo_admission.pending = Some(request);
            return;
        };
        match self.observe_prepared(&mut request, epoch) {
            Ok(Progress::Waiting) => self.session.tempo_admission.pending = Some(request),
            Ok(Progress::Publish(prepared)) => self.accept_tempo(request, prepared),
            Ok(Progress::Prepare) => self.place_tempo(request, epoch),
            Err(reason) => self.retire_tempo(request, reason),
        }
    }

    fn observe_prepared(
        &mut self,
        request: &mut Request,
        epoch: SessionEpoch,
    ) -> Result<Progress, Rejection<PlayError>> {
        let Some(prepared) = request.prepared.take() else {
            return Ok(Progress::Prepare);
        };
        if prepared.epoch != epoch {
            self.session.tempo_admission.retired.push(prepared.seq);
            drop(prepared);
            if request.when != When::Next {
                return Err(Rejection::Stale);
            }
            request.epoch = epoch;
            return Ok(Progress::Prepare);
        }
        let waker = DeckWake::waker(&self.inbox, DeckMsg::Receipts);
        match prepared
            .decision
            .poll_ready(&mut Context::from_waker(&waker))
        {
            Poll::Ready(PublicationState::Ready) => Ok(Progress::Publish(prepared)),
            Poll::Ready(PublicationState::Aborted) => {
                self.session.tempo_admission.retired.push(prepared.seq);
                Err(Rejection::Aborted)
            }
            _ => {
                request.prepared = Some(prepared);
                Ok(Progress::Waiting)
            }
        }
    }

    fn place_tempo(&mut self, mut request: Request, epoch: SessionEpoch) {
        if !self.session.timeline.confirms(Some(epoch)) {
            self.session.tempo_admission.pending = Some(request);
            return;
        }
        let Some(bounds) = self.tempo_bounds() else {
            self.session.tempo_admission.pending = Some(request);
            return;
        };
        let at = match request.when {
            When::At(at) if at < bounds.earliest => {
                self.retire_tempo(request, Rejection::Late);
                return;
            }
            When::At(at) => at,
            When::Next => bounds.earliest,
            When::Deferred => {
                self.retire_tempo(request, Rejection::Aborted);
                return;
            }
        };
        if self.session.timeline.has_tempo(request.value, at) {
            self.retire_tempo(request, Rejection::Refused(PlayError::Superseded));
            return;
        }
        if !bounds.ready {
            self.session.tempo_admission.pending = Some(request);
            return;
        }
        if request.epoch != epoch {
            if let Some(reserved) = request.reserved.take()
                && let Some(channel) = &mut self.session.channel
            {
                channel.cancel_root(reserved);
            }
            request.epoch = epoch;
        }
        if request.reserved.is_none() {
            match self.reserve_tempo(request.value, epoch) {
                Ok((_, reserved)) => request.reserved = Some(reserved),
                Err(PlayError::Full(_)) => {
                    self.session.tempo_admission.pending = Some(request);
                    return;
                }
                Err(_) => {
                    self.retire_tempo(request, Rejection::Unanswered);
                    return;
                }
            }
        }
        let result = self.prepare_tempo(&mut request, bounds, at, epoch);
        match result {
            Ok(prepared) => {
                request.prepared = Some(prepared);
                self.session.tempo_admission.pending = Some(request);
            }
            Err(_) => self.retire_tempo(request, Rejection::Aborted),
        }
    }
}
