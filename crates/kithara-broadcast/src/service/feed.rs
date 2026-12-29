use kithara_bufpool::{RingProd, SampleBuffer};
use kithara_output::{LiveProducer, LiveSender};
use kithara_pcm_intake::{
    FormatChange, LiveIntakeControl, ReconfigurePolicy, STEREO_CHANNELS, push_stereo_interleaved,
};
use kithara_platform::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use kithara_signal::AudioSpec;
use kithara_worker::Wake;
use ringbuf::HeapProd;

#[derive(Default)]
pub(super) struct Control {
    pub(super) intake: LiveIntakeControl,
    dropped: AtomicU64,
    pub(super) segments: AtomicU64,
}

impl Control {
    pub(super) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Acquire)
    }
}

/// Real-time broadcast endpoint. Pressure drops the unwritten stereo tail.
pub type BroadcastOutput = LiveSender<BroadcastFeed>;

/// Count missing samples without stopping the broadcast.
#[non_exhaustive]
pub struct BroadcastFeed {
    pub(super) control: Arc<Control>,
    pub(super) wake: Wake,
}

impl LiveProducer for BroadcastFeed {
    type Formats = HeapProd<FormatChange>;
    type Pcm = RingProd<SampleBuffer>;

    fn try_begin_write(&self, frames: usize) -> Option<impl Drop + '_> {
        self.control.intake.try_begin_write(frames)
    }

    fn try_begin_format(&self, current: AudioSpec, spec: AudioSpec) -> Option<impl Drop + '_> {
        let intake = &self.control.intake;
        intake.format_boundary(current, spec)?;
        intake.try_enter_write()
    }

    fn queue(&self, formats: &mut Self::Formats, frame: u64, spec: AudioSpec) -> bool {
        self.control.intake.reconfigure(
            formats,
            FormatChange { spec, frame },
            ReconfigurePolicy::Finish,
        )
    }

    fn send(
        &self,
        pcm: &mut Self::Pcm,
        _frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize {
        let (pushed, dropped) = push_stereo_interleaved(pcm, frames, left, right);
        if dropped > 0 {
            let count = u64::try_from(dropped).unwrap_or(u64::MAX);
            let total = self.control.dropped.load(Ordering::Relaxed);
            self.control
                .dropped
                .store(total.saturating_add(count), Ordering::Release);
        }
        pushed / STEREO_CHANNELS
    }

    fn finish(&self) {
        self.control.intake.finish();
        self.defer();
    }

    fn defer(&self) {
        self.wake.defer();
    }
}
