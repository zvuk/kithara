#[path = "../tests/fixtures/voices.rs"]
mod voices;

use std::{convert::identity, f32::consts::TAU, hint::black_box, num::NonZeroUsize};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kithara_command::When;
use kithara_dsp as dsp;
use kithara_platform::{
    sync::Arc,
    time::{Duration, Instant},
};
use kithara_render as render;
use kithara_sampler::{
    Clip, Command, Control, DfdSlice, Direction, SampleBacking, Sampler, SamplerConfig, SlotId,
    Start, sampler,
};
use kithara_signal::{self as signal, PlanarBuffer, SessionFrame};
use voices::{FRAMES, HEAD, modulated, output, pcm, receiver};

type Trigger = fn(Start) -> Start;

fn prepare(
    trigger: Trigger,
    backing: &SampleBacking,
    voices: usize,
    tail: &[f32],
) -> (Control, Sampler) {
    let count = NonZeroUsize::new(voices).expect("positive voices");
    let cfg = SamplerConfig::builder().voices(count).dfd_streams(voices);
    let (mut control, engine) = sampler(cfg.build());
    let slot = SlotId(0);
    let bind = Command::Bind {
        slot,
        backing: Some(backing.clone()),
    };
    let mut commands = vec![bind];
    for _ in 0..voices {
        let voice = control.voice().expect("generation");
        commands.push(Command::Start(trigger(Start::new(voice, slot))));
        if matches!(backing, SampleBacking::Dfd(_)) {
            let tail = Some(receiver(tail).1);
            commands.push(Command::AttachTail { voice, tail });
        }
    }
    let origin = output(SessionFrame::new(0), 0);
    control
        .submit(&origin, When::Next, commands)
        .expect("start");
    (control, engine)
}

fn resident(buffer: PlanarBuffer) -> SampleBacking {
    let clip = Clip::try_new(Arc::new(buffer)).expect("clip");
    clip.slice(0..FRAMES).expect("whole").into()
}

fn bench_sampler_voices(c: &mut Criterion) {
    let mut source = pcm(FRAMES);
    for (channel, phase) in [(0, 0.0_f32), (1, 0.37)] {
        let mut t = phase;
        for sample in source.channel_mut(channel).expect("stereo") {
            *sample = (TAU * 220.0 * t).sin() * 0.42 + (TAU * 330.0 * t).sin() * 0.31;
            t += 1.0 / 48_000.0;
        }
    }
    let mut head = pcm(HEAD);
    let (left, right) = source.as_samples().split_at(FRAMES);
    let tail: Vec<_> = left
        .iter()
        .zip(right)
        .skip(HEAD)
        .flat_map(|(&l, &r)| [l, r])
        .collect();
    head.channel_mut(0)
        .expect("left")
        .copy_from_slice(&left[..HEAD]);
    head.channel_mut(1)
        .expect("right")
        .copy_from_slice(&right[..HEAD]);
    let head = Clip::try_new(Arc::new(head)).expect("head");
    let streamed = DfdSlice::try_new(head, 0, FRAMES, None)
        .expect("stream")
        .into();
    let dry = resident(source);
    let mut baked = pcm(FRAMES);
    let (l, r) = baked.as_samples_mut().split_at_mut(FRAMES);
    let (_control, mut dsp) = prepare(modulated, &dry, 1, &[]);
    dsp.render(&output(SessionFrame::new(0), FRAMES), &mut [l, r])
        .expect("bake");
    assert!(baked.as_samples().iter().any(|&s| s != 0.0));
    let baked = resident(baked);

    let warm = output(SessionFrame::new(0), 1);
    let mut group = c.benchmark_group("sampler_voices");
    let modes: [(&str, &SampleBacking, Trigger); 7] = [
        ("resident", &dry, identity),
        ("pitched", &dry, |s| s.with_rate(1.37)),
        ("looped", &dry, |s| s.with_span(16..96)),
        ("reversed", &dry, |s| s.with_direction(Direction::Reverse)),
        ("bare_baked", &baked, identity),
        ("dsp_full", &dry, modulated),
        ("dfd_handoff", &streamed, identity),
    ];
    for (name, backing, trigger) in modes {
        for voices in [1, 8, 16, 32, 64] {
            for frames in [128, 256, 512] {
                let id = BenchmarkId::new(format!("{name}/{voices}v"), frames);
                let work = u64::try_from(voices * frames).expect("work");
                group.throughput(Throughput::Elements(work));
                let block = output(SessionFrame::new(1), frames);
                let mut out = pcm(frames);
                let (l, r) = out.as_samples_mut().split_at_mut(frames);
                group.bench_function(id, |b| {
                    b.iter_custom(|iters| {
                        let mut elapsed = Duration::ZERO;
                        for _ in 0..iters {
                            let (_control, mut engine) = prepare(trigger, backing, voices, &tail);
                            let mut planes = [&mut *l, &mut *r];
                            engine.render(&warm, &mut planes).expect("start");
                            let start = Instant::now();
                            let report = engine.render(&block, &mut planes).expect("mix");
                            elapsed += start.elapsed();
                            black_box(planes);
                            assert_eq!(report.active_voices(), voices);
                            assert_eq!(report.tail_underruns(), 0);
                            assert_eq!(report.tail_failures(), 0);
                        }
                        elapsed
                    });
                });
            }
        }
    }
}

criterion_group!(benches, bench_sampler_voices);
criterion_main!(benches);
