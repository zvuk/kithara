use std::{convert::Infallible, num::NonZeroU32};

use kithara_command::{
    Batch, LiveError, Outcome, Port as _, Protocol, Receipt, Rejection, ScopedSender, SendError,
    Seq, When,
};
use kithara_config::ConfigOwner;
use kithara_play::{FxSlotChange, PlayError};
use kithara_render::{bridge::FxCellChange, rt::converge_fx_slots};
use kithara_signal::{SessionEpoch, SessionFrame};
use tracing::{error, warn};

use super::{
    SessionError,
    context::SessionGraph,
    cycle::{
        command::{CyclePart, EditHeader},
        launch::lead_frames,
    },
    dispatch::invalidate_audio_route,
    state::{OutputPhase, SessionState},
    timeline::Accepted,
    transport::{TransportEvent, TransportProcessError, publish_transport_event},
};
use crate::{
    HostSettled,
    api::{Tempo, TransportRevision},
    settings::{HostSettingsChange, HostSettingsExec},
};

#[derive(Clone, Copy, Debug)]
pub(crate) enum HostPart {
    Settings(HostSettingsChange),
    Fx(FxCellChange),
    TempoProposal { value: Tempo, epoch: SessionEpoch },
    Cycle(CyclePart),
}

impl HostPart {
    pub(crate) const fn settings_change(self) -> Option<HostSettingsChange> {
        match self {
            Self::Settings(change) => Some(change),
            Self::TempoProposal { value, .. } => Some(HostSettingsChange::Tempo(value)),
            Self::Cycle(_) | Self::Fx(_) => None,
        }
    }

    /// The committed tempo step this part carries, when it carries one.
    pub(crate) fn tempo_step(self) -> Option<Tempo> {
        match self.settings_change() {
            Some(HostSettingsChange::Tempo(tempo)) => Some(tempo),
            _ => None,
        }
    }

    pub(crate) fn validate_epoch(self, actual: SessionEpoch) -> Result<(), TransportProcessError> {
        let epoch = match self {
            Self::TempoProposal { epoch, .. }
            | Self::Cycle(CyclePart::Header(EditHeader { epoch, .. })) => Some(epoch),
            _ => None,
        };
        if epoch.is_some_and(|epoch| epoch != actual) {
            return Err(TransportProcessError::SessionAxisRestarted);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) enum HostProtocol {}

impl Protocol for HostProtocol {
    type Applied = TransportRevision;
    type Clock = SessionFrame;
    type Command = HostPart;
    type Refusal = TransportProcessError;
    type Target = Infallible;

    /// A tempo sent before the proposal sits on its planned trajectory.
    /// One sent after it on the same frame runs after it. Only a later
    /// tempo stepping before the proposal's frame invalidates it.
    fn conflicts(
        (seq, when, proposal): (Seq, When<SessionFrame>, &Batch<Self>),
        (other_seq, other_when, retained): (Seq, When<SessionFrame>, &Batch<Self>),
    ) -> bool {
        other_seq > seq
            && other_when < when
            && [proposal, retained].into_iter().all(|batch| {
                batch.commands.iter().any(|part| {
                    matches!(part.settings_change(), Some(HostSettingsChange::Tempo(_)))
                })
            })
    }

    fn frames_since(at: SessionFrame, start: SessionFrame) -> Option<u64> {
        at.frames_since(start)
    }
}

impl<T, S> HostSettingsExec<()> for SessionState<T, S> {
    type At = When<SessionFrame>;
    type Output = Result<Option<Seq>, PlayError>;

    fn exec_live(
        &mut self,
        change: HostSettingsChange,
        at: Self::At,
        _cx: &mut (),
    ) -> Self::Output {
        self.check_when(at)?;
        if self.channel.is_none() {
            self.settings.apply(change)?;
            if let HostSettingsChange::Tempo(tempo) = change {
                self.timeline.initial_tempo(tempo);
            }
            self.publish_root();
            return Ok(None);
        }
        self.place(None, change, at)
    }

    fn exec_sample_rate(&mut self, value: NonZeroU32, at: Self::At, _cx: &mut ()) -> Self::Output {
        if at != When::Next {
            return Err(PlayError::Untimed);
        }
        self.output.check_sample_rate(value)?;
        self.settings.apply(HostSettingsChange::SampleRate(value))?;
        self.publish_root();
        if self.output_phase == OutputPhase::Starting {
            return Ok(None);
        }
        invalidate_audio_route(self, "sample rate change")
            .map(|()| None)
            .map_err(PlayError::from)
    }

    fn exec_tempo(&mut self, value: Tempo, at: Self::At, cx: &mut ()) -> Self::Output {
        self.exec_live(HostSettingsChange::Tempo(value), at, cx)
    }
}

impl<T, S> SessionState<T, S> {
    /// Checks a batch of session FX slot edits as a whole.
    /// Places it on the root queue, or applies it directly when no stream
    /// or held deck exists.
    pub(crate) fn exec_fx(
        &mut self,
        at: When<SessionFrame>,
        changes: &[FxSlotChange],
    ) -> Result<Option<Seq>, PlayError>
    where
        S: 'static,
    {
        let changes = self.fx_values.resolve(changes)?;
        self.check_when(at)?;
        if changes.is_empty() {
            return Ok(None);
        }
        if self.channel.is_none() || (self.stream.is_none() && self.deck_nodes.is_empty()) {
            for change in changes {
                self.mark_fx_user_set(change);
                self.fx_values.apply(change, None);
            }
            if let Some(store) = self.ctx.as_mut().and_then(SessionGraph::proc_store_mut) {
                let _ = converge_fx_slots(store, &self.fx_values);
            }
            self.refresh_fx_activation_init();
            self.publish_root();
            return Ok(None);
        }
        let channel = self.channel.as_mut().ok_or(PlayError::Closed)?;
        let commands = changes.into_iter().map(HostPart::Fx).collect();
        let batch = Batch {
            commands,
            basis: Vec::new(),
        };
        let seq = channel.send(at, batch).map_err(|error| match error {
            SendError::Full(_) => SessionError::HostQueueFull.into(),
            SendError::Closed(_) => PlayError::Closed,
            SendError::Target(_) => {
                PlayError::Internal("a host FX slot batch names a target".to_owned())
            }
        })?;
        Ok(Some(seq))
    }

    /// Sends an accepted change to the transport. An as-soon-as-possible
    /// change goes on the first applicable frame while the pass clock
    /// counts on the transport's axis. Otherwise it targets the next block.
    /// A tempo takes its step on the accepted map. `caller` names a
    /// re-placed change; `None` means a newer change of that setting wins.
    fn place(
        &mut self,
        caller: Option<Seq>,
        change: HostSettingsChange,
        at: When<SessionFrame>,
    ) -> Result<Option<Seq>, PlayError> {
        let asap = at == When::Next;
        let epoch = self
            .transport_observation
            .as_mut()
            .map(|observation| observation.read().session_grid().epoch());
        let tempo = matches!(change, HostSettingsChange::Tempo(_));
        let lead = if tempo { self.cycles.tempo_lead() } else { 0 };
        let bound = self
            .iteration_clock
            .filter(|_| self.timeline.confirms(epoch))
            .map(|clock| clock.now + clock.delivery + lead_frames(lead));
        if let (When::At(frame), Some(bound)) = (at, bound)
            && tempo
            && frame < bound
        {
            return Err(PlayError::Late);
        }
        let when = match (at, bound) {
            (When::Next, Some(bound)) => When::At(bound),
            (at, _) => at,
        };
        let Some(placement) = self
            .timeline
            .plan(caller, change, when, asap, epoch, bound)?
        else {
            return Ok(None);
        };
        let channel = self.channel.as_mut().ok_or(PlayError::Closed)?;
        let batch = self
            .settings
            .send(channel, placement.when(), change, HostPart::Settings)
            .map_err(|error| match error {
                LiveError::Invalid(error) => error,
                LiveError::Send(SendError::Full(_)) => SessionError::HostQueueFull.into(),
                LiveError::Send(SendError::Closed(_)) => PlayError::Closed,
                LiveError::Send(SendError::Target(_)) => {
                    PlayError::Internal("a host settings batch names a target".to_owned())
                }
            })?;
        self.timeline
            .accept(caller, batch, change, asap, epoch, &placement);
        if matches!(change, HostSettingsChange::Tempo(_)) {
            self.publish_samplers();
        }
        Ok(Some(batch))
    }
}

/// An accepted as-soon-as-possible change whose frame the transport
/// refused. It moves to a new frame once receipts read with it settle.
/// A newer change refused in the same block no longer stands; one applied
/// in that block keeps the setting.
pub(crate) struct Moved {
    accepted: Accepted,
    change: HostSettingsChange,
    when: When<SessionFrame>,
}

pub(crate) fn settle_root_receipts<T, S>(state: &mut SessionState<T, S>) {
    let mut moved = Vec::new();
    while let Some(receipt) = state.channel.as_mut().and_then(ScopedSender::root_receipt) {
        settle_receipt(state, &receipt, &mut moved);
    }
    place_moved(state, moved);
}

fn settle_fx_receipt<T, S>(
    state: &mut SessionState<T, S>,
    receipt: &Receipt<HostProtocol>,
) -> bool {
    let cmds = &receipt.batch().commands;
    if !cmds.iter().any(|p| matches!(p, HostPart::Fx(_))) {
        return false;
    }
    let outcome = match *receipt.outcome() {
        Outcome::Applied { at, .. } => {
            for &part in cmds {
                if let HostPart::Fx(change) = part {
                    state.fx_values.apply(change, Some(receipt.seq()));
                }
            }
            state.publish_root();
            Ok(at)
        }
        Outcome::Rejected(Rejection::Late) => Err(Rejection::Late),
        Outcome::Rejected(Rejection::Stale) => Err(Rejection::Stale),
        Outcome::Rejected(Rejection::Aborted) => Err(Rejection::Aborted),
        Outcome::Rejected(Rejection::Unanswered) => Err(Rejection::Unanswered),
        Outcome::Rejected(Rejection::Refused(r)) => {
            Err(Rejection::Refused(PlayError::Internal(r.to_string())))
        }
    };
    let seq = receipt.seq();
    state.settled.push(HostSettled::Batch { seq, outcome });
    cmds.iter().all(|p| matches!(p, HostPart::Fx(_)))
}

/// Settles one root receipt routed here by the owner. An applied change
/// updates Host settings, and a tempo change is announced. A refused
/// as-soon-as-possible change joins `moved` for [`place_moved`] after
/// sibling receipts settle. Any other refused change leaves the accepted
/// map and answers its caller.
pub(crate) fn settle_receipt<T, S>(
    state: &mut SessionState<T, S>,
    receipt: &Receipt<HostProtocol>,
    moved: &mut Vec<Moved>,
) {
    super::tempo::adopt_published(state, receipt.seq());
    if state.tempo_admission.receipt(receipt) {
        return;
    }
    if super::cycle::control::settle_cycle_receipt(state, receipt) {
        return;
    }
    if settle_fx_receipt(state, receipt) {
        return;
    }
    let before = *state.settings.config();
    let Some(settled) = state.settings.settle(receipt) else {
        return;
    };
    let applied = matches!(receipt.outcome(), Outcome::Applied { .. });
    let Some(accepted) = state.timeline.settle(receipt.seq(), applied) else {
        error!(seq = ?receipt.seq(), change = ?settled.change, "a host settings receipt answers no accepted change");
        return;
    };
    let rejection = match receipt.outcome() {
        Outcome::Applied { at, data } => {
            for held in moved.iter_mut() {
                held.accepted.yield_to(&accepted);
            }
            state.settled.push(accepted.settled(Ok(*at)));
            state.publish_root();
            let HostSettingsChange::Tempo(tempo) = settled.change else {
                return;
            };
            if tempo == before.tempo() {
                return;
            }
            publish_transport_event(
                state,
                &TransportEvent::TempoCommitted {
                    revision: u64::from(*data),
                    beats_per_minute: tempo.beats_per_minute(),
                },
            );
            return;
        }
        Outcome::Rejected(rejection) => {
            state.publish_samplers();
            *rejection
        }
    };
    let moves = matches!(
        rejection,
        Rejection::Late
            | Rejection::Refused(
                TransportProcessError::SessionAxisRestarted
                    | TransportProcessError::FrameDiscontinuity
            )
    );
    let outcome = match rejection {
        _ if accepted.superseded() => Err(Rejection::Refused(PlayError::Superseded)),
        _ if moves && accepted.asap() => {
            moved.push(Moved {
                accepted,
                change: settled.change,
                when: settled.when,
            });
            return;
        }
        _ if moves => Err(Rejection::Late),
        Rejection::Late => Err(Rejection::Late),
        Rejection::Stale => Err(Rejection::Stale),
        Rejection::Aborted => Err(Rejection::Aborted),
        Rejection::Unanswered => Err(Rejection::Unanswered),
        Rejection::Refused(reason) => {
            Err(Rejection::Refused(PlayError::Internal(reason.to_string())))
        }
    };
    answer(state, &accepted, outcome, settled.change, settled.when);
}

pub(crate) fn place_moved<T, S>(state: &mut SessionState<T, S>, moved: Vec<Moved>) {
    for Moved {
        accepted,
        change,
        when,
    } in moved
    {
        let newer = accepted.shared && state.tempo_admission.supersedes(accepted.caller());
        if accepted.shared
            && !accepted.superseded()
            && !newer
            && let HostSettingsChange::Tempo(value) = change
        {
            let Some(epoch) = state
                .transport_observation
                .as_mut()
                .map(|view| view.read().session_grid().epoch())
            else {
                state
                    .settled
                    .push(accepted.settled(Err(Rejection::Unanswered)));
                continue;
            };
            state
                .tempo_admission
                .replay(accepted.caller(), value, epoch);
            continue;
        }
        let outcome = if accepted.superseded() || newer {
            Err(Rejection::Refused(PlayError::Superseded))
        } else {
            match state.place(Some(accepted.caller()), change, When::Next) {
                Ok(Some(_)) => continue,
                Ok(None) => Err(Rejection::Refused(PlayError::Superseded)),
                Err(PlayError::Late) => Err(Rejection::Late),
                Err(error) => Err(Rejection::Refused(error)),
            }
        };
        answer(state, &accepted, outcome, change, when);
    }
}

fn answer<T, S>(
    state: &mut SessionState<T, S>,
    accepted: &Accepted,
    outcome: Result<SessionFrame, Rejection<PlayError>>,
    change: HostSettingsChange,
    when: When<SessionFrame>,
) {
    let answer = accepted.settled(outcome);
    let HostSettled::Settings {
        outcome: Err(rejection),
        ..
    } = &answer
    else {
        state.settled.push(answer);
        return;
    };
    match rejection {
        Rejection::Refused(PlayError::Superseded) => {}
        Rejection::Unanswered => {
            error!(change = ?change, "the transport dropped a host settings change unanswered");
        }
        rejection => {
            warn!(?rejection, change = ?change, "host settings change was not applied");
            if let When::At(_) = when {
                let reason = format!("host settings change was not applied: {rejection:?}");
                publish_transport_event(
                    state,
                    &TransportEvent::Failed {
                        revision: None,
                        reason,
                    },
                );
            }
        }
    }
    state.settled.push(answer);
}
