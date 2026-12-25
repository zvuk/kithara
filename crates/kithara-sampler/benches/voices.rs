use std::{
    f32::consts::TAU,
    hint::black_box,
    num::{NonZeroU32, NonZeroUsize},
};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kithara_command::When;
use kithara_dsp::filter::Response;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_sampler::{
    Adsr, Clip, Command, Control, DfdSlice, Direction, Lfo, LfoWave, ModRoute, ModSource,
    ModTarget, Sampler, SamplerConfig, SlotId, Start, VoiceFilter, sampler,
};
use kithara_signal::{
    AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame,
};
use kithara_test_utils::bufpool::pools;

mod consts {
    use kithara_sampler::Direction;

    pub(super) const RATE: u32 = 48_000;
    pub(super) const CLIP_FRAMES: usize = 96_000;
    pub(super) const MAX_BLOCK: usize = 512;
    pub(super) const VOICE_COUNTS: &[usize] = &[1, 8, 16, 32, 64];
    pub(super) const BLOCKS: &[usize] = &[128, 256, 512];
    pub(super) type Mode = (&'static str, f64, Direction, bool, bool, bool);
    pub(super) const MODES: &[Mode] = &[
        ("resident", 1.0, Direction::Forward, false, false, false),
        ("pitched", 1.37, Direction::Forward, false, false, false),
        ("looped", 1.0, Direction::Forward, true, false, false),
        ("reversed", 1.0, Direction::Reverse, false, false, false),
        ("bare_baked", 1.0, Direction::Forward, false, false, false),
        ("dsp_full", 1.0, Direction::Forward, false, true, false),
        ("dfd_head", 1.0, Direction::Forward, false, false, true),
    ];
}

fn output(start: i64, frames: usize) -> OutputContext {
    let end = start + i64::try_from(frames).expect("invariant: block");
    let rate = NonZeroU32::new(consts::RATE).expect("invariant: rate");
    let span = SessionFrame::new(start)..SessionFrame::new(end);
    OutputContext::new(span, rate, SessionEpoch::new(0), None).expect("invariant: range")
}

fn start_voices(clip: &Clip, voices: usize, mode: consts::Mode) -> (Control, Sampler) {
    let (_, rate, direction, middle, dsp, dfd) = mode;
    let n = |v| NonZeroUsize::new(v).expect("invariant: non-zero");
    let cfg = SamplerConfig::builder().voices(n(voices)).slots(n(1));
    let (mut control, sampler) = sampler(cfg.commands(n(2)).horizon(n(48_000)).build());
    let (applied, frames, slot) = (output(0, 0), consts::CLIP_FRAMES, SlotId(0));
    let backing = Some(if dfd {
        DfdSlice::try_new(clip.clone(), 0, frames, None)
            .expect("invariant: dfd")
            .into()
    } else {
        clip.slice(0..frames).expect("invariant: slice").into()
    });
    control
        .submit(&applied, When::Next, vec![Command::Bind { slot, backing }])
        .expect("invariant: bind");
    let span = if middle {
        frames / 4..frames * 3 / 4
    } else {
        0..frames
    };
    let ms = Duration::from_millis;
    let adsr = Adsr::builder()
        .attack(ms(2))
        .decay(ms(2))
        .sustain(0.6)
        .release(ms(4))
        .build();
    let filter = VoiceFilter::svf(Response::LowPass, 1800.0, 0.8);
    let lfo = Lfo::new(LfoWave::Sine, 6.0);
    let routes = vec![
        ModRoute::new(ModSource::Lfo, ModTarget::PitchOctaves, 0.05),
        ModRoute::new(ModSource::Lfo, ModTarget::FilterCutoffOctaves, 0.25),
    ];
    let starts = (0..voices)
        .map(|_| {
            let mut s = Start::new(control.voice(), slot)
                .with_direction(direction)
                .with_rate(rate)
                .with_span(span.clone());
            if dsp {
                s = s
                    .with_adsr(adsr)
                    .with_filter(filter)
                    .with_lfo(lfo)
                    .with_routes(routes.clone());
            }
            Command::Start(s)
        })
        .collect();
    control
        .submit(&applied, When::Next, starts)
        .expect("invariant: starts");
    (control, sampler)
}

fn bench_sampler_voices(c: &mut Criterion) {
    let rate = NonZeroU32::new(consts::RATE).expect("invariant: rate");
    let mut pcm = PlanarBuffer::new(
        &pools(),
        AudioSpec::stereo(rate),
        FrameCount::new(consts::CLIP_FRAMES),
    )
    .expect("invariant: pool");
    for (ch, phase) in [(0, 0.0_f32), (1, 0.37)] {
        let mut t = phase;
        for s in pcm.channel_mut(ch).expect("invariant: stereo") {
            *s = (TAU * 220.0 * t).sin() * 0.42 + (TAU * 330.0 * t).sin() * 0.31;
            t += 1.0 / 48_000.0;
        }
    }
    let clip = Clip::try_new(Arc::new(pcm)).expect("invariant: clip");
    let (mut left, mut right) = (
        vec![0.0_f32; consts::MAX_BLOCK],
        vec![0.0_f32; consts::MAX_BLOCK],
    );
    let mut group = c.benchmark_group("sampler_voices");
    for &mode in consts::MODES {
        for &voices in consts::VOICE_COUNTS {
            for &frames in consts::BLOCKS {
                let (_ctl, mut sampler) = start_voices(&clip, voices, mode);
                sampler
                    .render(
                        &output(0, frames),
                        &mut [&mut left[..frames], &mut right[..frames]],
                    )
                    .expect("invariant: warm");
                let mut cursor = i64::try_from(frames).expect("invariant: block");
                group.throughput(Throughput::Elements(
                    u64::try_from(voices * frames).expect("invariant: elements"),
                ));
                let id = BenchmarkId::new(format!("{}/{voices}v", mode.0), frames);
                group.bench_with_input(id, &frames, |b, &n| {
                    b.iter(|| {
                        sampler
                            .render(&output(cursor, n), &mut [&mut left[..n], &mut right[..n]])
                            .expect("invariant: render");
                        cursor += i64::try_from(n).expect("invariant: block");
                        black_box((left.as_slice(), right.as_slice()));
                    });
                });
            }
        }
    }
    group.finish();
}

criterion_group!(benches, bench_sampler_voices);
criterion_main!(benches);
