//! Records the tempo admissions and settlements a linked owner already returns.
//! The wrapper forwards every owner call unchanged.

use std::num::NonZeroU32;

use kithara::{
    host::{
        DeckControl, DeckId, HostCommand, HostOwner, HostRegistration, HostSettingsChange,
        HostSettingsExec, HostSettled, PassClock,
        api::{SessionTransportSnapshot, Tempo},
    },
    link::{LinkedHostCommand, LinkedHostDeck},
    platform::sync::{Arc, Mutex},
    play::{DeckPass, Outbox, PlayError},
    signal::SessionFrame,
};
use kithara_command::{Rejection, Seq, When};

/// One exact tempo the owner admitted, with the seq the caller was given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdmittedTempo {
    pub seq: Seq,
    pub tempo: Tempo,
    pub at: SessionFrame,
}

/// One tempo settlement taken from [`HostOwner::pass`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettledTempo {
    pub seq: Seq,
    pub tempo: Tempo,
    pub outcome: TempoSettlement,
}

/// Terminal tempo outcomes the owner pass already distinguishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempoSettlement {
    Accepted(SessionFrame),
    Stale,
    Aborted,
    Late,
    /// The owner destroyed the executor before it answered an accepted change.
    Unanswered,
    Other,
}

/// Admissions and settlements observed from the forwarded owner.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PublicationLog {
    pub admitted: Vec<AdmittedTempo>,
    pub settled: Vec<SettledTempo>,
}

impl PublicationLog {
    /// Settlements for the admission identified by `seq`.
    #[must_use]
    pub fn settlements(&self, seq: Seq) -> Vec<SettledTempo> {
        self.settled
            .iter()
            .copied()
            .filter(|settled| settled.seq == seq)
            .collect()
    }
}

/// Forwards a linked owner and keeps the tempo seqs its pass settles.
pub struct PublicationOwner<O> {
    inner: O,
    log: Arc<Mutex<PublicationLog>>,
}

impl<O> PublicationOwner<O> {
    #[must_use]
    pub fn new(inner: O, log: Arc<Mutex<PublicationLog>>) -> Self {
        Self { inner, log }
    }
}

impl<O: HostSettingsExec<()>> HostSettingsExec<()> for PublicationOwner<O> {
    type At = O::At;
    type Output = O::Output;

    delegate::delegate! {
        to self.inner {
            fn exec_sample_rate(&mut self, value: NonZeroU32, at: Self::At, cx: &mut ()) -> Self::Output;
            fn exec_tempo(&mut self, value: Tempo, at: Self::At, cx: &mut ()) -> Self::Output;
            fn exec_live(&mut self, change: HostSettingsChange, at: Self::At, cx: &mut ()) -> Self::Output;
        }
    }
}

impl<S, O> HostOwner<S> for PublicationOwner<O>
where
    S: 'static,
    O: HostOwner<S, Command = LinkedHostCommand<S>, Deck = LinkedHostDeck<S>>,
{
    type Command = O::Command;
    type Deck = O::Deck;

    fn apply(&mut self, command: Self::Command) -> Result<Option<Seq>, PlayError> {
        let noted = match &command {
            LinkedHostCommand::Host(HostCommand::Configure(
                HostSettingsChange::Tempo(tempo),
                When::At(at),
            )) => Some((*tempo, *at)),
            _ => None,
        };
        let result = self.inner.apply(command);
        if let Some((tempo, at)) = noted
            && let Ok(Some(seq)) = result.as_ref()
        {
            self.log.lock().admitted.push(AdmittedTempo {
                seq: *seq,
                tempo,
                at,
            });
        }
        result
    }

    fn pass(&mut self) -> Vec<HostSettled> {
        let settled = self.inner.pass();
        let mut log = self.log.lock();
        log.settled.extend(settled.iter().filter_map(settled_tempo));
        drop(log);
        settled
    }

    fn release_id(command: &Self::Command) -> Option<DeckId> {
        O::release_id(command)
    }

    delegate::delegate! {
        to self.inner {
            fn poll_output(&mut self) -> std::task::Poll<Result<(), PlayError>>;
            fn register(&mut self, id: DeckId, deck: Box<Self::Deck>) -> Result<(), PlayError>;
            fn each_deck(
                &mut self,
                visit: &mut dyn FnMut(DeckId, &mut Self::Deck, &mut Outbox<'_>, DeckPass<'_>),
            );
            fn with_deck(
                &mut self,
                id: DeckId,
                visit: &mut dyn FnMut(&mut Self::Deck, &mut Outbox<'_>, DeckPass<'_>),
            ) -> Result<(), PlayError>;
            fn require_continuous_output(&mut self);
            fn clock(&self) -> Option<PassClock>;
            fn prepare_offline(&mut self) -> Result<(), PlayError>;
            fn render_offline(
                &mut self,
                position: u64,
                frames: usize,
                output: &mut [f32],
            ) -> Result<(), PlayError>;
            fn transport(&mut self) -> Option<SessionTransportSnapshot>;
            fn host_room(&self) -> usize;
            fn begin_pass(&mut self);
            fn release_open_tempo(&mut self);
        }
    }
}

impl<S, O, D, Face> HostRegistration<S, D, Face> for PublicationOwner<O>
where
    S: 'static,
    O: HostRegistration<S, D, Face, Command = LinkedHostCommand<S>, Deck = LinkedHostDeck<S>>,
    D: DeckControl,
    Face: ?Sized,
{
    fn into_deck(deck: D) -> Box<Self::Deck> {
        O::into_deck(deck)
    }
}

fn settled_tempo(settled: &HostSettled) -> Option<SettledTempo> {
    let HostSettled::Settings {
        seq,
        change,
        outcome,
    } = settled
    else {
        return None;
    };
    let HostSettingsChange::Tempo(tempo) = *change else {
        return None;
    };
    let outcome = match outcome {
        Ok(frame) => TempoSettlement::Accepted(*frame),
        Err(Rejection::Stale) => TempoSettlement::Stale,
        Err(Rejection::Aborted) => TempoSettlement::Aborted,
        Err(Rejection::Late) => TempoSettlement::Late,
        Err(Rejection::Unanswered) => TempoSettlement::Unanswered,
        Err(_) => TempoSettlement::Other,
    };
    Some(SettledTempo {
        seq: *seq,
        tempo,
        outcome,
    })
}
