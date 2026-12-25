use std::num::NonZeroU32;

use kithara_dsp::filter::Response;
use kithara_sampler::{
    Adsr, DfdTail, Lfo, LfoWave, ModRoute, ModSource, ModTarget, Start, VoiceFilter,
};
use kithara_test_utils::{bufpool::pools, kithara_platform::time::Duration};

use super::{
    render::{
        PcmPacket,
        mock::{PacketRing, chunk},
    },
    signal::{
        AudioSpec, FrameCount, OutputContext, PlanarBuffer, SegmentId, SessionEpoch, SessionFrame,
    },
};

const RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("positive rate");
pub(super) const HEAD: usize = 64;
pub(super) const FRAMES: usize = 1024;

pub(super) fn output(at: SessionFrame, frames: usize) -> OutputContext {
    let span = at..at + FrameCount::new(frames);
    OutputContext::new(span, RATE, SessionEpoch::new(0), None).expect("block")
}

pub(super) fn pcm(frames: usize) -> PlanarBuffer {
    PlanarBuffer::new(&pools(), AudioSpec::stereo(RATE), FrameCount::new(frames)).expect("pcm")
}

pub(super) fn modulated(start: Start) -> Start {
    let ms = Duration::from_millis;
    let adsr = Adsr::builder()
        .attack(ms(2))
        .decay(ms(2))
        .sustain(0.6)
        .release(ms(4))
        .build();
    start
        .with_adsr(adsr)
        .with_filter(VoiceFilter::svf(Response::LowPass, 1800.0, 0.8))
        .with_lfo(Lfo::new(LfoWave::Sine, 6.0))
        .with_routes(vec![
            ModRoute::new(ModSource::Lfo, ModTarget::PitchOctaves, 0.05),
            ModRoute::new(ModSource::Lfo, ModTarget::FilterCutoffOctaves, 0.25),
        ])
}

pub(super) fn receiver(samples: &[f32]) -> (PacketRing, DfdTail) {
    let spec = AudioSpec::stereo(RATE);
    let duration = spec
        .duration_for(u64::try_from(FRAMES).expect("frames"))
        .expect("duration");
    let mut ring = PacketRing::new(spec, duration, 2);
    let frame = u64::try_from(HEAD).expect("head offset");
    let packet = chunk(spec, SegmentId::FIRST, 0, frame, samples);
    ring.push(PcmPacket::Chunk(Box::new(packet)));
    let tail = DfdTail::new(ring.receiver.take().expect("ready receiver"), HEAD);
    (ring, tail)
}
