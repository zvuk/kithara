use std::{marker::PhantomData, num::NonZeroU32};

use kithara_command::{Seq, When};
use kithara_host::{
    DeckId, HostCommand, HostOwner, HostRegistration, HostSettingsChange, HostSettingsExec,
    HostSettled, PassClock, api::Tempo,
};
use kithara_play::{
    DeckControl, DeckPass, HostedDeck, Outbox, PlayError, SessionTransportSnapshot,
};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};

use crate::{GridAnswer, LinkedDeck, LinkedHostConfig, LinkedHostDeck, Unlinked};

/// A command run on one linked member in the Host pass.
type LinkedVisit<'a, S> = dyn FnMut(&mut dyn LinkedDeck<S>, &mut Outbox<'_>, DeckPass<'_>) -> Result<Option<Seq>, PlayError>
    + 'a;

/// Owner commands for a linked Host and the decks it holds.
pub enum LinkedHostCommand<S> {
    /// A Host command: registration and configuration go through the
    /// decorator, the rest to the owner it wraps.
    Host(HostCommand<LinkedHostDeck<S>>),
    Sync {
        deck: DeckId,
        on: bool,
    },
    /// Inverts the linked member's current sync intent.
    ToggleSync {
        deck: DeckId,
    },
    Grid {
        deck: DeckId,
        answer: GridAnswer,
    },
}

impl<S> From<HostCommand<LinkedHostDeck<S>>> for LinkedHostCommand<S> {
    fn from(command: HostCommand<LinkedHostDeck<S>>) -> Self {
        Self::Host(command)
    }
}

/// Decorates the session owner with linked deck registration and retiming
/// on the tempo map the Host publishes.
pub struct LinkedHost<S, H> {
    inner: H,
    epoch: Option<SessionEpoch>,
    schema: PhantomData<fn() -> S>,
}

impl<S: 'static, H: HostOwner<S>> LinkedHost<S, H> {
    /// Starts before observing any session axis.
    #[must_use]
    pub fn new(config: LinkedHostConfig<H>) -> Self {
        let LinkedHostConfig { mut inner } = config;
        inner.require_continuous_output();
        Self {
            inner,
            epoch: None,
            schema: PhantomData,
        }
    }
}

impl<S: 'static, H: HostOwner<S, Deck = LinkedHostDeck<S>>> LinkedHost<S, H> {
    fn lead(&mut self, delivery: FrameCount) -> FrameCount {
        let mut lead = delivery;
        self.inner.each_deck(&mut |_id, deck, _out, _pass| {
            if let LinkedHostDeck::Linked(deck) = deck
                && deck.synced()
                && let Some(lane) = deck.lead(delivery)
            {
                lead = lead.max(lane);
            }
        });
        lead
    }

    fn observe_axis(&mut self) {
        let Some(transport) = self.inner.transport() else {
            return;
        };
        let epoch = transport.session_epoch();
        if self.epoch == Some(epoch) {
            return;
        }
        self.epoch = Some(epoch);
        if let Some(PassClock { now, delivery, .. }) = self.inner.clock() {
            let at = now + self.lead(delivery);
            self.inner.each_deck(&mut |_id, deck, out, pass| {
                if let LinkedHostDeck::Linked(deck) = deck {
                    deck.realign(pass.planned_tempo, at, out);
                }
            });
        }
    }

    /// Runs `visit` on a linked member; an ordinary member refuses the named command.
    fn with_linked(
        &mut self,
        id: DeckId,
        name: &str,
        value: f32,
        visit: &mut LinkedVisit<'_, S>,
    ) -> Result<Option<Seq>, PlayError> {
        let mut sent = Ok(None);
        self.inner.with_deck(id, &mut |deck, out, pass| {
            sent = match deck {
                LinkedHostDeck::Linked(deck) => visit(&mut **deck, out, pass),
                LinkedHostDeck::Ordinary(_) => Err(PlayError::InvalidParameter {
                    name: name.into(),
                    value,
                }),
            };
        })?;
        sent
    }

    fn set_sync(&mut self, deck: DeckId, on: Option<bool>) -> Result<Option<Seq>, PlayError> {
        let value = if on == Some(true) { 1.0 } else { 0.0 };
        self.with_linked(deck, "sync", value, &mut |member, out, pass| {
            let requested = member.sync_requested();
            let on = on.unwrap_or(!requested);
            if on && (!member.synced() || !requested) {
                member.retime(pass.planned_tempo, &[pass.now], out);
            }
            member.sync(on, out)
        })?;
        Ok(None)
    }
}

impl<S, H, D> HostRegistration<S, D, dyn LinkedDeck<S>> for LinkedHost<S, H>
where
    S: 'static,
    H: HostOwner<S, Deck = LinkedHostDeck<S>>,
    D: LinkedDeck<S> + DeckControl,
{
    fn into_deck(deck: D) -> Box<Self::Deck> {
        Box::new(LinkedHostDeck::Linked(Box::new(deck)))
    }
}

impl<S, H, D> HostRegistration<S, Unlinked<D>, dyn HostedDeck<S>> for LinkedHost<S, H>
where
    S: 'static,
    H: HostOwner<S, Deck = LinkedHostDeck<S>>,
    D: HostedDeck<S> + DeckControl,
{
    fn into_deck(deck: Unlinked<D>) -> Box<Self::Deck> {
        Box::new(LinkedHostDeck::Ordinary(Box::new(deck.0)))
    }
}

impl<S: 'static, H: HostOwner<S, Deck = LinkedHostDeck<S>>> HostOwner<S> for LinkedHost<S, H> {
    type Command = LinkedHostCommand<S>;
    type Deck = LinkedHostDeck<S>;

    fn apply(&mut self, command: Self::Command) -> Result<Option<Seq>, PlayError> {
        match command {
            LinkedHostCommand::Host(HostCommand::Register { id, deck }) => {
                self.register(id, deck).map(|()| None)
            }
            LinkedHostCommand::Host(HostCommand::Configure(change, at)) => {
                self.exec(change, at, &mut ())
            }
            LinkedHostCommand::Host(command) => self.inner.apply(H::Command::from(command)),
            LinkedHostCommand::Sync { deck, on } => self.set_sync(deck, Some(on)),
            LinkedHostCommand::ToggleSync { deck } => self.set_sync(deck, None),
            LinkedHostCommand::Grid { deck, answer } => {
                self.with_linked(deck, "grid", 0.0, &mut |deck, out, pass| {
                    deck.retime(pass.planned_tempo, &[], out);
                    deck.grid(answer.clone(), out);
                    Ok(None)
                })
            }
        }
    }

    fn begin_pass(&mut self) {
        self.inner.begin_pass();
        self.observe_axis();
    }

    fn register(&mut self, id: DeckId, deck: Box<Self::Deck>) -> Result<(), PlayError> {
        let linked = matches!(&*deck, LinkedHostDeck::Linked(_));
        self.inner.register(id, deck)?;
        if !linked {
            return Ok(());
        }
        self.inner.with_deck(id, &mut |deck, out, pass| {
            if let LinkedHostDeck::Linked(deck) = deck {
                deck.retime(pass.planned_tempo, &[pass.now], out);
            }
        })
    }

    fn release_id(command: &Self::Command) -> Option<DeckId> {
        match command {
            LinkedHostCommand::Host(HostCommand::Release(deck)) => Some(*deck),
            _ => None,
        }
    }

    delegate::delegate! {
        to self.inner {
            fn poll_output(&mut self) -> std::task::Poll<Result<(), PlayError>>;
            fn blocked_release(&mut self, id: DeckId) -> Option<PlayError>;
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
            fn pass(&mut self) -> Vec<HostSettled>;
        }
    }
}

impl<S: 'static, H: HostOwner<S, Deck = LinkedHostDeck<S>>> HostSettingsExec<()>
    for LinkedHost<S, H>
{
    type At = When<SessionFrame>;
    type Output = Result<Option<Seq>, PlayError>;

    delegate::delegate! {
        to self.inner {
            fn exec_sample_rate(&mut self, value: NonZeroU32, at: Self::At, cx: &mut ()) -> Self::Output;
            fn exec_live(&mut self, change: HostSettingsChange, at: Self::At, cx: &mut ()) -> Self::Output;
            fn exec_tempo(&mut self, value: Tempo, at: Self::At, cx: &mut ()) -> Self::Output;
        }
    }
}
