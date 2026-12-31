use std::task::Waker;

use kithara_command::{Live, ScopeId, Seq};
use kithara_effects::DeckEffect;
use kithara_events::EventBus;
use kithara_play::{HostedDeck, PlayError, SourceRequest};
use kithara_render::{
    bridge::{DeckEvents, DeckMixSettings, DeckProtocol, DeckSnapshot, SourceGeneration},
    rt::{MixerInputs, SourceLayout},
};
use kithara_signal::FrameCount;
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
    pub(crate) session_bus: EventBus,
    /// The generation of the active source.
    pub(crate) generation: SourceGeneration,
    /// The channel layout its node was built with.
    pub(crate) layout: SourceLayout,
    /// Slot targets its scope reserved; a replacement MUST fit.
    pub(crate) slot_capacity: usize,
    /// A replacement the audio thread holds, waiting for its receipt.
    pub(crate) pending_source: Option<PendingSource<D>>,
    /// The sequence of the last applied replacement; earlier receipts belong
    /// to a retired source.
    pub(crate) retired_before: Option<Seq>,
    /// The ramp its slot tails MUST cover.
    pub(crate) tail_frames: FrameCount,
    /// A displaced owner and the receipt passes it still awaits, so its
    /// lanes release before it drops.
    pub(crate) retiring: Option<(Box<D>, u8)>,
    marker: std::marker::PhantomData<fn() -> S>,
}

/// A source replacement admitted to the audio thread.
pub(crate) struct PendingSource<D: ?Sized> {
    pub(crate) seq: Seq,
    pub(crate) candidate: Box<D>,
    pub(crate) next: SourceGeneration,
    pub(crate) layout: SourceLayout,
    pub(crate) request: SourceRequest,
}

impl<S, D: ?Sized + HostedDeck<S>> Deck<S, D> {
    pub(crate) fn new(
        deck: Box<D>,
        effects: Vec<Box<dyn DeckEffect>>,
        scope: ScopeId,
        admission_waker: Waker,
        layout: SourceLayout,
        slot_capacity: usize,
        tail_frames: FrameCount,
    ) -> (Self, MixerInputs) {
        let config = deck.mixer_config();
        let Ok(mix) = Live::new(config.mix());
        let (ends, inputs) = MixerInputs::new(scope, config, effects);
        let session_bus = deck
            .resource_prep()
            .map_or_else(EventBus::default, |prep| prep.bus.clone());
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
                generation: SourceGeneration::INITIAL,
                layout,
                slot_capacity,
                pending_source: None,
                retired_before: None,
                tail_frames,
                retiring: None,
                marker: std::marker::PhantomData,
            },
            inputs,
        )
    }
}

/// Decks held only on the owner's session thread.
#[derive_where::derive_where(Default)]
pub(crate) struct Decks<S, D: ?Sized>(pub(crate) Vec<(DeckId, Deck<S, D>)>);

impl<S, D: ?Sized> Deck<S, D> {
    /// Whether a displaced owner of this record awaits the receipt `seq`.
    pub(crate) fn answers_retiring(&self, seq: Seq) -> bool {
        self.retiring.is_some() && self.retired_before.is_some_and(|retired| seq > retired)
    }
}

impl<S, D: ?Sized> Decks<S, D> {
    pub(crate) fn index(&self, id: DeckId) -> Result<usize, PlayError> {
        self.0
            .iter()
            .position(|(held, _)| *held == id)
            .ok_or_else(|| SessionError::DeckNotFound(id).into())
    }
}
