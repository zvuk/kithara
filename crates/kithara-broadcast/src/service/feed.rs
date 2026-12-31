use kithara_bufpool::{RingProd, SampleBuffer};
use kithara_output::{LiveIntakeControl, LiveProducer, LiveSender};
use kithara_pcm_intake::{MarkerWriter, STEREO_CHANNELS, push_stereo_interleaved};
use kithara_platform::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use kithara_signal::AudioSpec;
use kithara_worker::Wake;

#[derive(Default)]
pub(super) struct Control {
    pub(super) capacity_overflowed: AtomicBool,
    pub(super) segments: AtomicU64,
    pub(super) intake: LiveIntakeControl,
    dropped: AtomicU64,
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
    type Markers = MarkerWriter;
    type Pcm = RingProd<SampleBuffer>;

    fn defer(&self) {
        self.wake.defer();
    }

    fn intake(&self) -> &LiveIntakeControl {
        &self.control.intake
    }

    fn queue(markers: &mut Self::Markers, frame: u64, spec: AudioSpec) -> bool {
        markers.try_format(frame, spec).is_ok()
    }

    fn send(
        &self,
        pcm: &mut Self::Pcm,
        markers: &mut Self::Markers,
        frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize {
        let (pushed, dropped) = push_stereo_interleaved(pcm, frames, left, right);
        let accepted = pushed / STEREO_CHANNELS;
        let end = u64::try_from(accepted)
            .ok()
            .and_then(|n| frame.checked_add(n));
        if end.is_none_or(|at| dropped > 0 && markers.try_split(at).is_err()) {
            self.control
                .capacity_overflowed
                .store(true, Ordering::Release);
            self.control.intake.finish();
        }
        if dropped > 0 {
            let count = u64::try_from(dropped).unwrap_or(u64::MAX);
            let total = self.control.dropped.load(Ordering::Relaxed);
            self.control
                .dropped
                .store(total.saturating_add(count), Ordering::Release);
        }
        accepted
    }
}
