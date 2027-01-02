use std::task::Waker;

use kithara_command::{Live, Outcome, Receipt, ScopeId, Seq};
use kithara_effects::DeckEffect;
use kithara_events::EventBus;
use kithara_play::{HostedDeck, PlayError, ResourceLoad, SourceRequest};
use kithara_render::{
    Dispatched, DispatcherProtocol, LaneId,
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
    pub(crate) dispatches: DispatchWork,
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
    /// A replacement the audio thread holds until its source retires.
    pub(crate) pending_source: Option<PendingSource<D>>,
    /// The ramp its slot tails MUST cover.
    pub(crate) tail_frames: FrameCount,
    /// The last deck sequence the retired source admitted; the candidate
    /// settles nothing at or below it.
    pub(crate) retired_through: Option<Seq>,
    /// The last deck sequence admitted on behalf of the active source.
    pub(crate) last_sent: Option<Seq>,
    marker: std::marker::PhantomData<fn() -> S>,
}

/// A source replacement admitted to the audio thread.
pub(crate) struct PendingSource<D: ?Sized> {
    pub(crate) seq: Seq,
    pub(crate) candidate: Box<D>,
    pub(crate) next: SourceGeneration,
    pub(crate) layout: SourceLayout,
    pub(crate) stage: SourceStage,
}

/// How far a replacement moved past its admission.
pub(crate) enum SourceStage {
    /// The audio thread has not answered the swap.
    Pending(SourceRequest),
    /// The swap applied; the incumbent closes.
    Closing,
    /// The incumbent's dispatcher work drains before the candidate takes over.
    Draining,
}

/// The dispatcher work one owner still awaits answers for.
#[derive(Default)]
pub(crate) struct DispatchWork {
    /// Every admitted dispatcher sequence and, for a release, its lane.
    pub(crate) pending: Vec<(Seq, Option<LaneId>)>,
    /// Loaded lanes the dispatcher has not yet acknowledged the release of.
    pub(crate) lanes: Vec<LaneId>,
}

impl DispatchWork {
    /// Whether `seq` is an admitted dispatcher operation of this owner.
    pub(crate) fn owns(&self, seq: Seq) -> bool {
        self.pending.iter().any(|(held, _)| *held == seq)
    }

    /// Settles one dispatcher receipt. Returns whether `seq` was owned here.
    pub(crate) fn settle(&mut self, receipt: &Receipt<DispatcherProtocol<ResourceLoad>>) -> bool {
        let Some(index) = self
            .pending
            .iter()
            .position(|(seq, _)| *seq == receipt.seq())
        else {
            return false;
        };
        let (_, release) = self.pending.swap_remove(index);
        match receipt.outcome() {
            Outcome::Applied {
                data: Dispatched::Loaded(loaded),
                ..
            } => self.lanes.push(loaded.lane),
            Outcome::Applied {
                data: Dispatched::Released,
                ..
            } => {
                if let Some(lane) = release {
                    self.lanes.retain(|held| *held != lane);
                }
            }
            _ => {}
        }
        true
    }

    /// A loaded lane whose release no pending sequence tracks.
    pub(crate) fn next_release(&self) -> Option<LaneId> {
        self.lanes
            .iter()
            .copied()
            .find(|lane| !self.pending.iter().any(|(_, sent)| *sent == Some(*lane)))
    }

    /// Whether every dispatcher answer of this owner arrived.
    pub(crate) fn finished(&self) -> bool {
        self.pending.is_empty() && self.lanes.is_empty()
    }

    /// Takes every outstanding operation of `other`.
    pub(crate) fn append(&mut self, other: &mut Self) {
        self.pending.append(&mut other.pending);
        self.lanes.append(&mut other.lanes);
    }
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
                dispatches: DispatchWork::default(),
                receipts: ends.events,
                snapshot: ends.snapshot,
                mix,
                suspended_at: None,
                session_bus,
                generation: SourceGeneration::INITIAL,
                layout,
                slot_capacity,
                pending_source: None,
                tail_frames,
                retired_through: None,
                last_sent: None,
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
    /// Whether an ordinary pass MUST leave this deck alone: a replacement
    /// waits, or the deck is leaving.
    pub(crate) fn fenced(&self) -> bool {
        self.pending_source.is_some() || self.releasing
    }

    /// Whether the deck in the record still speaks for its own dispatcher
    /// work: nothing waits, or a swap is pending and not yet applied.
    pub(crate) fn owns_dispatches(&self) -> bool {
        !self.releasing
            && self
                .pending_source
                .as_ref()
                .is_none_or(|pending| matches!(pending.stage, SourceStage::Pending(_)))
    }

    /// Whether the incumbent's dispatcher work is draining before the
    /// candidate takes over.
    pub(crate) fn draining(&self) -> bool {
        self.pending_source
            .as_ref()
            .is_some_and(|pending| matches!(pending.stage, SourceStage::Draining))
    }

    /// Whether `seq` answers the waiting swap of this deck.
    pub(crate) fn answers_swap(&self, seq: Seq) -> bool {
        self.pending_source.as_ref().is_some_and(|pending| {
            pending.seq == seq && matches!(pending.stage, SourceStage::Pending(_))
        })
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
