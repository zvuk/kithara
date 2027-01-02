#[path = "../tests/fixtures/voices.rs"]
mod voices;

use std::{
    convert::identity, f32::consts::TAU, hint::black_box, mem::size_of_val, num::NonZeroUsize,
};

use criterion::{BenchmarkId, Criterion, Throughput, measurement::WallTime};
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
    RenderReport, SampleBacking, Sampler, SamplerConfig, SamplerControl, SamplerRender, SlotId,
    Start, VoiceFilter, ZeroRateMode,
};
use kithara_signal::{self as signal, OutputContext, PlanarBuffer, SessionFrame};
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

impl BenchCase<'_> {
    fn start(
        &self,
        out: &mut PlanarBuffer,
        warm: &OutputContext,
    ) -> (SamplerControl, SamplerRender, Vec<PacketRing>) {
        let (control, mut engine, rings) = prepare(
            self.trigger,
            self.backing,
            self.voices,
            self.drones,
            self.tail,
            self.pools,
        );
        let span = self.frames.max(self.warm_frames);
        let (left, right) = out.as_samples_mut().split_at_mut(span);
        let mut planes = [
            &mut left[..self.warm_frames],
            &mut right[..self.warm_frames],
        ];
        engine.render(warm, &mut planes).expect("start");
        (control, engine, rings)
    }
}

fn check_mix(report: RenderReport, voices: usize) {
    assert_eq!(report.active_voices(), voices);
    assert_eq!(report.tail_underruns(), 0);
    assert_eq!(report.tail_failures(), 0);
}

fn bench_mode(group: &mut criterion::BenchmarkGroup<'_, WallTime>, case: &BenchCase<'_>) {
    let BenchCase {
        name,
        voices,
        frames,
        warm_frames,
        ..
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
                let (_control, mut engine, _rings) = case.start(&mut out, &warm);
                let (left, right) = out.as_samples_mut().split_at_mut(span);
                let mut planes = [&mut left[..frames], &mut right[..frames]];
                let start = Instant::now();
                let report = engine.render(&block, &mut planes).expect("mix");
                elapsed += start.elapsed();
                black_box(planes);
                check_mix(report, voices);
            }
            elapsed
        });
    });
}

fn for_each_case<F: FnMut(&BenchCase<'_>)>(mut visit: F) {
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
                visit(&BenchCase {
                    name,
                    backing,
                    trigger,
                    voices,
                    frames,
                    drones: 0,
                    warm_frames: 1,
                    tail: &tail,
                    pools: &region,
                });
            }
        }
    }
    let spectral = drone_pools();
    for voices in [1, 8, 16, 32, 64] {
        for frames in [128, 256, 512] {
            visit(&BenchCase {
                name: "spectral",
                backing: &dry,
                trigger: drone_pad,
                voices,
                frames,
                drones: voices,
                warm_frames: 256,
                tail: &[],
                pools: &spectral,
            });
        }
    }
}

struct Prepared {
    _control: SamplerControl,
    engine: SamplerRender,
    _rings: Vec<PacketRing>,
    voices: usize,
    frames: usize,
    span: usize,
    block: OutputContext,
    out: PlanarBuffer,
}

impl Prepared {
    fn new(name: &str, voices: usize, frames: usize) -> Self {
        let mut prepared = None;
        for_each_case(|case| {
            if (case.name, case.voices, case.frames) != (name, voices, frames) {
                return;
            }
            let span = frames.max(case.warm_frames);
            let mut out = pcm(span);
            let warm = output(SessionFrame::new(0), case.warm_frames);
            let warm_at = i64::try_from(case.warm_frames).expect("warm");
            let (control, engine, rings) = case.start(&mut out, &warm);
            prepared = Some(Self {
                _control: control,
                engine,
                _rings: rings,
                voices,
                frames,
                span,
                block: output(SessionFrame::new(warm_at), frames),
                out,
            });
        });
        prepared.expect("registered sampler case")
    }

    fn mix(mut self) -> (Self, RenderReport) {
        let (left, right) = self.out.as_samples_mut().split_at_mut(self.span);
        let mut planes = [&mut left[..self.frames], &mut right[..self.frames]];
        let report = self.engine.render(&self.block, &mut planes).expect("mix");
        black_box(planes);
        (self, report)
    }
}

fn check_probe((prepared, report): (Prepared, RenderReport)) {
    check_mix(report, prepared.voices);
    drop(prepared);
}

fn bench_sampler_voices(c: &mut Criterion) {
    let mut registered = PROBES.iter();
    let mut group = c.benchmark_group("sampler_voices");
    for_each_case(|case| {
        let id = registered.next().expect("registered sampler case");
        let name = case.name;
        let voices = case.voices;
        let frames = case.frames;
        assert_eq!(
            id.to_string(),
            format!("sampler_voices/{name}/{voices}v/{frames}")
        );
        bench_mode(&mut group, case);
    });
    assert!(registered.next().is_none());
    group.finish();
}

macro_rules! voice_setup {
    ($id:ident $run:ident, $mode:ident, $voices:tt) => {
        impl Prepared {
            fn $run() -> Self {
                let frames = $id.benchmark_name().parse().expect("frames");
                Self::new(stringify!($mode), $voices, frames)
            }
        }
    };
}

macro_rules! voice_matrix {
    ($($mode:ident {
        $($voices:tt =>
            $id128:ident $run128:ident,
            $id256:ident $run256:ident,
            $id512:ident $run512:ident;
        )+
    })+) => {
        $($(
            voice_setup!($id128 $run128, $mode, $voices);
            voice_setup!($id256 $run256, $mode, $voices);
            voice_setup!($id512 $run512, $mode, $voices);
        )+)+

        const PROBES: &[metabench::BenchmarkIdentity] = &[$($($id128, $id256, $id512,)+)+];

        metabench::main!(
            criterion = bench_sampler_voices,
            benchmarks = [$($($id128, $id256, $id512,)+)+],
            allocator = std::alloc::System,
        );
    };
}

voice_matrix! {
    resident {
        1 => RESIDENT_1_128 resident_1_128, RESIDENT_1_256 resident_1_256, RESIDENT_1_512 resident_1_512;
        8 => RESIDENT_8_128 resident_8_128, RESIDENT_8_256 resident_8_256, RESIDENT_8_512 resident_8_512;
        16 => RESIDENT_16_128 resident_16_128, RESIDENT_16_256 resident_16_256, RESIDENT_16_512 resident_16_512;
        32 => RESIDENT_32_128 resident_32_128, RESIDENT_32_256 resident_32_256, RESIDENT_32_512 resident_32_512;
        64 => RESIDENT_64_128 resident_64_128, RESIDENT_64_256 resident_64_256, RESIDENT_64_512 resident_64_512;
    }
    pitched {
        1 => PITCH_1_128 pitch_1_128, PITCH_1_256 pitch_1_256, PITCH_1_512 pitch_1_512;
        8 => PITCH_8_128 pitch_8_128, PITCH_8_256 pitch_8_256, PITCH_8_512 pitch_8_512;
        16 => PITCH_16_128 pitch_16_128, PITCH_16_256 pitch_16_256, PITCH_16_512 pitch_16_512;
        32 => PITCH_32_128 pitch_32_128, PITCH_32_256 pitch_32_256, PITCH_32_512 pitch_32_512;
        64 => PITCH_64_128 pitch_64_128, PITCH_64_256 pitch_64_256, PITCH_64_512 pitch_64_512;
    }
    looped {
        1 => LOOP_1_128 loop_1_128, LOOP_1_256 loop_1_256, LOOP_1_512 loop_1_512;
        8 => LOOP_8_128 loop_8_128, LOOP_8_256 loop_8_256, LOOP_8_512 loop_8_512;
        16 => LOOP_16_128 loop_16_128, LOOP_16_256 loop_16_256, LOOP_16_512 loop_16_512;
        32 => LOOP_32_128 loop_32_128, LOOP_32_256 loop_32_256, LOOP_32_512 loop_32_512;
        64 => LOOP_64_128 loop_64_128, LOOP_64_256 loop_64_256, LOOP_64_512 loop_64_512;
    }
    reversed {
        1 => REVERSE_1_128 reverse_1_128, REVERSE_1_256 reverse_1_256, REVERSE_1_512 reverse_1_512;
        8 => REVERSE_8_128 reverse_8_128, REVERSE_8_256 reverse_8_256, REVERSE_8_512 reverse_8_512;
        16 => REVERSE_16_128 reverse_16_128, REVERSE_16_256 reverse_16_256, REVERSE_16_512 reverse_16_512;
        32 => REVERSE_32_128 reverse_32_128, REVERSE_32_256 reverse_32_256, REVERSE_32_512 reverse_32_512;
        64 => REVERSE_64_128 reverse_64_128, REVERSE_64_256 reverse_64_256, REVERSE_64_512 reverse_64_512;
    }
    materialized_baked_slot {
        1 => BAKED_1_128 baked_1_128, BAKED_1_256 baked_1_256, BAKED_1_512 baked_1_512;
        8 => BAKED_8_128 baked_8_128, BAKED_8_256 baked_8_256, BAKED_8_512 baked_8_512;
        16 => BAKED_16_128 baked_16_128, BAKED_16_256 baked_16_256, BAKED_16_512 baked_16_512;
        32 => BAKED_32_128 baked_32_128, BAKED_32_256 baked_32_256, BAKED_32_512 baked_32_512;
        64 => BAKED_64_128 baked_64_128, BAKED_64_256 baked_64_256, BAKED_64_512 baked_64_512;
    }
    dsp_full {
        1 => DSP_1_128 dsp_1_128, DSP_1_256 dsp_1_256, DSP_1_512 dsp_1_512;
        8 => DSP_8_128 dsp_8_128, DSP_8_256 dsp_8_256, DSP_8_512 dsp_8_512;
        16 => DSP_16_128 dsp_16_128, DSP_16_256 dsp_16_256, DSP_16_512 dsp_16_512;
        32 => DSP_32_128 dsp_32_128, DSP_32_256 dsp_32_256, DSP_32_512 dsp_32_512;
        64 => DSP_64_128 dsp_64_128, DSP_64_256 dsp_64_256, DSP_64_512 dsp_64_512;
    }
    adsr {
        1 => ADSR_1_128 adsr_1_128, ADSR_1_256 adsr_1_256, ADSR_1_512 adsr_1_512;
        8 => ADSR_8_128 adsr_8_128, ADSR_8_256 adsr_8_256, ADSR_8_512 adsr_8_512;
        16 => ADSR_16_128 adsr_16_128, ADSR_16_256 adsr_16_256, ADSR_16_512 adsr_16_512;
        32 => ADSR_32_128 adsr_32_128, ADSR_32_256 adsr_32_256, ADSR_32_512 adsr_32_512;
        64 => ADSR_64_128 adsr_64_128, ADSR_64_256 adsr_64_256, ADSR_64_512 adsr_64_512;
    }
    filter {
        1 => FILTER_1_128 filter_1_128, FILTER_1_256 filter_1_256, FILTER_1_512 filter_1_512;
        8 => FILTER_8_128 filter_8_128, FILTER_8_256 filter_8_256, FILTER_8_512 filter_8_512;
        16 => FILTER_16_128 filter_16_128, FILTER_16_256 filter_16_256, FILTER_16_512 filter_16_512;
        32 => FILTER_32_128 filter_32_128, FILTER_32_256 filter_32_256, FILTER_32_512 filter_32_512;
        64 => FILTER_64_128 filter_64_128, FILTER_64_256 filter_64_256, FILTER_64_512 filter_64_512;
    }
    lfo {
        1 => LFO_1_128 lfo_1_128, LFO_1_256 lfo_1_256, LFO_1_512 lfo_1_512;
        8 => LFO_8_128 lfo_8_128, LFO_8_256 lfo_8_256, LFO_8_512 lfo_8_512;
        16 => LFO_16_128 lfo_16_128, LFO_16_256 lfo_16_256, LFO_16_512 lfo_16_512;
        32 => LFO_32_128 lfo_32_128, LFO_32_256 lfo_32_256, LFO_32_512 lfo_32_512;
        64 => LFO_64_128 lfo_64_128, LFO_64_256 lfo_64_256, LFO_64_512 lfo_64_512;
    }
    dfd_handoff {
        1 => DFD_1_128 dfd_1_128, DFD_1_256 dfd_1_256, DFD_1_512 dfd_1_512;
        8 => DFD_8_128 dfd_8_128, DFD_8_256 dfd_8_256, DFD_8_512 dfd_8_512;
        16 => DFD_16_128 dfd_16_128, DFD_16_256 dfd_16_256, DFD_16_512 dfd_16_512;
        32 => DFD_32_128 dfd_32_128, DFD_32_256 dfd_32_256, DFD_32_512 dfd_32_512;
        64 => DFD_64_128 dfd_64_128, DFD_64_256 dfd_64_256, DFD_64_512 dfd_64_512;
    }
    spectral {
        1 => SPECTRAL_1_128 spectral_1_128, SPECTRAL_1_256 spectral_1_256, SPECTRAL_1_512 spectral_1_512;
        8 => SPECTRAL_8_128 spectral_8_128, SPECTRAL_8_256 spectral_8_256, SPECTRAL_8_512 spectral_8_512;
        16 => SPECTRAL_16_128 spectral_16_128, SPECTRAL_16_256 spectral_16_256, SPECTRAL_16_512 spectral_16_512;
        32 => SPECTRAL_32_128 spectral_32_128, SPECTRAL_32_256 spectral_32_256, SPECTRAL_32_512 spectral_32_512;
        64 => SPECTRAL_64_128 spectral_64_128, SPECTRAL_64_256 spectral_64_256, SPECTRAL_64_512 spectral_64_512;
    }
}

#[metabench::benchmark(RESIDENT_1_128, "sampler_voices/resident/1v", "128", gungraun_setup = Prepared::resident_1_128, gungraun_teardown = check_probe)]
fn resident_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_1_256, "sampler_voices/resident/1v", "256", gungraun_setup = Prepared::resident_1_256, gungraun_teardown = check_probe)]
fn resident_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_1_512, "sampler_voices/resident/1v", "512", gungraun_setup = Prepared::resident_1_512, gungraun_teardown = check_probe)]
fn resident_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_8_128, "sampler_voices/resident/8v", "128", gungraun_setup = Prepared::resident_8_128, gungraun_teardown = check_probe)]
fn resident_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_8_256, "sampler_voices/resident/8v", "256", gungraun_setup = Prepared::resident_8_256, gungraun_teardown = check_probe)]
fn resident_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_8_512, "sampler_voices/resident/8v", "512", gungraun_setup = Prepared::resident_8_512, gungraun_teardown = check_probe)]
fn resident_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_16_128, "sampler_voices/resident/16v", "128", gungraun_setup = Prepared::resident_16_128, gungraun_teardown = check_probe)]
fn resident_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_16_256, "sampler_voices/resident/16v", "256", gungraun_setup = Prepared::resident_16_256, gungraun_teardown = check_probe)]
fn resident_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_16_512, "sampler_voices/resident/16v", "512", gungraun_setup = Prepared::resident_16_512, gungraun_teardown = check_probe)]
fn resident_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_32_128, "sampler_voices/resident/32v", "128", gungraun_setup = Prepared::resident_32_128, gungraun_teardown = check_probe)]
fn resident_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_32_256, "sampler_voices/resident/32v", "256", gungraun_setup = Prepared::resident_32_256, gungraun_teardown = check_probe)]
fn resident_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_32_512, "sampler_voices/resident/32v", "512", gungraun_setup = Prepared::resident_32_512, gungraun_teardown = check_probe)]
fn resident_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_64_128, "sampler_voices/resident/64v", "128", gungraun_setup = Prepared::resident_64_128, gungraun_teardown = check_probe)]
fn resident_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_64_256, "sampler_voices/resident/64v", "256", gungraun_setup = Prepared::resident_64_256, gungraun_teardown = check_probe)]
fn resident_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(RESIDENT_64_512, "sampler_voices/resident/64v", "512", gungraun_setup = Prepared::resident_64_512, gungraun_teardown = check_probe)]
fn resident_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_1_128, "sampler_voices/pitched/1v", "128", gungraun_setup = Prepared::pitch_1_128, gungraun_teardown = check_probe)]
fn pitch_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_1_256, "sampler_voices/pitched/1v", "256", gungraun_setup = Prepared::pitch_1_256, gungraun_teardown = check_probe)]
fn pitch_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_1_512, "sampler_voices/pitched/1v", "512", gungraun_setup = Prepared::pitch_1_512, gungraun_teardown = check_probe)]
fn pitch_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_8_128, "sampler_voices/pitched/8v", "128", gungraun_setup = Prepared::pitch_8_128, gungraun_teardown = check_probe)]
fn pitch_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_8_256, "sampler_voices/pitched/8v", "256", gungraun_setup = Prepared::pitch_8_256, gungraun_teardown = check_probe)]
fn pitch_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_8_512, "sampler_voices/pitched/8v", "512", gungraun_setup = Prepared::pitch_8_512, gungraun_teardown = check_probe)]
fn pitch_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_16_128, "sampler_voices/pitched/16v", "128", gungraun_setup = Prepared::pitch_16_128, gungraun_teardown = check_probe)]
fn pitch_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_16_256, "sampler_voices/pitched/16v", "256", gungraun_setup = Prepared::pitch_16_256, gungraun_teardown = check_probe)]
fn pitch_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_16_512, "sampler_voices/pitched/16v", "512", gungraun_setup = Prepared::pitch_16_512, gungraun_teardown = check_probe)]
fn pitch_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_32_128, "sampler_voices/pitched/32v", "128", gungraun_setup = Prepared::pitch_32_128, gungraun_teardown = check_probe)]
fn pitch_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_32_256, "sampler_voices/pitched/32v", "256", gungraun_setup = Prepared::pitch_32_256, gungraun_teardown = check_probe)]
fn pitch_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_32_512, "sampler_voices/pitched/32v", "512", gungraun_setup = Prepared::pitch_32_512, gungraun_teardown = check_probe)]
fn pitch_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_64_128, "sampler_voices/pitched/64v", "128", gungraun_setup = Prepared::pitch_64_128, gungraun_teardown = check_probe)]
fn pitch_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_64_256, "sampler_voices/pitched/64v", "256", gungraun_setup = Prepared::pitch_64_256, gungraun_teardown = check_probe)]
fn pitch_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(PITCH_64_512, "sampler_voices/pitched/64v", "512", gungraun_setup = Prepared::pitch_64_512, gungraun_teardown = check_probe)]
fn pitch_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_1_128, "sampler_voices/looped/1v", "128", gungraun_setup = Prepared::loop_1_128, gungraun_teardown = check_probe)]
fn loop_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_1_256, "sampler_voices/looped/1v", "256", gungraun_setup = Prepared::loop_1_256, gungraun_teardown = check_probe)]
fn loop_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_1_512, "sampler_voices/looped/1v", "512", gungraun_setup = Prepared::loop_1_512, gungraun_teardown = check_probe)]
fn loop_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_8_128, "sampler_voices/looped/8v", "128", gungraun_setup = Prepared::loop_8_128, gungraun_teardown = check_probe)]
fn loop_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_8_256, "sampler_voices/looped/8v", "256", gungraun_setup = Prepared::loop_8_256, gungraun_teardown = check_probe)]
fn loop_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_8_512, "sampler_voices/looped/8v", "512", gungraun_setup = Prepared::loop_8_512, gungraun_teardown = check_probe)]
fn loop_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_16_128, "sampler_voices/looped/16v", "128", gungraun_setup = Prepared::loop_16_128, gungraun_teardown = check_probe)]
fn loop_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_16_256, "sampler_voices/looped/16v", "256", gungraun_setup = Prepared::loop_16_256, gungraun_teardown = check_probe)]
fn loop_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_16_512, "sampler_voices/looped/16v", "512", gungraun_setup = Prepared::loop_16_512, gungraun_teardown = check_probe)]
fn loop_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_32_128, "sampler_voices/looped/32v", "128", gungraun_setup = Prepared::loop_32_128, gungraun_teardown = check_probe)]
fn loop_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_32_256, "sampler_voices/looped/32v", "256", gungraun_setup = Prepared::loop_32_256, gungraun_teardown = check_probe)]
fn loop_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_32_512, "sampler_voices/looped/32v", "512", gungraun_setup = Prepared::loop_32_512, gungraun_teardown = check_probe)]
fn loop_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_64_128, "sampler_voices/looped/64v", "128", gungraun_setup = Prepared::loop_64_128, gungraun_teardown = check_probe)]
fn loop_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_64_256, "sampler_voices/looped/64v", "256", gungraun_setup = Prepared::loop_64_256, gungraun_teardown = check_probe)]
fn loop_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LOOP_64_512, "sampler_voices/looped/64v", "512", gungraun_setup = Prepared::loop_64_512, gungraun_teardown = check_probe)]
fn loop_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_1_128, "sampler_voices/reversed/1v", "128", gungraun_setup = Prepared::reverse_1_128, gungraun_teardown = check_probe)]
fn reverse_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_1_256, "sampler_voices/reversed/1v", "256", gungraun_setup = Prepared::reverse_1_256, gungraun_teardown = check_probe)]
fn reverse_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_1_512, "sampler_voices/reversed/1v", "512", gungraun_setup = Prepared::reverse_1_512, gungraun_teardown = check_probe)]
fn reverse_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_8_128, "sampler_voices/reversed/8v", "128", gungraun_setup = Prepared::reverse_8_128, gungraun_teardown = check_probe)]
fn reverse_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_8_256, "sampler_voices/reversed/8v", "256", gungraun_setup = Prepared::reverse_8_256, gungraun_teardown = check_probe)]
fn reverse_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_8_512, "sampler_voices/reversed/8v", "512", gungraun_setup = Prepared::reverse_8_512, gungraun_teardown = check_probe)]
fn reverse_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_16_128, "sampler_voices/reversed/16v", "128", gungraun_setup = Prepared::reverse_16_128, gungraun_teardown = check_probe)]
fn reverse_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_16_256, "sampler_voices/reversed/16v", "256", gungraun_setup = Prepared::reverse_16_256, gungraun_teardown = check_probe)]
fn reverse_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_16_512, "sampler_voices/reversed/16v", "512", gungraun_setup = Prepared::reverse_16_512, gungraun_teardown = check_probe)]
fn reverse_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_32_128, "sampler_voices/reversed/32v", "128", gungraun_setup = Prepared::reverse_32_128, gungraun_teardown = check_probe)]
fn reverse_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_32_256, "sampler_voices/reversed/32v", "256", gungraun_setup = Prepared::reverse_32_256, gungraun_teardown = check_probe)]
fn reverse_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_32_512, "sampler_voices/reversed/32v", "512", gungraun_setup = Prepared::reverse_32_512, gungraun_teardown = check_probe)]
fn reverse_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_64_128, "sampler_voices/reversed/64v", "128", gungraun_setup = Prepared::reverse_64_128, gungraun_teardown = check_probe)]
fn reverse_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_64_256, "sampler_voices/reversed/64v", "256", gungraun_setup = Prepared::reverse_64_256, gungraun_teardown = check_probe)]
fn reverse_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(REVERSE_64_512, "sampler_voices/reversed/64v", "512", gungraun_setup = Prepared::reverse_64_512, gungraun_teardown = check_probe)]
fn reverse_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_1_128, "sampler_voices/materialized_baked_slot/1v", "128", gungraun_setup = Prepared::baked_1_128, gungraun_teardown = check_probe)]
fn baked_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_1_256, "sampler_voices/materialized_baked_slot/1v", "256", gungraun_setup = Prepared::baked_1_256, gungraun_teardown = check_probe)]
fn baked_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_1_512, "sampler_voices/materialized_baked_slot/1v", "512", gungraun_setup = Prepared::baked_1_512, gungraun_teardown = check_probe)]
fn baked_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_8_128, "sampler_voices/materialized_baked_slot/8v", "128", gungraun_setup = Prepared::baked_8_128, gungraun_teardown = check_probe)]
fn baked_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_8_256, "sampler_voices/materialized_baked_slot/8v", "256", gungraun_setup = Prepared::baked_8_256, gungraun_teardown = check_probe)]
fn baked_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_8_512, "sampler_voices/materialized_baked_slot/8v", "512", gungraun_setup = Prepared::baked_8_512, gungraun_teardown = check_probe)]
fn baked_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_16_128, "sampler_voices/materialized_baked_slot/16v", "128", gungraun_setup = Prepared::baked_16_128, gungraun_teardown = check_probe)]
fn baked_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_16_256, "sampler_voices/materialized_baked_slot/16v", "256", gungraun_setup = Prepared::baked_16_256, gungraun_teardown = check_probe)]
fn baked_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_16_512, "sampler_voices/materialized_baked_slot/16v", "512", gungraun_setup = Prepared::baked_16_512, gungraun_teardown = check_probe)]
fn baked_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_32_128, "sampler_voices/materialized_baked_slot/32v", "128", gungraun_setup = Prepared::baked_32_128, gungraun_teardown = check_probe)]
fn baked_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_32_256, "sampler_voices/materialized_baked_slot/32v", "256", gungraun_setup = Prepared::baked_32_256, gungraun_teardown = check_probe)]
fn baked_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_32_512, "sampler_voices/materialized_baked_slot/32v", "512", gungraun_setup = Prepared::baked_32_512, gungraun_teardown = check_probe)]
fn baked_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_64_128, "sampler_voices/materialized_baked_slot/64v", "128", gungraun_setup = Prepared::baked_64_128, gungraun_teardown = check_probe)]
fn baked_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_64_256, "sampler_voices/materialized_baked_slot/64v", "256", gungraun_setup = Prepared::baked_64_256, gungraun_teardown = check_probe)]
fn baked_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(BAKED_64_512, "sampler_voices/materialized_baked_slot/64v", "512", gungraun_setup = Prepared::baked_64_512, gungraun_teardown = check_probe)]
fn baked_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_1_128, "sampler_voices/dsp_full/1v", "128", gungraun_setup = Prepared::dsp_1_128, gungraun_teardown = check_probe)]
fn dsp_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_1_256, "sampler_voices/dsp_full/1v", "256", gungraun_setup = Prepared::dsp_1_256, gungraun_teardown = check_probe)]
fn dsp_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_1_512, "sampler_voices/dsp_full/1v", "512", gungraun_setup = Prepared::dsp_1_512, gungraun_teardown = check_probe)]
fn dsp_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_8_128, "sampler_voices/dsp_full/8v", "128", gungraun_setup = Prepared::dsp_8_128, gungraun_teardown = check_probe)]
fn dsp_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_8_256, "sampler_voices/dsp_full/8v", "256", gungraun_setup = Prepared::dsp_8_256, gungraun_teardown = check_probe)]
fn dsp_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_8_512, "sampler_voices/dsp_full/8v", "512", gungraun_setup = Prepared::dsp_8_512, gungraun_teardown = check_probe)]
fn dsp_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_16_128, "sampler_voices/dsp_full/16v", "128", gungraun_setup = Prepared::dsp_16_128, gungraun_teardown = check_probe)]
fn dsp_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_16_256, "sampler_voices/dsp_full/16v", "256", gungraun_setup = Prepared::dsp_16_256, gungraun_teardown = check_probe)]
fn dsp_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_16_512, "sampler_voices/dsp_full/16v", "512", gungraun_setup = Prepared::dsp_16_512, gungraun_teardown = check_probe)]
fn dsp_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_32_128, "sampler_voices/dsp_full/32v", "128", gungraun_setup = Prepared::dsp_32_128, gungraun_teardown = check_probe)]
fn dsp_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_32_256, "sampler_voices/dsp_full/32v", "256", gungraun_setup = Prepared::dsp_32_256, gungraun_teardown = check_probe)]
fn dsp_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_32_512, "sampler_voices/dsp_full/32v", "512", gungraun_setup = Prepared::dsp_32_512, gungraun_teardown = check_probe)]
fn dsp_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_64_128, "sampler_voices/dsp_full/64v", "128", gungraun_setup = Prepared::dsp_64_128, gungraun_teardown = check_probe)]
fn dsp_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_64_256, "sampler_voices/dsp_full/64v", "256", gungraun_setup = Prepared::dsp_64_256, gungraun_teardown = check_probe)]
fn dsp_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DSP_64_512, "sampler_voices/dsp_full/64v", "512", gungraun_setup = Prepared::dsp_64_512, gungraun_teardown = check_probe)]
fn dsp_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_1_128, "sampler_voices/adsr/1v", "128", gungraun_setup = Prepared::adsr_1_128, gungraun_teardown = check_probe)]
fn adsr_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_1_256, "sampler_voices/adsr/1v", "256", gungraun_setup = Prepared::adsr_1_256, gungraun_teardown = check_probe)]
fn adsr_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_1_512, "sampler_voices/adsr/1v", "512", gungraun_setup = Prepared::adsr_1_512, gungraun_teardown = check_probe)]
fn adsr_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_8_128, "sampler_voices/adsr/8v", "128", gungraun_setup = Prepared::adsr_8_128, gungraun_teardown = check_probe)]
fn adsr_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_8_256, "sampler_voices/adsr/8v", "256", gungraun_setup = Prepared::adsr_8_256, gungraun_teardown = check_probe)]
fn adsr_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_8_512, "sampler_voices/adsr/8v", "512", gungraun_setup = Prepared::adsr_8_512, gungraun_teardown = check_probe)]
fn adsr_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_16_128, "sampler_voices/adsr/16v", "128", gungraun_setup = Prepared::adsr_16_128, gungraun_teardown = check_probe)]
fn adsr_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_16_256, "sampler_voices/adsr/16v", "256", gungraun_setup = Prepared::adsr_16_256, gungraun_teardown = check_probe)]
fn adsr_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_16_512, "sampler_voices/adsr/16v", "512", gungraun_setup = Prepared::adsr_16_512, gungraun_teardown = check_probe)]
fn adsr_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_32_128, "sampler_voices/adsr/32v", "128", gungraun_setup = Prepared::adsr_32_128, gungraun_teardown = check_probe)]
fn adsr_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_32_256, "sampler_voices/adsr/32v", "256", gungraun_setup = Prepared::adsr_32_256, gungraun_teardown = check_probe)]
fn adsr_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_32_512, "sampler_voices/adsr/32v", "512", gungraun_setup = Prepared::adsr_32_512, gungraun_teardown = check_probe)]
fn adsr_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_64_128, "sampler_voices/adsr/64v", "128", gungraun_setup = Prepared::adsr_64_128, gungraun_teardown = check_probe)]
fn adsr_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_64_256, "sampler_voices/adsr/64v", "256", gungraun_setup = Prepared::adsr_64_256, gungraun_teardown = check_probe)]
fn adsr_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(ADSR_64_512, "sampler_voices/adsr/64v", "512", gungraun_setup = Prepared::adsr_64_512, gungraun_teardown = check_probe)]
fn adsr_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_1_128, "sampler_voices/filter/1v", "128", gungraun_setup = Prepared::filter_1_128, gungraun_teardown = check_probe)]
fn filter_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_1_256, "sampler_voices/filter/1v", "256", gungraun_setup = Prepared::filter_1_256, gungraun_teardown = check_probe)]
fn filter_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_1_512, "sampler_voices/filter/1v", "512", gungraun_setup = Prepared::filter_1_512, gungraun_teardown = check_probe)]
fn filter_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_8_128, "sampler_voices/filter/8v", "128", gungraun_setup = Prepared::filter_8_128, gungraun_teardown = check_probe)]
fn filter_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_8_256, "sampler_voices/filter/8v", "256", gungraun_setup = Prepared::filter_8_256, gungraun_teardown = check_probe)]
fn filter_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_8_512, "sampler_voices/filter/8v", "512", gungraun_setup = Prepared::filter_8_512, gungraun_teardown = check_probe)]
fn filter_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_16_128, "sampler_voices/filter/16v", "128", gungraun_setup = Prepared::filter_16_128, gungraun_teardown = check_probe)]
fn filter_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_16_256, "sampler_voices/filter/16v", "256", gungraun_setup = Prepared::filter_16_256, gungraun_teardown = check_probe)]
fn filter_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_16_512, "sampler_voices/filter/16v", "512", gungraun_setup = Prepared::filter_16_512, gungraun_teardown = check_probe)]
fn filter_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_32_128, "sampler_voices/filter/32v", "128", gungraun_setup = Prepared::filter_32_128, gungraun_teardown = check_probe)]
fn filter_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_32_256, "sampler_voices/filter/32v", "256", gungraun_setup = Prepared::filter_32_256, gungraun_teardown = check_probe)]
fn filter_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_32_512, "sampler_voices/filter/32v", "512", gungraun_setup = Prepared::filter_32_512, gungraun_teardown = check_probe)]
fn filter_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_64_128, "sampler_voices/filter/64v", "128", gungraun_setup = Prepared::filter_64_128, gungraun_teardown = check_probe)]
fn filter_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_64_256, "sampler_voices/filter/64v", "256", gungraun_setup = Prepared::filter_64_256, gungraun_teardown = check_probe)]
fn filter_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(FILTER_64_512, "sampler_voices/filter/64v", "512", gungraun_setup = Prepared::filter_64_512, gungraun_teardown = check_probe)]
fn filter_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_1_128, "sampler_voices/lfo/1v", "128", gungraun_setup = Prepared::lfo_1_128, gungraun_teardown = check_probe)]
fn lfo_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_1_256, "sampler_voices/lfo/1v", "256", gungraun_setup = Prepared::lfo_1_256, gungraun_teardown = check_probe)]
fn lfo_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_1_512, "sampler_voices/lfo/1v", "512", gungraun_setup = Prepared::lfo_1_512, gungraun_teardown = check_probe)]
fn lfo_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_8_128, "sampler_voices/lfo/8v", "128", gungraun_setup = Prepared::lfo_8_128, gungraun_teardown = check_probe)]
fn lfo_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_8_256, "sampler_voices/lfo/8v", "256", gungraun_setup = Prepared::lfo_8_256, gungraun_teardown = check_probe)]
fn lfo_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_8_512, "sampler_voices/lfo/8v", "512", gungraun_setup = Prepared::lfo_8_512, gungraun_teardown = check_probe)]
fn lfo_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_16_128, "sampler_voices/lfo/16v", "128", gungraun_setup = Prepared::lfo_16_128, gungraun_teardown = check_probe)]
fn lfo_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_16_256, "sampler_voices/lfo/16v", "256", gungraun_setup = Prepared::lfo_16_256, gungraun_teardown = check_probe)]
fn lfo_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_16_512, "sampler_voices/lfo/16v", "512", gungraun_setup = Prepared::lfo_16_512, gungraun_teardown = check_probe)]
fn lfo_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_32_128, "sampler_voices/lfo/32v", "128", gungraun_setup = Prepared::lfo_32_128, gungraun_teardown = check_probe)]
fn lfo_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_32_256, "sampler_voices/lfo/32v", "256", gungraun_setup = Prepared::lfo_32_256, gungraun_teardown = check_probe)]
fn lfo_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_32_512, "sampler_voices/lfo/32v", "512", gungraun_setup = Prepared::lfo_32_512, gungraun_teardown = check_probe)]
fn lfo_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_64_128, "sampler_voices/lfo/64v", "128", gungraun_setup = Prepared::lfo_64_128, gungraun_teardown = check_probe)]
fn lfo_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_64_256, "sampler_voices/lfo/64v", "256", gungraun_setup = Prepared::lfo_64_256, gungraun_teardown = check_probe)]
fn lfo_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(LFO_64_512, "sampler_voices/lfo/64v", "512", gungraun_setup = Prepared::lfo_64_512, gungraun_teardown = check_probe)]
fn lfo_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_1_128, "sampler_voices/dfd_handoff/1v", "128", gungraun_setup = Prepared::dfd_1_128, gungraun_teardown = check_probe)]
fn dfd_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_1_256, "sampler_voices/dfd_handoff/1v", "256", gungraun_setup = Prepared::dfd_1_256, gungraun_teardown = check_probe)]
fn dfd_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_1_512, "sampler_voices/dfd_handoff/1v", "512", gungraun_setup = Prepared::dfd_1_512, gungraun_teardown = check_probe)]
fn dfd_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_8_128, "sampler_voices/dfd_handoff/8v", "128", gungraun_setup = Prepared::dfd_8_128, gungraun_teardown = check_probe)]
fn dfd_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_8_256, "sampler_voices/dfd_handoff/8v", "256", gungraun_setup = Prepared::dfd_8_256, gungraun_teardown = check_probe)]
fn dfd_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_8_512, "sampler_voices/dfd_handoff/8v", "512", gungraun_setup = Prepared::dfd_8_512, gungraun_teardown = check_probe)]
fn dfd_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_16_128, "sampler_voices/dfd_handoff/16v", "128", gungraun_setup = Prepared::dfd_16_128, gungraun_teardown = check_probe)]
fn dfd_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_16_256, "sampler_voices/dfd_handoff/16v", "256", gungraun_setup = Prepared::dfd_16_256, gungraun_teardown = check_probe)]
fn dfd_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_16_512, "sampler_voices/dfd_handoff/16v", "512", gungraun_setup = Prepared::dfd_16_512, gungraun_teardown = check_probe)]
fn dfd_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_32_128, "sampler_voices/dfd_handoff/32v", "128", gungraun_setup = Prepared::dfd_32_128, gungraun_teardown = check_probe)]
fn dfd_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_32_256, "sampler_voices/dfd_handoff/32v", "256", gungraun_setup = Prepared::dfd_32_256, gungraun_teardown = check_probe)]
fn dfd_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_32_512, "sampler_voices/dfd_handoff/32v", "512", gungraun_setup = Prepared::dfd_32_512, gungraun_teardown = check_probe)]
fn dfd_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_64_128, "sampler_voices/dfd_handoff/64v", "128", gungraun_setup = Prepared::dfd_64_128, gungraun_teardown = check_probe)]
fn dfd_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_64_256, "sampler_voices/dfd_handoff/64v", "256", gungraun_setup = Prepared::dfd_64_256, gungraun_teardown = check_probe)]
fn dfd_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(DFD_64_512, "sampler_voices/dfd_handoff/64v", "512", gungraun_setup = Prepared::dfd_64_512, gungraun_teardown = check_probe)]
fn dfd_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_1_128, "sampler_voices/spectral/1v", "128", gungraun_setup = Prepared::spectral_1_128, gungraun_teardown = check_probe)]
fn spectral_1_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_1_256, "sampler_voices/spectral/1v", "256", gungraun_setup = Prepared::spectral_1_256, gungraun_teardown = check_probe)]
fn spectral_1_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_1_512, "sampler_voices/spectral/1v", "512", gungraun_setup = Prepared::spectral_1_512, gungraun_teardown = check_probe)]
fn spectral_1_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_8_128, "sampler_voices/spectral/8v", "128", gungraun_setup = Prepared::spectral_8_128, gungraun_teardown = check_probe)]
fn spectral_8_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_8_256, "sampler_voices/spectral/8v", "256", gungraun_setup = Prepared::spectral_8_256, gungraun_teardown = check_probe)]
fn spectral_8_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_8_512, "sampler_voices/spectral/8v", "512", gungraun_setup = Prepared::spectral_8_512, gungraun_teardown = check_probe)]
fn spectral_8_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_16_128, "sampler_voices/spectral/16v", "128", gungraun_setup = Prepared::spectral_16_128, gungraun_teardown = check_probe)]
fn spectral_16_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_16_256, "sampler_voices/spectral/16v", "256", gungraun_setup = Prepared::spectral_16_256, gungraun_teardown = check_probe)]
fn spectral_16_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_16_512, "sampler_voices/spectral/16v", "512", gungraun_setup = Prepared::spectral_16_512, gungraun_teardown = check_probe)]
fn spectral_16_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_32_128, "sampler_voices/spectral/32v", "128", gungraun_setup = Prepared::spectral_32_128, gungraun_teardown = check_probe)]
fn spectral_32_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_32_256, "sampler_voices/spectral/32v", "256", gungraun_setup = Prepared::spectral_32_256, gungraun_teardown = check_probe)]
fn spectral_32_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_32_512, "sampler_voices/spectral/32v", "512", gungraun_setup = Prepared::spectral_32_512, gungraun_teardown = check_probe)]
fn spectral_32_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_64_128, "sampler_voices/spectral/64v", "128", gungraun_setup = Prepared::spectral_64_128, gungraun_teardown = check_probe)]
fn spectral_64_128(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_64_256, "sampler_voices/spectral/64v", "256", gungraun_setup = Prepared::spectral_64_256, gungraun_teardown = check_probe)]
fn spectral_64_256(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}

#[metabench::benchmark(SPECTRAL_64_512, "sampler_voices/spectral/64v", "512", gungraun_setup = Prepared::spectral_64_512, gungraun_teardown = check_probe)]
fn spectral_64_512(prepared: Prepared) -> (Prepared, RenderReport) {
    prepared.mix()
}
