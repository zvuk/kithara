use kithara_command::{
    Outcome, Publication, PublicationState, Receipt, Rejection, RootReservation, ScopedSender, Seq,
    When,
};
use kithara_play::PlayError;
use kithara_render::bridge::DeckProtocol;
use kithara_signal::{SessionEpoch, SessionFrame};

use super::{
    queue::HostProtocol, state::SessionState, timeline::Placement, transport::TransportProcessError,
};
use crate::{HostSettled, api::Tempo, settings::HostSettingsChange};

pub(crate) struct Prepared {
    pub(crate) seq: Seq,
    pub(crate) at: SessionFrame,
    pub(crate) decision: Publication,
    pub(crate) placement: Placement,
}

pub(crate) struct Request {
    pub(crate) caller: Seq,
    pub(crate) value: Tempo,
    pub(crate) when: When<SessionFrame>,
    pub(crate) epoch: SessionEpoch,
    pub(crate) reserved: Option<(Seq, RootReservation<HostProtocol>)>,
    pub(crate) prepared: Option<Prepared>,
}

#[derive(Default)]
pub(crate) struct TempoAdmission {
    pub(crate) answers: Vec<HostSettled>,
    /// Unaccepted intents in caller order; each is placed independently.
    pub(crate) requests: Vec<Request>,
    /// A published shared tempo the decks have not been given yet.
    pub(crate) adopted: bool,
}

impl TempoAdmission {
    fn answer(&mut self, request: &Request, outcome: Result<SessionFrame, Rejection<PlayError>>) {
        self.answers.push(HostSettled::Settings {
            seq: request.caller,
            change: HostSettingsChange::Tempo(request.value),
            outcome,
        });
    }

    pub(crate) fn insert(&mut self, request: Request) {
        let index = self
            .requests
            .partition_point(|other| other.caller < request.caller);
        self.requests.insert(index, request);
    }

    /// Whether any admitted intent still waits for its decision.
    pub(crate) const fn is_pending(&self) -> bool {
        !self.requests.is_empty()
    }

    /// Whether an admitted proposal steps after `at`: a shared step at `at`
    /// would make its children stale before they apply.
    pub(crate) fn prepared_after(&self, at: SessionFrame) -> bool {
        self.requests.iter().any(|request| {
            request
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.at > at)
        })
    }

    /// Records a root receipt. An earliest change whose frame the lane
    /// missed is placed again; an exact frame ends here.
    pub(crate) fn receipt(&mut self, receipt: &Receipt<HostProtocol>) -> bool {
        let Some(index) = self.requests.iter().position(|request| {
            request
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared.seq == receipt.seq())
        }) else {
            return false;
        };
        let mut request = self.requests.remove(index);
        request.prepared = None;
        tracing::debug!(seq = ?receipt.seq(), outcome = ?receipt.outcome(), "tempo root receipt");
        let needs_placement = request.when == When::Next
            && matches!(
                receipt.outcome(),
                Outcome::Rejected(
                    Rejection::Aborted
                        | Rejection::Late
                        | Rejection::Refused(TransportProcessError::SessionAxisRestarted)
                )
            );
        if needs_placement {
            self.insert(request);
        } else {
            self.answer(&request, Err(Rejection::Aborted));
        }
        true
    }

    /// Admits a moved earliest change again in its caller's place.
    pub(crate) fn replay(&mut self, caller: Seq, value: Tempo, epoch: SessionEpoch) {
        self.insert(Request {
            caller,
            value,
            when: When::Next,
            epoch,
            reserved: None,
            prepared: None,
        });
    }

    pub(crate) fn retire(
        &mut self,
        mut request: Request,
        reason: Rejection<PlayError>,
        channel: &mut Option<ScopedSender<HostProtocol, DeckProtocol>>,
    ) {
        if let Some((_, reserved)) = request.reserved.take()
            && let Some(channel) = channel
        {
            channel.cancel_root(reserved);
        }
        if let Some(prepared) = request.prepared.take() {
            tracing::debug!(seq = ?prepared.seq, ?reason, "prepared tempo retired");
        }
        self.answer(&request, Err(reason));
    }

    /// Whether a queued earliest intent newer than `caller` decides the tempo now.
    pub(crate) fn supersedes(&self, caller: Seq) -> bool {
        self.requests
            .iter()
            .any(|newer| newer.caller > caller && newer.when == When::Next)
    }

    pub(crate) fn take(&mut self, caller: Seq) -> Option<Request> {
        let index = self
            .requests
            .iter()
            .position(|request| request.caller == caller)?;
        Some(self.requests.remove(index))
    }
}

/// Records a published shared tempo in the settings and the accepted map.
pub(crate) fn accept_published<T, S>(
    session: &mut SessionState<T, S>,
    request: &Request,
    prepared: &Prepared,
) {
    let change = HostSettingsChange::Tempo(request.value);
    session
        .settings
        .track(prepared.seq, When::At(prepared.at), change);
    session.timeline.accept(
        Some(request.caller),
        prepared.seq,
        change,
        request.when == When::Next,
        Some(request.epoch),
        &prepared.placement,
    );
    session.publish_samplers();
    session.tempo_admission.adopted = true;
}

/// Accepts the pending shared tempo whose root answers `seq` once its votes
/// published it, before that receipt settles against the accepted map.
pub(crate) fn adopt_published<T, S>(session: &mut SessionState<T, S>, seq: Seq) {
    let Some(index) = session.tempo_admission.requests.iter().position(|request| {
        request.prepared.as_ref().is_some_and(|prepared| {
            prepared.seq == seq && prepared.decision.state() == PublicationState::Published
        })
    }) else {
        return;
    };
    let mut request = session.tempo_admission.requests.remove(index);
    if let Some(prepared) = request.prepared.take() {
        accept_published(session, &request, &prepared);
    }
}
