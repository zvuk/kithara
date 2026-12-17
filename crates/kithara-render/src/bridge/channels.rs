use kithara_command::{LevelInbox, ScopeId};
use kithara_output::LiveOutput;
use kithara_pcm_intake::push_stereo_interleaved;
use kithara_platform::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use kithara_signal::AudioSpec;
use ringbuf::{HeapCons, HeapProd, traits::Consumer};
use triple_buffer::Output;

use super::{DeckEvent, DeckProtocol, DeckSnapshot};

/// The scope identity and observation ends of one deck's mixer.
#[non_exhaustive]
pub struct DeckEnds {
    pub scope: ScopeId,
    pub events: DeckEvents,
    pub snapshot: Output<DeckSnapshot>,
}

/// Borrows a deck's command level from the session's processor store.
pub trait SessionInbox: Send + 'static {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>>;
}

/// Events a deck's mixer reported, in the order it reported them.
pub struct DeckEvents(pub(crate) HeapCons<DeckEvent>);

impl DeckEvents {
    /// Every event reported since the last call.
    pub fn drain(&mut self) -> impl Iterator<Item = DeckEvent> + '_ {
        std::iter::from_fn(|| self.0.try_pop())
    }
}

/// Producer for interleaved stereo mix samples and their drop count.
#[non_exhaustive]
pub struct MixTapWriter {
    pub(crate) drops: Arc<AtomicU64>,
    pub(crate) samples: HeapProd<f32>,
}

impl MixTapWriter {
    #[must_use]
    pub fn new(samples: HeapProd<f32>, drops: Arc<AtomicU64>) -> Self {
        Self { drops, samples }
    }
}

impl From<MixTapWriter> for (HeapProd<f32>, Arc<AtomicU64>) {
    fn from(writer: MixTapWriter) -> Self {
        (writer.samples, writer.drops)
    }
}

impl LiveOutput for MixTapWriter {
    fn reconfigure(&mut self, _spec: AudioSpec) {}

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        let (_, dropped) = push_stereo_interleaved(&mut self.samples, frames, left, right);
        if dropped > 0 {
            self.drops.fetch_add(
                u64::try_from(dropped).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
    }
}
