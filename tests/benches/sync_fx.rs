use std::{
    fs::OpenOptions,
    io::Write,
    num::{NonZeroU32, NonZeroUsize},
    path::PathBuf,
};

use criterion::{Criterion, Throughput};
use kithara::{
    analysis::BeatGridModel,
    effects::{
        Ceiling, LimiterConfig,
        delay::{DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass},
    },
    host::{HostConfig, HostSettings, api::Tempo},
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
    },
    platform::{
        sync::{Arc, Mutex},
        time::{Duration, sleep, timeout},
        tokio::{
            self,
            runtime::{Builder, Runtime},
        },
    },
    play::{
        DeckFxChange, DeckMixerConfig, FxMix, PlayWorker, PlayWorkerConfig, Position, ResourcePrep,
        TrackSettings, TrackStatus as PlaybackStatus, WarpControls,
    },
    queue::{Queue, QueueConfig, TrackSource, TrackStatus},
    warp::{Pitch, WarpConfig},
};
use kithara_command::When;
use kithara_integration_tests::{
    bufpool_ext::pools,
    grid::{Start, analysed_grid},
    memory_asset_store,
    offline::{
        OfflineHostHarness,
        linked::{LinkObservation, ObservedFactory},
    },
};
use kithara_render::bridge::DeckSnapshot;
use kithara_test_fixtures::assets::{rhythm_wav_house_124_aligned, rhythm_wav_techno_132_aligned};

const RATE: u32 = 48_000;
const BLOCK: usize = 512;
// Cover three 140 BPM bars, including the phase-aligned entry.
const FRAMES: usize = BLOCK * 512;
const IDENTITY: &str = "allocator_sync_fx/offline_sync2_keylock_delay";
const TRACKS: [&str; 2] = [
    "rhythm_wav_house_124_aligned",
    "rhythm_wav_techno_132_aligned",
];

struct Prepared {
    runtime: Runtime,
    paths: [PathBuf; 2],
    grids: [BeatGridModel; 2],
}

fn prepare() -> Prepared {
    Prepared {
        runtime: Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("benchmark runtime"),
        paths: [
            rhythm_wav_house_124_aligned(),
            rhythm_wav_techno_132_aligned(),
        ]
        .map(|asset| asset.path().expect("fixture file")),
        grids: TRACKS.map(analysed_grid),
    }
}

impl Prepared {
    fn run(&self) {
        self.runtime.block_on(self.cycle());
    }

    async fn cycle(&self) {
        let pools = pools();
        let rate = NonZeroU32::new(RATE).expect("output rate");
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
        let settings = HostSettings::builder()
            .sample_rate(rate)
            .tempo(Tempo::new(140.0).expect("host tempo"))
            .build();
        let trajectory = settings.trajectory();
        let host = OfflineHostHarness::layered(
            HostConfig::offline(pools.clone())
                .settings(settings)
                .limiter(
                    LimiterConfig::builder()
                        .ceiling(Ceiling::try_from(0.25).expect("limiter ceiling"))
                        .build(),
                )
                .max_block_frames(
                    NonZeroU32::new(u32::try_from(BLOCK).expect("block count")).expect("block"),
                )
                .build(),
            None,
            |core| LinkedHost::new(LinkedHostConfig::builder().inner(core).build()),
        )
        .await
        .expect("offline linked Host");
        let _ = host.render(BLOCK).await;
        let mut decks = Vec::new();
        for (path, grid) in self.paths.iter().zip(&self.grids) {
            let observation = Arc::new(Mutex::new(LinkObservation {
                mixer: Some(DeckSnapshot::default()),
                ..LinkObservation::default()
            }));
            let delay = FeedbackDelay::new(
                FeedbackDelayConfig::builder()
                    .sample_rate(rate)
                    .capacity(NonZeroUsize::new(512).expect("delay capacity"))
                    .time(DelayTime::checked(128.0).expect("delay frames"))
                    .feedback(Feedback::checked(0.5).expect("feedback"))
                    .high_pass(FeedbackHighPass::MIN)
                    .build(),
                &pools,
            )
            .expect("delay");
            let queue = Queue::new(
                QueueConfig::with_factory(LinkedFactory::new(
                    LinkedConfig::builder()
                        .inner(ObservedFactory::new(observation.clone()))
                        .trajectory(trajectory.clone())
                        .build(),
                ))
                .mixer(
                    DeckMixerConfig::builder()
                        .sample_rate(rate)
                        .eq_bands(1)
                        .build(),
                )
                .fx(vec![Box::new(delay)])
                .track(
                    TrackSettings::builder()
                        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
                        .build(),
                )
                .should_autoplay(false)
                .store(memory_asset_store())
                .prep(
                    ResourcePrep::builder()
                        .worker(worker.clone())
                        .block_on_underrun(true)
                        .warp(
                            WarpConfig::builder()
                                .render_quantum_frames(
                                    NonZeroUsize::new(128).expect("Warp quantum"),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
            );
            let deck = host
                .insert_linked(queue, observation)
                .await
                .expect("linked deck");
            let control = deck.control().clone();
            let path = path.to_str().expect("fixture path").to_owned();
            let cue = Position::try_from_secs_f64(Start::bar(0).seconds(Some(grid)))
                .expect("covered downbeat cue");
            let id = host
                .run(move || control.append_at(TrackSource::Uri(path), cue))
                .await
                .expect("append fixture");
            decks.push((deck, id));
        }
        timeout(Duration::from_secs(5), async {
            loop {
                let controls: Vec<_> = decks
                    .iter()
                    .map(|(deck, _)| deck.control().clone())
                    .collect();
                host.with(move |_| {
                    for control in controls {
                        control.tick().expect("queue tick");
                    }
                })
                .await;
                if decks.iter().all(|(deck, id)| {
                    let track = deck.track(*id).expect("queued track");
                    assert!(
                        !matches!(track.status, TrackStatus::Failed(_)),
                        "fixture load failed"
                    );
                    matches!(track.status, TrackStatus::Loaded | TrackStatus::Consumed)
                        && deck.current().is_some_and(|entry| entry.id == *id)
                }) {
                    break;
                }
                if decks.iter().all(|(deck, id)| {
                    deck.track(*id).is_some_and(|track| {
                        matches!(track.status, TrackStatus::Loaded | TrackStatus::Consumed)
                    })
                }) {
                    let _ = host.render(BLOCK).await;
                }
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("local decks load");
        for ((deck, id), grid) in decks.iter().zip(&self.grids) {
            host.send(LinkedHostCommand::Grid {
                deck: deck.id(),
                answer: GridAnswer {
                    item: *id,
                    model: Ok(grid.clone()),
                },
            })
            .await
            .expect("deliver prepared grid");
            host.send(LinkedHostCommand::Sync {
                deck: deck.id(),
                on: true,
            })
            .await
            .expect("enable SYNC");
            let control = deck.control().clone();
            host.run(move || {
                control.set_eq_gain(0, 3.0).expect("active EQ");
                control
                    .fx(
                        When::Next,
                        vec![
                            DeckFxChange::Power { unit: 0, on: true },
                            DeckFxChange::Mix {
                                unit: 0,
                                value: FxMix::MAX,
                            },
                        ],
                    )
                    .expect("active FX");
                control.play();
            })
            .await;
        }
        let mut energy = 0.0_f64;
        for block in 0..FRAMES / BLOCK {
            if block == FRAMES / BLOCK / 2 {
                let controls: Vec<_> = decks
                    .iter()
                    .map(|(deck, _)| deck.control().clone())
                    .collect();
                host.run(move || {
                    for control in controls {
                        control.pause();
                        control.play();
                    }
                })
                .await;
            }
            let pcm = host.render(BLOCK).await;
            assert!(pcm.iter().all(|sample| sample.is_finite()));
            energy += pcm
                .iter()
                .map(|sample| f64::from(sample.abs()))
                .sum::<f64>();
            for (deck, _) in &decks {
                let control = deck.control().clone();
                host.run(move || control.tick())
                    .await
                    .expect("publish observations");
            }
        }
        assert!(energy > 0.0, "active decks must produce non-silent PCM");
        for (deck, id) in &decks {
            let track = deck.track_snapshot(*id).expect("consumed track");
            assert!(matches!(track.track.status, PlaybackStatus::Playing { .. }));
            assert!(
                (track.track.speed - 1.0).abs() > 0.01,
                "non-unity DSP must run"
            );
            deck.observe(|observation| {
                let mixer = observation.mixer.as_ref().expect("mixer observation");
                assert!(mixer.fx[0].mix.value().is_some_and(|mix| mix > 0.0));
                assert!(mixer.eq.gain(0).is_some_and(|gain| f32::from(gain) > 1.0));
                assert_eq!(mixer.metrics.underruns(), 0);
                assert_eq!(mixer.metrics.decode_errors(), 0);
                assert_eq!(mixer.metrics.event_overflows(), 0);
            });
        }
        drop(decks);
        host.close().await;
        tokio::task::spawn_blocking(move || worker.shutdown_and_join())
            .await
            .expect("worker teardown joins")
            .expect("owned worker closes");
    }
}

fn observe(prepared: Prepared) {
    if let Some(path) = std::env::var_os("KITHARA_BENCH_OBSERVATIONS") {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("observations");
        serde_json::to_writer(
            &mut file,
            &serde_json::json!({
                "identity": IDENTITY,
                "observation": {
                    "timing": {
                        "policy": ALLOCATOR_POLICY,
                        "inner_backend": ALLOCATOR_POLICY,
                    }
                }
            }),
        )
        .expect("allocator identity");
        file.write_all(b"\n").expect("observation newline");
    }
    drop(prepared);
}

#[metabench::benchmark(SYNC_FX, "allocator_sync_fx", "offline_sync2_keylock_delay", gungraun_setup = prepare, gungraun_teardown = observe)]
fn full_cycle(prepared: Prepared) -> Prepared {
    prepared.run();
    prepared
}

fn criterion_benchmarks(c: &mut Criterion) {
    let prepared = prepare();
    let mut group = c.benchmark_group(SYNC_FX.group_name());
    group.sample_size(10);
    group.throughput(Throughput::Elements(
        u64::try_from(FRAMES).expect("frame count"),
    ));
    group.bench_function(SYNC_FX.benchmark_name(), |b| b.iter(|| prepared.run()));
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [SYNC_FX],
    allocator = BenchAllocator
);
