#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use criterion::{Criterion, Throughput};
use kithara::{
    host::{
        HostConfig, HostSettings, HostSettingsControl, MetronomeConfig, MetronomeConfigControl,
        api::{SESSION_BEATS_PER_BAR, Tempo},
    },
    platform::{
        time::Duration,
        tokio::runtime::{Builder, Runtime},
    },
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    offline::OfflineHostHarness,
};

mod consts {
    pub(super) const SAMPLE_RATE: u32 = 48_000;
    pub(super) const BPM: u32 = 120;
    pub(super) const BARS: u32 = 2;
    pub(super) const BLOCK: u32 = 512;
    pub(super) const LEVEL: f32 = 0.8;
    pub(super) const FRAMES_PER_BEAT: u32 = SAMPLE_RATE * 60 / BPM;
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Metronome {
    Enabled,
    Disabled,
}

struct Prepared {
    runtime: Runtime,
}

struct Baseline {
    runtime: Runtime,
    host: OfflineHostHarness<TestPools>,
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

fn settings(metronome: Metronome) -> HostSettings {
    let rate = NonZeroU32::new(consts::SAMPLE_RATE).expect("bench sample rate");
    HostSettings::builder()
        .sample_rate(rate)
        .metronome(
            MetronomeConfig::builder()
                .enabled(metronome == Metronome::Enabled)
                .level(consts::LEVEL)
                .build(),
        )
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

async fn render_capture(host: &OfflineHostHarness<TestPools>) -> Capture {
    let spec = host.spec().await;
    let mut pcm = Vec::new();
    for _ in 0..sequence_blocks() {
        pcm.extend(host.render(block_frames()).await);
    }
    Capture {
        pcm,
        frames: host.position(),
        channels: spec.channels(),
    }
}

async fn measure_enabled(host: &OfflineHostHarness<TestPools>) -> Duration {
    let mut cpu = Duration::ZERO;
    for _ in 0..sequence_blocks() {
        let (elapsed, samples) = host.render_cpu_elapsed(block_frames()).await;
        cpu += elapsed;
        drop(std::hint::black_box(samples));
    }
    cpu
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

async fn admit() {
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
    let enabled = render_capture(&enabled_host).await;
    enabled_host.close().await;

    let disabled_host = open_host(Metronome::Disabled).await;
    let disabled_enabled = disabled_host.with(|host| host.metronome().enabled()).await;
    let disabled = render_capture(&disabled_host).await;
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
}

fn prepare() -> Prepared {
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("benchmark runtime");
    runtime.block_on(admit());
    Prepared { runtime }
}

fn prepare_baseline() -> Baseline {
    let prepared = prepare();
    let host = prepared.runtime.block_on(open_host(Metronome::Enabled));
    Baseline {
        runtime: prepared.runtime,
        host,
    }
}

fn close_baseline(baseline: Baseline) {
    baseline.runtime.block_on(baseline.host.close());
}

#[metabench::benchmark(
    MATERIALIZED_METRONOME,
    "materialized_metronome",
    "baseline",
    gungraun_setup = prepare_baseline,
    gungraun_teardown = close_baseline
)]
fn baseline_callback(baseline: Baseline) -> Baseline {
    let cpu = baseline.runtime.block_on(measure_enabled(&baseline.host));
    let _ = std::hint::black_box(cpu);
    baseline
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
                    let cpu = measure_enabled(&host).await;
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
    benchmarks = [MATERIALIZED_METRONOME],
    allocator = std::alloc::System,
);
