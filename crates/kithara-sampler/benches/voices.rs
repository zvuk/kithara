#[path = "../tests/fixtures/voices.rs"]
mod voices;

use std::{
    convert::identity, f32::consts::TAU, hint::black_box, mem::size_of_val, num::NonZeroUsize,
};

use criterion::{
    BenchmarkId, Criterion, Throughput, criterion_group, criterion_main, measurement::WallTime,
};
use kithara_audio_cache::{AudioCache, AudioCacheConfig, TrackScope};
use kithara_bufpool::PoolConfig;
use kithara_dsp as dsp;
use kithara_dsp::filter::Response;
use kithara_platform::{
    CancelScope,
    sync::Arc,
    time::{Duration, Instant},
};
use kithara_render::{self as render, mock::PacketRing};
use kithara_sampler::{
    Adsr, Clip, Command, DfdSlice, Direction, Lfo, LfoWave, ModRoute, ModSource, ModTarget,
    SampleBacking, Sampler, SamplerConfig, SamplerControl, SamplerRender, SlotId, Start,
    VoiceFilter, ZeroRateMode,
};
use kithara_signal::{self as signal, PlanarBuffer, SessionFrame};
use kithara_test_utils::bufpool::{Pools, pools, pools_with};
use voices::{FRAMES, HEAD, modulated, output, pcm, receiver};

type Trigger = fn(Start) -> Start;

fn prepare(
    trigger: Trigger,
    backing: &SampleBacking,
    voices: usize,
    drones: usize,
    tail: &[f32],
    pools: &Pools,
) -> (SamplerControl, SamplerRender, Vec<PacketRing>) {
    let count = NonZeroUsize::new(voices).expect("positive voices");
    let cfg = SamplerConfig::builder()
        .voices(count)
        .dfd_streams(voices)
        .initial_slots(vec![Some(backing.clone().into())]);
    let (mut control, engine) = Sampler::with_drones(cfg.build(), drones, pools)
        .expect("sampler setup")
        .split();
    let slot = SlotId(0);
    let mut commands = control.batch();
    let mut rings = Vec::new();
    for _ in 0..voices {
        let voice = commands
            .start(trigger(Start::new(slot)))
            .expect("generation");
        if matches!(backing, SampleBacking::Dfd(_)) {
            let (ring, tail) = receiver(tail);
            rings.push(ring);
            commands
                .push(Command::AttachTail {
                    voice,
                    tail: Some(tail),
                })
                .expect("attach");
        }
    }
    commands.submit_next().expect("start");
    (control, engine, rings)
}

fn resident(buffer: PlanarBuffer) -> SampleBacking {
    let clip = Clip::try_new(Arc::new(buffer)).expect("clip");
    clip.slice(0..FRAMES).expect("whole").into()
}

fn adsr_only(start: Start) -> Start {
    let ms = Duration::from_millis;
    start.with_adsr(
        Adsr::builder()
            .attack(ms(2))
            .decay(ms(2))
            .sustain(0.6)
            .release(ms(4))
            .build(),
    )
}

fn filter_only(start: Start) -> Start {
    start.with_filter(VoiceFilter::svf(Response::LowPass, 1800.0, 0.8))
}

fn lfo_only(start: Start) -> Start {
    start
        .with_lfo(Lfo::new(LfoWave::Sine, 6.0))
        .with_routes(vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.25)])
}

fn drone_pad(start: Start) -> Start {
    start.with_rate(0.0).with_zero_rate(ZeroRateMode::DronePad)
}

fn render_clip(trigger: Trigger, backing: &SampleBacking, tail: &[f32], pools: &Pools) -> Vec<f32> {
    let (_control, mut engine, _rings) = prepare(trigger, backing, 1, 0, tail, pools);
    let mut out = pcm(FRAMES);
    let (left, right) = out.as_samples_mut().split_at_mut(FRAMES);
    engine
        .render(&output(SessionFrame::new(0), FRAMES), &mut [left, right])
        .expect("compare");
    out.as_samples().to_vec()
}

fn baked_slot(dry: &SampleBacking, region: &Pools) -> SampleBacking {
    let source = render_clip(modulated, dry, &[], region);
    assert!(source.iter().any(|&sample| sample != 0.0));
    let scope = CancelScope::new(None);
    let config = AudioCacheConfig::new(size_of_val(source.as_slice()), 256);
    let mut cache = AudioCache::try_new::<f32>(config, pools(), &scope.token()).expect("cache");
    let key = cache
        .key(TrackScope::new(1), dry.spec())
        .expect("stereo key");
    let audio = cache
        .materialize(&key, FRAMES, &mut |frame: usize, channel: usize| {
            Ok(source[channel * FRAMES + frame])
        })
        .expect("baked pages");
    let mut slot = pcm(FRAMES);
    for channel in 0..2 {
        let plane = slot.channel_mut(channel).expect("stereo");
        let read = audio
            .reader()
            .read_rt(channel, 0, plane)
            .expect("page read");
        assert_eq!(read.frames, FRAMES);
        assert!(read.miss.is_none());
    }
    let backing = resident(slot);
    assert_eq!(render_clip(identity, &backing, &[], region), source);
    backing
}

fn drone_pools() -> Pools {
    let bytes = PoolConfig::builder().max_buffers(128).build();
    let samples = PoolConfig::builder().max_buffers(8192).build();
    pools_with(256 * 1024 * 1024, bytes, samples)
}

struct BenchCase<'input> {
    name: &'input str,
    backing: &'input SampleBacking,
    trigger: Trigger,
    voices: usize,
    frames: usize,
    drones: usize,
    warm_frames: usize,
    tail: &'input [f32],
    pools: &'input Pools,
}

fn bench_mode(group: &mut criterion::BenchmarkGroup<'_, WallTime>, case: &BenchCase<'_>) {
    let BenchCase {
        name,
        backing,
        trigger,
        voices,
        frames,
        drones,
        warm_frames,
        tail,
        pools,
    } = *case;
    let id = BenchmarkId::new(format!("{name}/{voices}v"), frames);
    let work = u64::try_from(voices * frames).expect("work");
    group.throughput(Throughput::Elements(work));
    let warm_at = i64::try_from(warm_frames).expect("warm");
    let warm = output(SessionFrame::new(0), warm_frames);
    let block = output(SessionFrame::new(warm_at), frames);
    let span = frames.max(warm_frames);
    let mut out = pcm(span);
    group.bench_function(id, |b| {
        b.iter_custom(|iters| {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iters {
                let (_control, mut engine, _rings) =
                    prepare(trigger, backing, voices, drones, tail, pools);
                let (left, right) = out.as_samples_mut().split_at_mut(span);
                let mut planes = [&mut left[..warm_frames], &mut right[..warm_frames]];
                engine.render(&warm, &mut planes).expect("start");
                let (left, right) = out.as_samples_mut().split_at_mut(span);
                let mut planes = [&mut left[..frames], &mut right[..frames]];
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
    let region = pools();
    let baked = baked_slot(&dry, &region);
    assert_eq!(
        render_clip(identity, &dry, &[], &region),
        render_clip(identity, &streamed, &tail, &region)
    );

    let mut group = c.benchmark_group("sampler_voices");
    let modes: [(&str, &SampleBacking, Trigger); 10] = [
        ("resident", &dry, identity),
        ("pitched", &dry, |s| s.with_rate(1.37)),
        ("looped", &dry, |s| s.with_loop(16..96)),
        ("reversed", &dry, |s| s.with_direction(Direction::Reverse)),
        ("materialized_baked_slot", &baked, identity),
        ("dsp_full", &dry, modulated),
        ("adsr", &dry, adsr_only),
        ("filter", &dry, filter_only),
        ("lfo", &dry, lfo_only),
        ("dfd_handoff", &streamed, identity),
    ];
    for (name, backing, trigger) in modes {
        for voices in [1, 8, 16, 32, 64] {
            for frames in [128, 256, 512] {
                bench_mode(
                    &mut group,
                    &BenchCase {
                        name,
                        backing,
                        trigger,
                        voices,
                        frames,
                        drones: 0,
                        warm_frames: 1,
                        tail: &tail,
                        pools: &region,
                    },
                );
            }
        }
    }
    let spectral = drone_pools();
    for voices in [1, 8, 16, 32, 64] {
        for frames in [128, 256, 512] {
            bench_mode(
                &mut group,
                &BenchCase {
                    name: "spectral",
                    backing: &dry,
                    trigger: drone_pad,
                    voices,
                    frames,
                    drones: voices,
                    warm_frames: 256,
                    tail: &[],
                    pools: &spectral,
                },
            );
        }
    }
}

criterion_group!(benches, bench_sampler_voices);
criterion_main!(benches);
