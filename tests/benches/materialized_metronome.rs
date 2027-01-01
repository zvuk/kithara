#![forbid(unsafe_code)]

use std::{
    f64::consts::{PI, TAU},
    num::NonZeroU32,
};

use criterion::{Criterion, Throughput};
#[cfg(not(target_arch = "wasm32"))]
use kithara::platform::time::ThreadTime;
use kithara::{
    effects::LimiterConfig,
    host::{
        HostConfig, HostSettings, HostSettingsControl, MetronomeConfig, MetronomeConfigControl,
        api::{SESSION_BEATS_PER_BAR, Tempo},
    },
    platform::{
        time::{Duration, WallInstant},
        tokio::runtime::{Builder, Runtime},
    },
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    offline::OfflineHostHarness,
};
use num_traits::ToPrimitive;

mod consts {
    pub(super) const SAMPLE_RATE: u32 = 48_000;
    pub(super) const BPM: u32 = 120;
    pub(super) const BARS: u32 = 2;
    pub(super) const BLOCK: u32 = 512;
    pub(super) const LEVEL: f32 = 0.8;
    pub(super) const FRAMES_PER_BEAT: u32 = SAMPLE_RATE * 60 / BPM;
    /// Rise of a click in the per-frame kernel that the Host metronome ran
    /// before it read materialized pages.
    pub(super) const ATTACK_SECONDS: f64 = 0.002;
    pub(super) const BEAT_HZ: f64 = 1_760.0;
    pub(super) const DOWNBEAT_HZ: f64 = 2_200.0;
    pub(super) const BEAT_RATIO: f64 = 0.625;
    /// Largest difference between the two arms at any sample.
    pub(super) const TOLERANCE: f32 = 1e-6;
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Metronome {
    Enabled,
    Disabled,
}

struct Prepared {
    runtime: Runtime,
    click: PerFrameClick,
}

struct Work {
    runtime: Runtime,
    host: OfflineHostHarness<TestPools>,
    click: PerFrameClick,
}

struct Capture {
    pcm: Vec<f32>,
    frames: u64,
    channels: u16,
}

struct Applied {
    tempo: Tempo,
    sample_rate: NonZeroU32,
    enabled: bool,
    level: f32,
}

/// The per-frame click kernel: a sine and a raised-cosine envelope computed
/// for every frame the click sounds. It lays its clicks over the output of a
/// Host whose metronome is off.
#[derive(Clone, Copy)]
struct PerFrameClick {
    rate: f64,
    attack: f64,
    decay: f64,
    hold: f64,
    release: f64,
    depth: f64,
    level: f64,
    ceiling: f32,
    /// Frames from a beat to the start of its click in the output.
    lead: u64,
}

impl PerFrameClick {
    fn new(config: MetronomeConfig, sample_rate: NonZeroU32, lead: u64) -> Self {
        let rate = f64::from(sample_rate.get());
        Self {
            rate,
            attack: (consts::ATTACK_SECONDS * rate).round().max(1.0),
            decay: (config.decay().as_secs_f64() * rate).round().max(1.0),
            hold: (config.hold().as_secs_f64() * rate).round(),
            release: (config.release().as_secs_f64() * rate).round().max(1.0),
            depth: f64::from(config.duck()),
            level: f64::from(config.level()),
            ceiling: f32::from(LimiterConfig::default().ceiling()),
            lead,
        }
    }

    fn frames(&self) -> f64 {
        self.attack + self.decay + self.hold + self.release
    }

    fn envelope(&self, elapsed: f64) -> (f64, f64) {
        let fallen = elapsed - self.attack;
        let released = fallen - self.decay - self.hold;
        if elapsed < self.attack {
            let rise = 0.5 * (1.0 - (PI * elapsed / self.attack).cos());
            (rise, 0.0_f64.mul_add(1.0 - rise, rise))
        } else if fallen < self.decay {
            (0.5 * (1.0 + (PI * fallen / self.decay).cos()), 1.0)
        } else if released < 0.0 {
            (0.0, 1.0)
        } else if released < self.release {
            (0.0, 0.5 * (1.0 + (PI * released / self.release).cos()))
        } else {
            (0.0, 0.0)
        }
    }

    /// Lay the clicks of the block that starts at output frame `start` over
    /// the interleaved `pcm`.
    fn lay(&self, start: u64, pcm: &mut [f32], channels: usize) {
        let beat = u64::from(consts::FRAMES_PER_BEAT);
        let bar = beat * u64::from(beats_per_bar());
        let frames = self.frames();
        for (offset, frame) in pcm.chunks_exact_mut(channels).enumerate() {
            let Some(position) = u64::try_from(offset)
                .ok()
                .and_then(|offset| start.checked_add(offset))
                .and_then(|frame| frame.checked_sub(self.lead))
            else {
                continue;
            };
            let Some(elapsed) = (position % beat)
                .to_f64()
                .filter(|elapsed| *elapsed < frames)
            else {
                continue;
            };
            let (hz, peak) = if position % bar < beat {
                (consts::DOWNBEAT_HZ, self.level)
            } else {
                (consts::BEAT_HZ, self.level * consts::BEAT_RATIO)
            };
            let phase = (elapsed * (hz / self.rate)).fract();
            let (tone, duck) = self.envelope(elapsed);
            let gain = (1.0 - self.depth * duck).to_f32().unwrap_or_default();
            let click = (peak * (TAU * phase).sin() * tone)
                .to_f32()
                .unwrap_or_default()
                * self.ceiling;
            for sample in frame {
                *sample = sample.mul_add(gain, click);
            }
        }
    }
}

fn beats_per_bar() -> u32 {
    u32::from(SESSION_BEATS_PER_BAR.get())
}

fn sequence_frames() -> u32 {
    consts::BARS * beats_per_bar() * consts::FRAMES_PER_BEAT
}

fn sequence_blocks() -> u32 {
    sequence_frames() / consts::BLOCK
}

fn frames() -> usize {
    usize::try_from(sequence_frames()).expect("bench frame count fits usize")
}

fn block_frames() -> usize {
    usize::try_from(consts::BLOCK).expect("bench block fits usize")
}

fn checksum(pcm: &[f32]) -> u64 {
    pcm.iter().fold(0_u64, |acc, sample| {
        acc.wrapping_mul(16_777_619) ^ u64::from(sample.to_bits())
    })
}

fn metronome_config(metronome: Metronome) -> MetronomeConfig {
    MetronomeConfig::builder()
        .enabled(metronome == Metronome::Enabled)
        .level(consts::LEVEL)
        .build()
}

fn settings(metronome: Metronome) -> HostSettings {
    let rate = NonZeroU32::new(consts::SAMPLE_RATE).expect("bench sample rate");
    HostSettings::builder()
        .sample_rate(rate)
        .metronome(metronome_config(metronome))
        .build()
}

async fn open_host(metronome: Metronome) -> OfflineHostHarness<TestPools> {
    let block = NonZeroU32::new(consts::BLOCK).expect("bench block");
    let config = HostConfig::offline(pools())
        .settings(settings(metronome))
        .max_block_frames(block)
        .build();
    OfflineHostHarness::new(config)
        .await
        .expect("offline Host without a deck")
}

async fn render_capture(
    host: &OfflineHostHarness<TestPools>,
    click: Option<&PerFrameClick>,
) -> Capture {
    let spec = host.spec().await;
    let channels = usize::from(spec.channels());
    let mut pcm = Vec::new();
    for _ in 0..sequence_blocks() {
        let start = host.position();
        let mut block = host.render(block_frames()).await;
        if let Some(click) = click {
            click.lay(start, &mut block, channels);
        }
        pcm.extend(block);
    }
    Capture {
        pcm,
        frames: host.position(),
        channels: spec.channels(),
    }
}

async fn measure_materialized(host: &OfflineHostHarness<TestPools>) -> Duration {
    let mut cpu = Duration::ZERO;
    for _ in 0..sequence_blocks() {
        let (elapsed, samples) = host.render_cpu_elapsed(block_frames()).await;
        cpu += elapsed;
        drop(std::hint::black_box(samples));
    }
    cpu
}

async fn measure_per_frame(
    host: &OfflineHostHarness<TestPools>,
    click: &PerFrameClick,
) -> Duration {
    let channels = usize::from(host.spec().await.channels());
    let mut cpu = Duration::ZERO;
    for _ in 0..sequence_blocks() {
        let start = host.position();
        let (elapsed, mut samples) = host.render_cpu_elapsed(block_frames()).await;
        cpu += elapsed + timed(|| click.lay(start, &mut samples, channels));
        drop(std::hint::black_box(samples));
    }
    cpu
}

/// Run `kernel` and return its thread CPU time. Without a thread clock, return
/// its wall time. The Host harness times its callback the same way.
fn timed<F>(kernel: F) -> Duration
where
    F: FnOnce(),
{
    let wall = WallInstant::now();
    #[cfg(not(target_arch = "wasm32"))]
    let cpu = ThreadTime::try_now().ok();
    kernel();
    #[cfg(not(target_arch = "wasm32"))]
    let cpu = cpu.and_then(|start| start.try_elapsed().ok());
    #[cfg(target_arch = "wasm32")]
    let cpu = None;
    cpu.unwrap_or_else(|| wall.elapsed())
}

fn admit_geometry() {
    assert_eq!(
        sequence_frames() % consts::BLOCK,
        0,
        "complete bars fill whole blocks"
    );
    assert_eq!(
        sequence_frames(),
        sequence_blocks() * consts::BLOCK,
        "block count covers the bar sequence"
    );
}

fn admit_click_idle(pcm: &[f32], channels: usize) {
    let beat = usize::try_from(consts::FRAMES_PER_BEAT).expect("beat frames fit usize");
    let total = frames();
    assert_eq!(total % beat, 0, "capture holds whole beats");
    for start in (0..total).step_by(beat) {
        let mut last_sound = None;
        for frame in start..start + beat {
            let offset = frame * channels;
            if pcm[offset..offset + channels]
                .iter()
                .any(|sample| *sample != 0.0)
            {
                last_sound = Some(frame);
            }
        }
        let last = last_sound.expect("each beat carries a click");
        assert!(
            last + 1 < start + beat,
            "a beat holds the click envelope and idle"
        );
    }
}

/// Frames from the first beat to the start of its click. The first sample of
/// a click is silent, so the click starts one frame before the first sound.
fn lead(pcm: &[f32], channels: usize) -> u64 {
    let first = pcm
        .chunks_exact(channels)
        .position(|frame| frame.iter().any(|sample| *sample != 0.0))
        .expect("the first beat carries a click");
    first
        .checked_sub(1)
        .and_then(|lead| u64::try_from(lead).ok())
        .expect("the click starts at or after the first beat")
}

fn check_capture(enabled: &Capture, disabled: &Capture) {
    let enabled_frames = usize::try_from(enabled.frames).expect("enabled frame count");
    let disabled_frames = usize::try_from(disabled.frames).expect("disabled frame count");
    assert_eq!(enabled_frames, frames(), "enabled run covers every frame");
    assert_eq!(disabled_frames, frames(), "disabled run covers every frame");
    assert_eq!(
        enabled.frames, disabled.frames,
        "enabled and disabled runs render equal frame counts"
    );

    let enabled_channels = usize::from(enabled.channels);
    let disabled_channels = usize::from(disabled.channels);
    assert_eq!(enabled_channels, 2, "offline Host renders stereo");
    assert_eq!(
        enabled.pcm.len(),
        frames() * enabled_channels,
        "enabled capture holds every sample"
    );
    assert_eq!(
        disabled.pcm.len(),
        frames() * disabled_channels,
        "disabled capture holds every sample"
    );
    assert!(
        enabled.pcm.iter().all(|sample| sample.is_finite()),
        "enabled metronome renders finite samples"
    );
    assert!(
        enabled.pcm.iter().any(|sample| *sample != 0.0),
        "enabled metronome produces nonzero output"
    );
    assert!(
        disabled.pcm.iter().all(|sample| *sample == 0.0),
        "disabled control with no deck produces silence"
    );

    let enabled_checksum = checksum(&enabled.pcm);
    let disabled_checksum = checksum(&disabled.pcm);
    assert_ne!(
        enabled_checksum, disabled_checksum,
        "enabled output differs from the silent control"
    );
    let _ = std::hint::black_box(enabled_checksum);
    admit_click_idle(&enabled.pcm, enabled_channels);
}

fn check_per_frame(enabled: &Capture, per_frame: &Capture) {
    assert_eq!(
        per_frame.pcm.len(),
        enabled.pcm.len(),
        "both arms render every sample"
    );
    assert!(
        enabled
            .pcm
            .iter()
            .chain(&per_frame.pcm)
            .all(|sample| sample.is_finite()),
        "both arms render finite samples"
    );
    let apart = enabled
        .pcm
        .iter()
        .zip(&per_frame.pcm)
        .position(|(materialized, synthesized)| {
            (materialized - synthesized).abs() > consts::TOLERANCE
        });
    assert_eq!(
        apart, None,
        "per-frame synthesis renders the clicks the materialized callback renders"
    );
}

async fn admit() -> PerFrameClick {
    admit_geometry();

    let enabled_host = open_host(Metronome::Enabled).await;
    let applied = enabled_host
        .with(|host| Applied {
            tempo: host.tempo(),
            sample_rate: host.sample_rate(),
            enabled: host.metronome().enabled(),
            level: host.metronome().level(),
        })
        .await;
    let enabled = render_capture(&enabled_host, None).await;
    enabled_host.close().await;

    let disabled_host = open_host(Metronome::Disabled).await;
    let disabled_enabled = disabled_host.with(|host| host.metronome().enabled()).await;
    let disabled = render_capture(&disabled_host, None).await;
    disabled_host.close().await;

    assert_eq!(applied.tempo, Tempo::DEFAULT, "Host starts at 120 BPM");
    assert_eq!(
        applied.sample_rate.get(),
        consts::SAMPLE_RATE,
        "Host runs at 48 kHz"
    );
    assert!(applied.enabled, "enabled metronome stays on");
    assert_eq!(
        applied.level,
        consts::LEVEL,
        "enabled metronome keeps the bench level"
    );
    assert!(!disabled_enabled, "disabled control stays off");
    check_capture(&enabled, &disabled);

    let click = PerFrameClick::new(
        metronome_config(Metronome::Enabled),
        applied.sample_rate,
        lead(&enabled.pcm, usize::from(enabled.channels)),
    );
    let per_frame_host = open_host(Metronome::Disabled).await;
    let per_frame = render_capture(&per_frame_host, Some(&click)).await;
    per_frame_host.close().await;
    check_per_frame(&enabled, &per_frame);
    click
}

fn prepare() -> Prepared {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("benchmark runtime");
    let click = runtime.block_on(admit());
    Prepared { runtime, click }
}

fn prepare_work(metronome: Metronome) -> Work {
    let prepared = prepare();
    let host = prepared.runtime.block_on(open_host(metronome));
    Work {
        runtime: prepared.runtime,
        host,
        click: prepared.click,
    }
}

fn prepare_materialized() -> Work {
    prepare_work(Metronome::Enabled)
}

fn prepare_per_frame() -> Work {
    prepare_work(Metronome::Disabled)
}

fn close_work(work: Work) {
    work.runtime.block_on(work.host.close());
}

#[metabench::benchmark(
    MATERIALIZED_METRONOME,
    "materialized_metronome",
    "materialized",
    gungraun_setup = prepare_materialized,
    gungraun_teardown = close_work
)]
fn materialized_callback(work: Work) -> Work {
    let cpu = work.runtime.block_on(measure_materialized(&work.host));
    let _ = std::hint::black_box(cpu);
    work
}

#[metabench::benchmark(
    PER_FRAME_METRONOME,
    "materialized_metronome",
    "per_frame",
    gungraun_setup = prepare_per_frame,
    gungraun_teardown = close_work
)]
fn per_frame_callback(work: Work) -> Work {
    let cpu = work
        .runtime
        .block_on(measure_per_frame(&work.host, &work.click));
    let _ = std::hint::black_box(cpu);
    work
}

fn criterion_benchmarks(c: &mut Criterion) {
    let prepared = prepare();
    let mut group = c.benchmark_group(MATERIALIZED_METRONOME.group_name());
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(1));
    group.throughput(Throughput::Elements(u64::from(sequence_frames())));
    group.bench_function(MATERIALIZED_METRONOME.benchmark_name(), |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                total += prepared.runtime.block_on(async {
                    let host = open_host(Metronome::Enabled).await;
                    let cpu = measure_materialized(&host).await;
                    host.close().await;
                    cpu
                });
            }
            total
        });
    });
    group.bench_function(PER_FRAME_METRONOME.benchmark_name(), |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                total += prepared.runtime.block_on(async {
                    let host = open_host(Metronome::Disabled).await;
                    let cpu = measure_per_frame(&host, &prepared.click).await;
                    host.close().await;
                    cpu
                });
            }
            total
        });
    });
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [MATERIALIZED_METRONOME, PER_FRAME_METRONOME],
    allocator = std::alloc::System,
);
