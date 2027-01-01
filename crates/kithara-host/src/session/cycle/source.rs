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
mod tests {
    use std::{num::NonZeroU32, ops::Range};

    use firewheel::node::{ProcInfo, ProcStore};
    use kithara_command::{ScopedConfig, scoped_channel};
    use kithara_render::{bridge::DeckProtocol, rt::DeckSource};
    use kithara_signal::{SessionEpoch, SessionFrame};
    use kithara_test_utils::kithara;
    use kithara_warp::{BeatGridId, RenderContext};

    use super::SequencedSource;
    use crate::{
        CycleBlock, EventBatch, EventSink, EventSource, ReleaseScope,
        rt::spans::test_helpers::proc_info_at,
        session::{
            cycle::CycleRuntime,
            queue::HostProtocol,
            transport::{SessionGridGeneration, TransportState},
        },
    };

    struct Source;

    impl EventSource for Source {
        type Event = u8;

        fn events<'block>(&self, _block: &CycleBlock<'block>) -> EventBatch<'block, u8> {
            EventBatch::empty()
        }
    }

    #[derive(Default)]
    struct Instrument {
        order: Vec<u8>,
        rate: Option<NonZeroU32>,
        released: Option<SessionFrame>,
    }

    impl EventSink<u8> for Instrument {
        fn handle_batch(&mut self, batch: EventBatch<'_, u8>) {
            assert_eq!(self.order.last(), Some(&1));
            assert!(batch.scheduled.is_empty() && batch.releases.is_empty());
            self.order.push(2);
        }

        fn release_revisions(&mut self, _releases: &[ReleaseScope]) {
            panic!("the batch owns its releases");
        }
    }

    impl DeckSource for Instrument {
        fn stage_block(&mut self, _store: &ProcStore, _info: &ProcInfo) {
            self.order.push(1);
        }

        fn release_notes(&mut self, at: SessionFrame) {
            self.released = Some(at);
        }

        fn render_stereo(
            &mut self,
            [left, right]: [&mut [f32]; 2],
            range: Range<usize>,
            context: Option<&RenderContext<'_>>,
            bypass: Option<[&mut [f32]; 2]>,
        ) -> bool {
            assert!(context.is_none());
            left[range.clone()].fill(0.5);
            right[range.clone()].fill(-0.5);
            if let Some([left, right]) = bypass {
                left[range.clone()].fill(0.25);
                right[range].fill(-0.25);
            }
            true
        }

        fn set_sample_rate(&mut self, rate: NonZeroU32) {
            self.rate = Some(rate);
        }
    }

    #[kithara::test]
    fn generic_source_stages_and_forwards_rendering() {
        let mut source = SequencedSource::new(Source, Instrument::default());
        let info = proc_info_at(0);
        let mut store = ProcStore::with_capacity(1);
        source.stage_block(&store, &info);
        assert_eq!(source.instrument.order, [1]);
        let (_sender, inbox) =
            scoped_channel::<HostProtocol, DeckProtocol>(ScopedConfig::builder().build());
        let mut cycles = CycleRuntime::new(None, 1);
        cycles.block = Some((
            SessionEpoch::new(0),
            SessionFrame::new(0)..SessionFrame::new(480),
        ));
        let id = BeatGridId::allocate().expect("fixture grid identity");
        assert!(
            store
                .insert(TransportState::new(
                    inbox,
                    SessionGridGeneration::new(id),
                    cycles
                ))
                .is_ok()
        );
        source.stage_block(&store, &info);
        assert_eq!(source.instrument.order, [1, 1, 2]);
        source.stage_block(&store, &proc_info_at(480));
        assert_eq!(source.instrument.order, [1, 1, 2, 1]);
        let (mut left, mut right, mut dry_left, mut dry_right) =
            ([0.0; 7], [0.0; 7], [0.0; 7], [0.0; 7]);
        assert!(source.render_stereo(
            [&mut left, &mut right],
            1..6,
            None,
            Some([&mut dry_left, &mut dry_right])
        ));
        assert_eq!(left, [0.0, 0.5, 0.5, 0.5, 0.5, 0.5, 0.0]);
        assert_eq!(right, left.map(|sample| -sample));
        assert_eq!(dry_left, left.map(|sample| sample * 0.5));
        assert_eq!(dry_right, right.map(|sample| sample * 0.5));
        source.set_sample_rate(NonZeroU32::MIN);
        source.release_notes(SessionFrame::new(12));
        assert_eq!(source.instrument.rate, Some(NonZeroU32::MIN));
        assert_eq!(source.instrument.released, Some(SessionFrame::new(12)));
    }
}
