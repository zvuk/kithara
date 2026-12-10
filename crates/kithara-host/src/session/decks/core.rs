use std::task::Waker;

use kithara_command::{Live, ScopeId, Seq};
use kithara_effects::DeckEffect;
use kithara_play::{HostedDeck, PlayError};
use kithara_render::{
    bridge::{DeckEvents, DeckMixSettings, DeckProtocol, DeckSnapshot},
    rt::MixerInputs,
};
use triple_buffer::Output;

use crate::{DeckId, session::SessionError};

/// The sole owner record for a held deck and its mixer endpoints.
pub(crate) struct Deck<S, D: ?Sized> {
    pub(crate) deck: Box<D>,
    pub(crate) admission_waker: Waker,
    pub(crate) scope: ScopeId,
    pub(crate) releasing: bool,
    pub(crate) dispatches: Vec<Seq>,
    pub(crate) receipts: DeckEvents,
    pub(crate) mix: Live<DeckMixSettings, DeckProtocol>,
    pub(crate) snapshot: Output<DeckSnapshot>,
    pub(crate) suspended_at: Option<u64>,
    pub(crate) session_bus: kithara_events::EventBus,
    marker: std::marker::PhantomData<fn() -> S>,
}

impl<S, D: ?Sized + HostedDeck<S>> Deck<S, D> {
    pub(crate) fn new(
        deck: Box<D>,
        effects: Vec<Box<dyn DeckEffect>>,
        scope: ScopeId,
        admission_waker: Waker,
    ) -> (Self, MixerInputs) {
        let config = deck.mixer_config();
        let Ok(mix) = Live::new(config.mix());
        let (ends, inputs) = MixerInputs::new(scope, config, effects);
        let session_bus = deck
            .resource_prep()
            .map_or_else(kithara_events::EventBus::default, |prep| prep.bus.clone());
        (
            Self {
                deck,
                admission_waker,
                scope,
                releasing: false,
                dispatches: Vec::new(),
                receipts: ends.events,
                snapshot: ends.snapshot,
                mix,
                suspended_at: None,
                session_bus,
                marker: std::marker::PhantomData,
            },
            inputs,
        )
    }
}

/// Decks held only on the owner's session thread.
#[derive_where::derive_where(Default)]
pub(crate) struct Decks<S, D: ?Sized>(pub(crate) Vec<(DeckId, Deck<S, D>)>);

impl<S, D: ?Sized> Decks<S, D> {
    pub(crate) fn index(&self, id: DeckId) -> Result<usize, PlayError> {
        self.0
            .iter()
            .position(|(held, _)| *held == id)
            .ok_or_else(|| SessionError::DeckNotFound(id).into())
    }
}
