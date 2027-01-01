use std::{
    hint::black_box,
    num::{NonZeroU32, NonZeroUsize},
};

use criterion::{BatchSize, BenchmarkId, Criterion};
use kithara::{
    assets::AssetStore,
    audio::mock::TestPcmReader,
    command::When,
    events::TrackId,
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, CurveShape, DeckMixSettingsChange,
        ParameterKnot, PlayError, ResourceConfig, ResourceSrc, SlotGainProgram,
    },
    queue::{Queue, QueueConfig, QueueControl, QueueError, QueueSettings, TrackSource, Transition},
    signal::{AudioSpec, SessionFrame},
    warp::WarpConfig,
};
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    offline::{OfflinePlayer, OfflinePlayerOptions, append_source_loaded},
};
use kithara_test_fixtures::integration_fixtures::benchmark_half;
use num_traits::ToPrimitive;

const RATE: u32 = 44_100;
pub(crate) const WARM_FRAMES: usize = 4096;
/// Frames rendered between a program's submission and its first knot.
pub(crate) const PRELUDE: usize = 529;
/// Decks sounding together in the many-slot case.
pub(crate) const DECKS: usize = 8;

pub(super) async fn loaded_player() -> OfflinePlayer {
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .crossfade_duration(0.0)
            .output_block_frames(NonZeroU32::new(64).expect("nonzero callback size"))
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(64).expect("nonzero quantum"))
                    .build(),
            )
            .build(),
        RATE,
    )
    .await;
    harness.load_config(fixture(&harness)).await;
    let _ = harness.render(WARM_FRAMES).await;
    harness
}

fn fixture(harness: &OfflinePlayer) -> ResourceConfig<TestPools> {
    let spec = AudioSpec::stereo(NonZeroU32::new(RATE).expect("nonzero fixture rate"));
    let TrackSource::Uri(uri) = harness.pcm_deck(Box::new(TestPcmReader::with_pcm(
        spec,
        600.0,
        benchmark_half(),
    ))) else {
        panic!("prepared PCM fixture is a URI")
    };
    ResourceConfig::for_src(ResourceSrc::parse(uri).expect("fixture URI parses"))
        .store(AssetStore::builder(harness.worker().pools().clone()).build())
        .preload_chunks(NonZeroUsize::MIN)
        .audio_buffer_chunks(NonZeroUsize::new(2).expect("nonzero buffer chunks"))
        .build()
}

/// The resident deck and `count - 1` inserted decks, each sounding the fixture.
pub(crate) struct Decks {
    pub(crate) harness: OfflinePlayer,
    slots: Vec<(QueueControl<TestPools>, TrackId)>,
    levels: [f64; 2],
}

impl Decks {
    pub(crate) async fn new(count: usize) -> Self {
        /// Many-slot amplitudes keep the summed decks below the session limiter.
        const MANY_LEVELS: [f64; 2] = [0.125, 0.031_25];
        const SINGLE_LEVELS: [f64; 2] = [1.0, 0.25];

        let harness = loaded_player().await;
        let item = harness
            .with_queue(|queue| queue.current().expect("loaded item").id)
            .await;
        let mut slots = vec![(harness.player().clone(), item)];
        for _ in 1..count {
            let control = harness
                .insert_control(Queue::new(
                    QueueConfig::builder()
                        .prep(harness.resource_prep().clone())
                        .settings(
                            QueueSettings::builder()
                                .crossfade(CrossfadeSettings {
                                    duration: Seconds(0.0),
                                    ..CrossfadeSettings::default()
                                })
                                .build(),
                        )
                        .build(),
                ))
                .await;
            let item = append_source_loaded(
                &harness,
                &control,
                TrackSource::Config(Box::new(fixture(&harness))),
            )
            .await;
            harness
                .run(&control, move |queue| queue.select(item, Transition::None))
                .await
                .expect("select fixture deck");
            slots.push((control, item));
        }
        let decks = Self {
            harness,
            slots,
            levels: if count == 1 {
                SINGLE_LEVELS
            } else {
                MANY_LEVELS
            },
        };
        // Inserted decks start paused and muted and take their level before
        // they sound, so the summed decks never reach the session limiter.
        let mute = |muted| {
            move |queue: &QueueControl<TestPools>| {
                queue
                    .mix(When::Next, DeckMixSettingsChange::Muted(muted))
                    .map(drop)
            }
        };
        for (control, _) in decks.slots.iter().skip(1) {
            decks.until_ready(control, mute(true)).await;
        }
        let start = decks.harness.host().position() + u64::try_from(PRELUDE).expect("prelude");
        for (control, item) in &decks.slots {
            let (item, levels) = (*item, decks.levels);
            decks
                .until_ready(control, move |queue| {
                    queue.gain_program(item, program(levels, start, 1, CurveShape::HOLD))
                })
                .await;
        }
        for (control, _) in decks.slots.iter().skip(1) {
            decks.harness.run(control, QueueControl::play).await;
        }
        let _ = decks.harness.render(WARM_FRAMES).await;
        for (control, _) in decks.slots.iter().skip(1) {
            decks.until_ready(control, mute(false)).await;
        }
        let warm = decks.harness.render(WARM_FRAMES).await;
        let level = decks.sample(decks.levels[1].to_f32().expect("bounded level"));
        let tail = &warm[warm.len() - 128..];
        assert!(
            tail.iter().all(|sample| *sample == level),
            "warm tail {:?} is not {level}",
            &tail[tail.len() - 4..]
        );
        decks
    }

    pub(crate) fn check(&self, output: &[f32], expected: &[f32]) {
        assert_eq!(output, expected);
        assert_eq!(self.harness.metrics().underruns(), 0);
    }

    /// Interleaved output of `frames` program frames on every deck.
    pub(crate) fn oracle(&self, frames: usize, shape: CurveShape) -> Vec<f32> {
        (0..frames)
            .flat_map(|frame| {
                let mut gain = [frame.to_f64().expect("offset") / frames.to_f64().expect("length")];
                shape.process(&mut gain, self.levels);
                [self.sample(gain[0].to_f32().expect("bounded gain")); 2]
            })
            .collect()
    }

    /// Submit a program `PRELUDE` frames ahead and render up to its first knot.
    pub(crate) async fn prepare(&self, frames: usize, shape: CurveShape) {
        let start = self.harness.host().position() + u64::try_from(PRELUDE).expect("prelude");
        self.submit(start, frames, shape).await;
        let _ = self.harness.render(PRELUDE).await;
    }

    /// The fixture sample at `gain`, summed over every deck in deck order.
    fn sample(&self, gain: f32) -> f32 {
        (0..self.slots.len()).fold(0.0, |sum, _| sum + 0.5 * gain)
    }

    /// Submit the same program to every deck.
    pub(crate) async fn submit(&self, start: u64, frames: usize, shape: CurveShape) {
        for (control, item) in &self.slots {
            let program = program(self.levels, start, frames, shape);
            let item = *item;
            self.harness
                .run(control, move |queue| queue.gain_program(item, program))
                .await
                .expect("reachable output curve");
        }
    }

    /// Retry a control call across rendered blocks until the deck has published.
    async fn until_ready(
        &self,
        control: &QueueControl<TestPools>,
        call: impl Fn(&QueueControl<TestPools>) -> Result<(), QueueError> + Copy + Send + 'static,
    ) {
        for _ in 0..64 {
            match self.harness.run(control, move |queue| call(queue)).await {
                Ok(()) => return,
                Err(QueueError::Play(PlayError::NotReady)) => {
                    let _ = self.harness.render(64).await;
                }
                Err(error) => panic!("deck control refused: {error}"),
            }
        }
        panic!("deck never published");
    }
}

/// One program from `levels[0]` at `start` to `levels[1]` after `frames`.
fn program(levels: [f64; 2], start: u64, frames: usize, shape: CurveShape) -> SlotGainProgram {
    let end = start + u64::try_from(frames).expect("curve length");
    let knot = |at: u64, value, shape| {
        ParameterKnot::new(
            SessionFrame::new(i64::try_from(at).expect("gain frame")),
            value,
            shape,
        )
        .expect("gain knot")
    };
    SlotGainProgram::new(vec![
        knot(start, levels[0], shape),
        knot(end, levels[1], CurveShape::HOLD),
    ])
    .expect("prepared gain program")
}

/// Shape matrix shared by the Criterion and native registrations.
pub(crate) fn shapes() -> [(&'static str, CurveShape); 3] {
    [
        ("hold", CurveShape::HOLD),
        ("linear", CurveShape::LINEAR),
        ("cubic", CurveShape::cubic(0.0, 1.0).expect("S shape")),
    ]
}

/// Complete slot-output matrix: shape, short and long programs, one or many decks.
pub(super) fn matrix(c: &mut Criterion) {
    let rt = super::make_runtime();
    for count in [1, DECKS] {
        let decks = rt.block_on(Decks::new(count));
        {
            let mut group = c.benchmark_group("slot_gain_curves");
            group.sample_size(20);
            let cases: Vec<_> = if count == 1 {
                shapes()
                    .into_iter()
                    .flat_map(|(name, shape)| {
                        [13, 256].map(|frames| (format!("render_{name}_{frames}"), shape, frames))
                    })
                    .collect()
            } else {
                shapes()
                    .into_iter()
                    .map(|(name, shape)| (format!("decks_{DECKS}_{name}_256"), shape, 256))
                    .collect()
            };
            for (id, shape, frames) in cases {
                let oracle = decks.oracle(frames, shape);
                group.bench_function(BenchmarkId::new("case", id), |b| {
                    let mut last = Vec::new();
                    b.iter_batched(
                        || rt.block_on(decks.prepare(frames, shape)),
                        |()| {
                            last = rt.block_on(decks.harness.render(frames));
                            black_box(&last);
                        },
                        BatchSize::PerIteration,
                    );
                    decks.check(&last, &oracle);
                });
            }
            group.finish();
        }
        rt.block_on(decks.harness.close());
    }
}

pub(crate) async fn gain_window(harness: &OfflinePlayer, item: TrackId, target: f64) -> Vec<f32> {
    let start = harness.host().position() + 529;
    let program = SlotGainProgram::new(
        [(start, 1.0), (start + 128, target)]
            .into_iter()
            .map(|(at, value)| {
                ParameterKnot::new(
                    SessionFrame::new(i64::try_from(at).expect("gain frame")),
                    value,
                    CurveShape::cubic(0.0, 1.0).expect("S shape"),
                )
                .expect("gain knot")
            })
            .collect(),
    )
    .expect("prepared gain program");
    harness
        .with_queue(move |queue| queue.gain_program(item, program))
        .await
        .expect("reachable output curve");
    harness.render(1024).await
}

pub(super) fn host_curve(c: &mut Criterion) {
    let rt = super::make_runtime();
    let harness = rt.block_on(loaded_player());
    let item = rt.block_on(harness.with_queue(|queue| queue.current().expect("loaded item").id));
    let expected: Vec<_> = (0..1024_u16)
        .flat_map(|at| {
            let gain = match at {
                0..529 => 1.0,
                529..657 => {
                    let time = f64::from(at - 529) / 128.0;
                    1.0 - 0.75 * (3.0 * time * time - 2.0 * time * time * time)
                }
                _ => 0.25,
            };
            [0.5 * gain.to_f32().expect("bounded amplitude"); 2]
        })
        .collect();
    let mut last = Vec::new();
    {
        let mut group = c.benchmark_group("slot_gain_curves");
        group.sample_size(20);
        group.bench_function(BenchmarkId::new("case", "public_host_cubic_1024"), |b| {
            b.iter_batched(
                || {
                    rt.block_on(async {
                        harness.seek(0.0).await;
                        let _ = harness.render(WARM_FRAMES).await;
                        let warm = gain_window(&harness, item, 1.0).await;
                        assert!(warm[warm.len() - 128..].iter().all(|sample| *sample == 0.5));
                    });
                },
                |()| {
                    last = rt.block_on(gain_window(&harness, item, 0.25));
                    black_box(&last);
                },
                BatchSize::PerIteration,
            );
            assert_eq!(last, expected);
        });
        group.finish();
    }
    rt.block_on(harness.close());
}

pub(super) fn gain_shape(c: &mut Criterion) {
    let shape = CurveShape::cubic(0.0, 1.0).expect("S shape");
    let mut group = c.benchmark_group("slot_gain_curves");
    group.sample_size(20);
    for frames in [13_u16, 256] {
        let positions: Vec<_> = (256 - frames..256)
            .map(|at| f64::from(at) / 256.0)
            .collect();
        let expected: Vec<_> = positions
            .iter()
            .map(|&time| 3.0 * time * time - 2.0 * time * time * time)
            .collect();
        let mut last = vec![0.0; usize::from(frames)];
        group.bench_function(
            BenchmarkId::new("case", format!("shape_cubic_{frames}")),
            |b| {
                b.iter(|| {
                    last.copy_from_slice(black_box(&positions));
                    shape.process(&mut last, [0.0, 1.0]);
                    black_box(&last);
                });
                assert_eq!(last, expected);
            },
        );
    }
    group.finish();
}
