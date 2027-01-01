use kithara_command::ScopeId;
use kithara_effects::DeckEffect;
use ringbuf::{HeapProd, HeapRb, traits::Split};
use triple_buffer::{Input, triple_buffer};

use super::{DeckMixerConfig, PreparedSource, SourceLayout};
use crate::bridge::{
    DeckEnds, DeckEvent, DeckEvents, DeckSnapshot, FxSnapshot, LayoutRevision, ParameterSnapshot,
};

/// Fixed mixer configuration, the deck's prepared effects and its publishing
/// ends, consumed at construction.
#[non_exhaustive]
pub struct MixerInputs {
    pub(crate) scope: ScopeId,
    pub(crate) events: HeapProd<DeckEvent>,
    pub(crate) snapshot: Input<DeckSnapshot>,
    pub(crate) config: DeckMixerConfig,
    /// One effect per FX unit, in unit order, held for the deck's lifetime.
    pub(crate) fx: Vec<Box<dyn DeckEffect>>,
    /// The prepared instrument source; `None` selects the player source.
    pub(crate) source: Option<PreparedSource>,
}

impl MixerInputs {
    /// Allocates the deck's event and snapshot channels before mixer
    /// construction, for a deck with one FX unit for each of `fx`.
    #[must_use]
    pub fn new(
        scope: ScopeId,
        config: DeckMixerConfig,
        fx: Vec<Box<dyn DeckEffect>>,
    ) -> (DeckEnds, Self) {
        let slots = config.slots().get();
        let (events_tx, events_rx) =
            HeapRb::<DeckEvent>::new(slots.max(1) * crate::consts::EVENTS_PER_SLOT).split();
        let mut initial = DeckSnapshot::new(config.slots(), config.eq_bands());
        initial
            .eq
            .set_layout(Some(LayoutRevision::new(scope, None)));
        initial.fx = fx
            .iter()
            .map(|effect| FxSnapshot {
                params: vec![ParameterSnapshot::default(); effect.parameters().len()],
                ..FxSnapshot::default()
            })
            .collect();
        let (snapshot_in, snapshot_out) = triple_buffer(&initial);
        (
            DeckEnds {
                scope,
                events: DeckEvents(events_rx),
                snapshot: snapshot_out,
            },
            Self {
                scope,
                config,
                fx,
                events: events_tx,
                snapshot: snapshot_in,
                source: None,
            },
        )
    }

    /// The layout of the active source.
    #[must_use]
    pub fn source_layout(&self) -> SourceLayout {
        self.source
            .as_ref()
            .map_or_else(SourceLayout::default, |prepared| prepared.layout)
    }

    /// Attaches a prepared instrument source to this deck.
    #[must_use]
    pub fn with_source(self, source: PreparedSource) -> Self {
        Self {
            source: Some(source),
            ..self
        }
    }
}
