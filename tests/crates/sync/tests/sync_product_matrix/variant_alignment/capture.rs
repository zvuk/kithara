use std::num::NonZeroU32;

use kithara::{
    bufpool::PoolRegion,
    effects::{DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot},
    output::LiveOutput,
    platform::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    play::MixTapWriter,
};
use kithara_integration_tests::{bufpool_ext::TestPools, offline::host::FxSlot as SessionFxSlot};
use ringbuf::{
    HeapCons, HeapRb,
    traits::{Consumer, Split},
};

/// Bounded stereo capture probe fed by one deck's pre-effect capture slot.
pub(super) struct DeckProbe {
    drops: Arc<AtomicU64>,
    pcm: HeapCons<f32>,
}

impl DeckProbe {
    pub(super) fn channel(capacity: usize) -> (MixTapWriter, Self) {
        let (pcm_tx, pcm_rx) = HeapRb::<f32>::new(capacity).split();
        let drops = Arc::new(AtomicU64::new(0));
        (
            MixTapWriter::new(pcm_tx, Arc::clone(&drops)),
            Self { drops, pcm: pcm_rx },
        )
    }

    pub(super) fn drain(&mut self) -> Vec<f32> {
        self.pcm.pop_iter().collect()
    }

    pub(super) fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }
}

struct PassthroughCapture {
    input: MixTapWriter,
}

impl DeckEffect for PassthroughCapture {
    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        let frames = input[0]
            .len()
            .min(input[1].len())
            .min(wet[0].len())
            .min(wet[1].len());
        self.input
            .write_stereo(frames, &input[0][..frames], &input[1][..frames]);
        let [left, right] = wet;
        left[..frames].copy_from_slice(&input[0][..frames]);
        right[..frames].copy_from_slice(&input[1][..frames]);
    }

    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn reset(&mut self) {}

    fn set(&mut self, _change: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _sample_rate: NonZeroU32) {}
}

struct CaptureSlot {
    capacity: usize,
    sender: mpsc::Sender<DeckProbe>,
}

impl FxSlot<TestPools> for CaptureSlot {
    fn prepare(
        &self,
        _rate: NonZeroU32,
        _max_rate: NonZeroU32,
        _pools: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        let (input, probe) = DeckProbe::channel(self.capacity);
        self.sender
            .send(probe)
            .expect("capture receiver stays live while the session prepares");
        Ok(Box::new(PassthroughCapture { input }))
    }
}

/// Builds a passthrough deck slot that records pre-effect stereo PCM.
pub(super) fn capture_slot(
    capacity_samples: usize,
    sender: mpsc::Sender<DeckProbe>,
) -> SessionFxSlot {
    Arc::new(CaptureSlot {
        capacity: capacity_samples,
        sender,
    })
}
