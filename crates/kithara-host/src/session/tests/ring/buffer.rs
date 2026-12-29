use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};

use crate::consts;

pub(crate) struct MasterRing;

impl MasterRing {
    #[must_use]
    pub(crate) fn open(block_frames: u32, capacity_blocks: usize) -> (RingWriter, RingReader) {
        assert!(block_frames > 0, "invariant: ring block size is non-zero");
        assert!(capacity_blocks > 0, "invariant: ring capacity is non-zero");
        let block_samples = (block_frames as usize)
            .checked_mul(consts::STEREO_CHANNELS)
            .unwrap_or_else(|| panic!("invariant: ring block sample count fits usize"));
        let capacity_samples = block_samples
            .checked_mul(capacity_blocks)
            .unwrap_or_else(|| panic!("invariant: ring capacity fits usize"));
        let (producer, consumer) = HeapRb::<f32>::new(capacity_samples).split();
        (
            RingWriter {
                block_frames,
                block_samples,
                producer,
                staging: vec![0.0; block_samples],
            },
            RingReader { consumer },
        )
    }
}

pub(crate) struct RingWriter {
    producer: HeapProd<f32>,
    staging: Vec<f32>,
    block_frames: u32,
    block_samples: usize,
}

impl RingWriter {
    pub(crate) fn reserve(&mut self, block_frames: u32) -> Option<ReservedBlock<'_>> {
        assert_eq!(
            block_frames, self.block_frames,
            "invariant: master ring accepts only its configured block size"
        );
        self.reserve_frames(block_frames as usize)
    }

    pub(crate) fn reserve_frames(&mut self, frames: usize) -> Option<ReservedBlock<'_>> {
        let samples = frames.checked_mul(consts::STEREO_CHANNELS)?;
        if frames == 0 || samples > self.staging.len() || self.producer.vacant_len() < samples {
            return None;
        }
        self.staging[..samples].fill(0.0);
        Some(ReservedBlock {
            writer: self,
            samples,
        })
    }

    delegate::delegate! {
        to self {
            #[field(block_frames)]
            pub(crate) const fn block_frames(&self) -> u32;
        }
    }
}

pub(crate) struct ReservedBlock<'writer> {
    writer: &'writer mut RingWriter,
    samples: usize,
}

impl ReservedBlock<'_> {
    pub(crate) fn as_mut_slice(&mut self) -> &mut [f32] {
        &mut self.writer.staging[..self.samples]
    }

    pub(crate) fn commit(self) {
        let Self { writer, samples } = self;
        let written = writer.producer.push_slice(&writer.staging[..samples]);
        assert_eq!(
            written, samples,
            "invariant: a reserved master-ring block commits in full"
        );
    }
}

pub(crate) struct RingReader {
    consumer: HeapCons<f32>,
}

impl RingReader {
    #[must_use]
    pub(crate) fn drain(&mut self, frames: usize) -> Vec<f32> {
        let requested = frames
            .checked_mul(consts::STEREO_CHANNELS)
            .unwrap_or_else(|| panic!("invariant: drain sample count fits usize"));
        let mut samples = vec![0.0; requested.min(self.consumer.occupied_len())];
        let drained = self.consumer.pop_slice(&mut samples);
        samples.truncate(drained);
        samples
    }
}
