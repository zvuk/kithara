use std::{num::NonZeroU32, ops::Range};

use firewheel::node::{ProcInfo, ProcStore};
use kithara_render::rt::DeckSource;
use kithara_signal::SessionFrame;
use kithara_warp::RenderContext;

use super::{EventSink, EventSource, open_cycle_block};

/// One event source and its prepared instrument.
#[non_exhaustive]
pub struct SequencedSource<Seq, Inst> {
    seq: Seq,
    instrument: Inst,
}

impl<Seq, Inst> SequencedSource<Seq, Inst> {
    /// Composes block events with the instrument's render loop.
    #[must_use]
    pub const fn new(seq: Seq, instrument: Inst) -> Self {
        Self { seq, instrument }
    }
}

impl<Seq, Inst> DeckSource for SequencedSource<Seq, Inst>
where
    Seq: EventSource + Send,
    Inst: EventSink<Seq::Event> + DeckSource,
{
    fn stage_block(&mut self, store: &ProcStore, info: &ProcInfo) {
        self.instrument.stage_block(store, info);
        if let Some(block) = open_cycle_block(store, info) {
            self.instrument.handle_batch(self.seq.events(&block));
        }
    }

    delegate::delegate! {
        to self.instrument {
            fn release_notes(&mut self, at: SessionFrame);
            fn render_stereo(&mut self, bus: [&mut [f32]; 2], range: Range<usize>, context: Option<&RenderContext<'_>>, bypass: Option<[&mut [f32]; 2]>) -> bool;
            fn set_sample_rate(&mut self, rate: NonZeroU32);
        }
    }
}

#[cfg(test)]
mod tests;
