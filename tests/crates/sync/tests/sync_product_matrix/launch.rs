use std::{num::NonZeroU32, ops::Range};

use kithara::{
    command::{Refused, When},
    dsp::param::SmootherConfig,
    events::TrackId,
    host::{HostCommand, HostOwned, HostSettingsChange},
    platform::tokio::task::spawn_blocking,
    play::{CrossfadeLength::Seconds, CrossfadeSettings, DeckMixerConfig, PlayError},
    queue::{QueueCommand, QueueSettings, Transition},
    warp::{MapPosition, WarpConfig},
};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, offline::asset_source, waits::wait_for_loader_done,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::wait_until;

use super::{consumed::Capture, imports::*};

const RATE: u32 = 44_100;
const FIRST: usize = 4096;
const WARM: usize = FIRST + 512;
const START: usize = WARM + 4096 + 17;
const END: usize = START + 512;

fn frame(value: usize) -> SessionFrame {
    SessionFrame::new(i64::try_from(value).expect("bounded session frame"))
}

fn source_config(source: ResourceSrc, frames: usize) -> ResourceConfig<TestPools> {
    let chunks = frames.div_ceil(512).max(12);
    ResourceConfig::for_src(source)
        .store(memory_asset_store())
        .maybe_preload_chunks(NonZeroUsize::new(chunks))
        .maybe_audio_buffer_chunks(NonZeroUsize::new(chunks + 4))
        .build()
}

struct Fixture {
    host: OfflineHostHarness<TestPools>,
    decks: Vec<HostOwned<Queue<TestPools>>>,
    items: Vec<TrackId>,
    tap: TapProbe,
    start_baseline: usize,
    _trace: usdt_trace::Scope,
}

impl Fixture {
    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn new(count: usize, window: Range<usize>, maximum: u32) -> Self {
        assert!((1..=3).contains(&count));
        let prepared_frames = window.len().checked_sub(FIRST).expect("sounding window");
        let trace = usdt_trace::scope();
        let start_baseline = stream_starts();
        let preload_baseline = preloaded_frames().len();
        let pools = pools();
        let host = OfflineHostHarness::new(
            HostConfig::offline(pools.clone())
                .max_block_frames(NonZeroU32::new(maximum).expect("block size"))
                .settings(
                    HostSettings::builder()
                        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
                        .build(),
                )
                .build(),
        )
        .await
        .expect("offline product Host");
        if window.start != 0 {
            let silence = host.render(window.start).await;
            assert!(silence.iter().all(|sample| *sample == 0.0));
        }
        let tap = host
            .attach_tap(Tap::Master, window.len() * 2)
            .await
            .expect("bounded master capture");
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
        let mut decks = Vec::new();
        let mut items = Vec::new();
        for asset in [
            assets::fixed_constant_wav_cd_fifth_1323000(),
            assets::fixed_constant_wav_cd_three_tenths_1323000(),
            assets::fixed_constant_wav_cd_tenth_1323000(),
        ]
        .into_iter()
        .take(count)
        {
            let queue = Queue::new(
                QueueConfig::builder()
                    .prep(
                        ResourcePrep::builder()
                            .worker(worker.clone())
                            .warp(
                                WarpConfig::builder()
                                    .render_quantum_frames(
                                        NonZeroUsize::new(512).expect("render quantum"),
                                    )
                                    .build(),
                            )
                            .build(),
                    )
                    .mixer(
                        DeckMixerConfig::builder()
                            .declick(SmootherConfig {
                                smooth_seconds: 0.0,
                                ..SmootherConfig::default()
                            })
                            .build(),
                    )
                    .settings(
                        QueueSettings::builder()
                            .crossfade(CrossfadeSettings {
                                duration: Seconds(0.0),
                                ..CrossfadeSettings::default()
                            })
                            .build(),
                    )
                    .build(),
            );
            let deck = host.insert(queue).await.expect("resident queue");
            if decks.is_empty() {
                assert_eq!(host.render(1).await, [0.0, 0.0]);
            }
            let source = source_config(
                ResourceSrc::parse(asset_source(&asset)).expect("local PCM source"),
                prepared_frames,
            );
            let control = deck.control().clone();
            let item = host
                .run(move || control.append(source))
                .await
                .expect("append paused candidate");
            hang_tick!(format!("prepare candidate {item:?}"));
            wait_for_loader_done(deck.control(), item, __hang_detector.remaining())
                .await
                .expect("prepared candidate");
            decks.push(deck);
            items.push(item);
        }
        wait_until(
            __hang_detector.remaining(),
            "prepared PCM frontiers",
            || {
                let history = preloaded_frames();
                let prepared = &history[preload_baseline..];
                prepared.len() == count
                    && prepared.iter().all(|frames| {
                        *frames >= u64::try_from(prepared_frames).expect("capture size")
                    })
            },
        )
        .await
        .expect("all resident lanes prepared the complete capture window");
        Self {
            host,
            decks,
            items,
            tap,
            start_baseline,
            _trace: trace,
        }
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn append_candidate(&mut self, source: ResourceConfig<TestPools>) -> TrackId {
        let control = self.decks[0].control().clone();
        let item = self
            .host
            .run(move || control.append(source))
            .await
            .expect("append to sounding queue");
        hang_tick!(format!("load candidate {item:?}"));
        assert_eq!(
            self.decks[0].control().current().map(|entry| entry.id),
            Some(self.items[0])
        );
        self.items.push(item);
        item
    }

    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn capture(mut self, block: usize) -> Take {
        const TEMPO_AT: usize = WARM + 2048 + 23;

        let axis = self.host.session_grid().await.axis();
        self.host
            .send(HostCommand::Configure(
                HostSettingsChange::Tempo(Tempo::new(60.0).expect("tempo target")),
                When::At(frame(TEMPO_AT)),
            ))
            .await
            .expect("fixed tempo frame admitted");
        while self.host.position() < u64::try_from(END).expect("end frame") {
            let remaining = END - usize::try_from(self.host.position()).expect("cursor");
            hang_tick!(format!("render {} through {END}", self.host.position()));
            self.host.render(block.min(remaining)).await;
        }
        let samples = self.tap.drain();
        assert_eq!(self.tap.drops(), 0);
        assert_eq!(samples.len(), (END - WARM) * 2);
        let grid = self.host.session_grid().await;
        assert_eq!(grid.axis(), axis, "launch preserves the output epoch");
        assert_eq!(
            stream_starts() - self.start_baseline,
            1,
            "launch never restarts the stream"
        );
        let mut expected = HostSettings::builder()
            .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
            .build()
            .trajectory();
        expected
            .push(frame(TEMPO_AT), Tempo::new(60.0).expect("tempo target"))
            .expect("independent owner trajectory accepts the exact tempo frame");
        let expected: f64 = expected.beat_at(frame(END)).into();
        let actual = super::binding::grid_beat_at(&grid, MapPosition::Session(frame(END)))
            .expect("published Host beat");
        assert_eq!(actual, expected, "tempo changes at its exact frame");
        let events = usdt_trace::events();
        let mut onsets = Vec::new();
        let mut consumed = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let capture = Capture::from_events(u64::from(*item), RATE, &events)
                .expect("actual consumed source geometry");
            if index == 0 {
                consumed = coordinates(&capture, WARM..END);
            } else {
                let first = capture
                    .first_frame()
                    .map(|frame| usize::try_from(frame).expect("nonnegative onset"));
                if let Some(first) = first {
                    assert_eq!(coordinates(&capture, first..END).first(), Some(&0));
                }
                onsets.push(first);
            }
        }
        let take = Take {
            samples,
            consumed,
            onsets,
        };
        Self::close(self).await;
        take
    }

    async fn close(self) {
        drop(self.decks);
        self.host.close().await;
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn play(&self, deck: usize, at: When<SessionFrame>) {
        let ticket = self.decks[deck]
            .control()
            .post(QueueCommand::Play { at })
            .expect("post public Play");
        hang_tick!(format!("admit deck {deck} at {at:?}"));
        let deadline = Instant::now() + __hang_detector.remaining();
        let answer = spawn_blocking(move || ticket.wait_until(deadline))
            .await
            .expect("owner admission joins");
        assert!(matches!(answer, Ok(Ok(_))), "public Play is admitted");
    }

    #[kithara_test_utils::kithara::hang_watchdog]
    async fn post(
        &self,
        command: QueueCommand<TestPools>,
    ) -> Result<(), Refused<kithara::queue::QueueError>> {
        let control = self.decks[0].control().clone();
        let remaining = __hang_detector.remaining();
        self.host
            .run(move || {
                control
                    .post(command)
                    .expect("post public Queue command")
                    .wait_until(Instant::now() + remaining)
                    .ok()
                    .expect("Queue admission answers")
                    .map(drop)
            })
            .await
    }

    async fn warm(&mut self, base: usize) {
        const SEATED: usize = 2048;

        let prepared = usize::try_from(self.host.position()).expect("prepared cursor");
        let silent = self.host.render(base + SEATED - prepared).await;
        assert!(silent.iter().all(|sample| *sample == 0.0));
        self.host.run(|| ()).await;
        for (deck, item) in self.decks.iter().zip(&self.items) {
            assert_eq!(deck.control().current().map(|entry| entry.id), Some(*item));
        }
        self.play(0, When::At(frame(base + FIRST))).await;
        let samples = self.host.render(WARM - SEATED).await;
        assert!(samples.iter().any(|sample| *sample != 0.0));
        assert_eq!(self.tap.drain().len(), WARM * 2);
        assert_eq!(stream_starts() - self.start_baseline, 1);
        let incumbent =
            Capture::for_track(u64::from(self.items[0]), RATE).expect("incumbent consumed source");
        assert_eq!(
            incumbent.first_frame(),
            Some(i64::from(frame(base + FIRST)))
        );
    }
}

fn stream_starts() -> usize {
    usdt_trace::events()
        .iter()
        .filter(|event| event.target == "kithara_host_probe" && event.probe == "start_stream")
        .count()
}

fn preloaded_frames() -> Vec<u64> {
    usdt_trace::events()
        .iter()
        .filter(|event| event.target == "kithara_render_probe" && event.probe == "finish_preload")
        .map(|event| event.field("frames").expect("prepared frame count"))
        .collect()
}

fn coordinates(capture: &Capture, range: Range<usize>) -> Vec<u128> {
    let intervals = capture
        .covered(i64::from(frame(range.start))..i64::from(frame(range.end)))
        .expect("unbroken incumbent consumption");
    let mut positions = Vec::new();
    for (start, interval) in intervals {
        let start = usize::try_from(start).expect("nonnegative session frame");
        let end = start + usize::try_from(interval.source.output_frames()).expect("span size");
        for at in start.max(range.start)..end.min(range.end) {
            let (numerator, denominator) = interval
                .source
                .source_ratio_at(u64::try_from(at - start).expect("span offset"))
                .expect("consumed source position");
            assert_eq!(numerator % denominator, 0, "unity-speed PCM fixture");
            positions.push(numerator / denominator);
        }
    }
    assert_eq!(positions.len(), range.len());
    positions
}

struct Take {
    samples: Vec<f32>,
    consumed: Vec<u128>,
    onsets: Vec<Option<usize>>,
}

fn first_difference(control: &Take, actual: &Take) -> Option<usize> {
    assert_eq!(actual.consumed, control.consumed, "incumbent source spans");
    pcm_difference(&control.samples, &actual.samples, WARM)
}

fn pcm_difference(control: &[f32], actual: &[f32], first: usize) -> Option<usize> {
    assert_eq!(actual.len(), control.len());
    control
        .as_chunks::<2>()
        .0
        .iter()
        .zip(actual.as_chunks::<2>().0)
        .position(|(control, actual)| {
            control
                .iter()
                .zip(actual)
                .any(|(control, actual)| control.to_bits() != actual.to_bits())
        })
        .map(|offset| first + offset)
}

async fn take(block: usize, count: usize, starts: [Option<usize>; 2]) -> Take {
    let mut fixture = Fixture::new(count, 0..END, 512).await;
    fixture.warm(0).await;
    for (deck, at) in (1..=2).zip(starts) {
        if let Some(at) = at {
            fixture.play(deck, When::At(frame(at))).await;
        }
    }
    fixture.capture(block).await
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::blocks_128(128)]
#[case::blocks_512(512)]
async fn prepared_queue_play_enters_on_its_shared_output_frame(#[case] block: usize) {
    let control = take(block, 2, [None, None]).await;
    let actual = take(block, 2, [Some(START), None]).await;
    assert_eq!(first_difference(&control, &actual), Some(START));
    let late = (START / 512 + 1) * 512;
    let shifted = take(block, 2, [Some(late), None]).await;
    assert_eq!(first_difference(&control, &shifted), Some(late));
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn prepared_queues_from_different_passes_share_their_start_frame() {
    let actual = {
        let mut fixture = Fixture::new(3, 0..END, 512).await;
        fixture.warm(0).await;
        fixture.play(1, When::At(frame(START))).await;
        fixture.host.run(|| ()).await;
        fixture.play(2, When::At(frame(START))).await;
        fixture.capture(512).await
    };
    assert_eq!(actual.onsets, [Some(START), Some(START)]);
    let first_only = take(512, 3, [Some(START), None]).await;
    let second_only = take(512, 3, [None, Some(START)]).await;
    assert_eq!(first_difference(&first_only, &actual), Some(START));
    assert_eq!(first_difference(&second_only, &actual), Some(START));
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn loading_candidates_and_a_distant_append_preserve_the_sounding_queue() {
    let control = take(512, 1, [None, None]).await;
    let actual = {
        let mut fixture = Fixture::new(1, 0..END, 512).await;
        fixture.warm(0).await;
        let helper = TestServerHelper::new().await;
        let candidate = assets::fixed_constant_wav_cd_three_tenths_1323000();
        let gate = helper.register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(candidate.bytes().to_vec()),
                content_type: Some(candidate.entry().content_type),
            },
            delivery: Delivery::Gated { after_bytes: 0 },
        });
        let loading_frame = fixture.host.position();
        let next = fixture
            .append_candidate(
                ResourceConfig::for_src(
                    ResourceSrc::parse(gate.child_url("candidate.wav").as_str())
                        .expect("gated source URI"),
                )
                .downloader(helper.modeled_downloader())
                .store(memory_asset_store())
                .maybe_preload_chunks(NonZeroUsize::new(12))
                .maybe_audio_buffer_chunks(NonZeroUsize::new(16))
                .build(),
            )
            .await;
        gate.wait_until_body_reached().await;
        for _ in 0..2 {
            assert!(matches!(
                fixture.decks[0]
                    .control()
                    .track(next)
                    .map(|entry| entry.status),
                Some(TrackStatus::Pending | TrackStatus::Loading | TrackStatus::Slow)
            ));
            let _ = fixture.host.render(128).await;
            assert!(matches!(
                fixture.decks[0]
                    .control()
                    .track(next)
                    .map(|entry| entry.status),
                Some(TrackStatus::Pending | TrackStatus::Loading | TrackStatus::Slow)
            ));
        }
        assert!(
            fixture.host.position() > loading_frame,
            "loading acceptance must retain PCM rendered while the candidate is pending"
        );
        assert!(
            gate.body_reached() > 0 && !gate.body_released(),
            "candidate source remains gated"
        );
        gate.release_body();
        wait_for_loader_done(
            fixture.decks[0].control(),
            next,
            __hang_detector.remaining(),
        )
        .await
        .expect("candidate finishes loading after the sounding window");
        let distant = fixture
            .append_candidate(source_config(
                ResourceSrc::parse(asset_source(&assets::fixed_constant_wav_cd_tenth_1323000()))
                    .expect("local PCM source"),
                END - FIRST,
            ))
            .await;
        wait_for_loader_done(
            fixture.decks[0].control(),
            distant,
            __hang_detector.remaining(),
        )
        .await
        .expect("distant candidate finishes loading");
        let order: Vec<_> = fixture.decks[0]
            .control()
            .tracks()
            .iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(order, [fixture.items[0], next, distant]);
        fixture.capture(512).await
    };
    assert_eq!(first_difference(&control, &actual), None);
    assert_eq!(
        actual.onsets,
        [None, None],
        "loading assigns no sounding interval"
    );
}

/// Session bars at 120 BPM in 4/4 on the 44.1 kHz fixture axis, numbered from one.
const BAR_32: usize = 2_734_200;
const BAR_33: usize = 2_822_400;
const BAR_35: usize = 2_998_800;
const BAR_CAPTURE_END: usize = BAR_35 + 512;

struct QueueLaunchTake {
    samples: Vec<f32>,
    incumbent: Capture,
    candidate: Capture,
    incumbent_current_before: bool,
}

#[kithara_test_utils::kithara::hang_watchdog]
async fn render_partitioned(fixture: &Fixture, frames: usize, block: usize) {
    let frames = u64::try_from(frames).expect("bounded render window");
    let block = NonZeroU32::new(u32::try_from(block).expect("native block size"))
        .expect("nonzero native block");
    assert_eq!(
        fixture.host.render_forward_with_block(frames, block).await,
        frames
    );
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn same_queue_take(launch: bool, block: usize) -> QueueLaunchTake {
    const BAR_34: usize = 2_910_600;

    let (take, closing) = {
        let mut fixture = Fixture::new(1, BAR_32..BAR_CAPTURE_END, 1024).await;
        fixture.warm(BAR_32).await;
        let axis = fixture.host.session_grid().await.axis();
        render_partitioned(&fixture, BAR_33 - (BAR_32 + WARM), block).await;
        assert_eq!(
            fixture.host.position(),
            u64::try_from(BAR_33).expect("bar 33")
        );
        let candidate = fixture
            .append_candidate(source_config(
                ResourceSrc::parse(asset_source(
                    &assets::fixed_constant_wav_cd_three_tenths_1323000(),
                ))
                .expect("candidate PCM source"),
                END - FIRST,
            ))
            .await;
        wait_for_loader_done(
            fixture.decks[0].control(),
            candidate,
            __hang_detector.remaining(),
        )
        .await
        .expect("candidate is prepared without consuming output frames");
        assert_eq!(
            fixture.host.position(),
            u64::try_from(BAR_33).expect("bar 33")
        );
        if launch {
            let admitted = fixture
                .post(QueueCommand::Next {
                    transition: Transition::None,
                    at: When::At(frame(BAR_35)),
                })
                .await;
            admitted.expect("exact public Next is admitted");
            let answer = fixture
                .post(QueueCommand::Next {
                    transition: Transition::None,
                    at: When::At(frame(BAR_33 - 1)),
                })
                .await;
            assert!(
                matches!(
                    answer,
                    Err(Refused::Owner(kithara::queue::QueueError::Play(
                        PlayError::Late
                    )))
                ),
                "late Next preserves the already accepted bar-35 transition: {answer:?}"
            );
        }
        render_partitioned(&fixture, BAR_34 - BAR_33, block).await;
        let current = fixture.decks[0].control().current().map(|entry| entry.id);
        let distant_source = source_config(
            ResourceSrc::parse(asset_source(&assets::fixed_constant_wav_cd_tenth_1323000()))
                .expect("distant PCM source"),
            END - FIRST,
        );
        let control = fixture.decks[0].control().clone();
        let distant = fixture
            .host
            .run(move || control.append(distant_source))
            .await
            .expect("append beyond the chosen successor");
        wait_for_loader_done(
            fixture.decks[0].control(),
            distant,
            __hang_detector.remaining(),
        )
        .await
        .expect("distant source prepared");
        if launch {
            assert!(matches!(
                fixture.decks[0]
                    .control()
                    .track(distant)
                    .map(|entry| entry.status),
                Some(TrackStatus::Loaded)
            ));
            let answer = fixture
                .post(QueueCommand::Next {
                    transition: Transition::None,
                    at: When::At(frame(BAR_35 + 512)),
                })
                .await;
            assert!(
                matches!(
                    answer,
                    Err(Refused::Owner(kithara::queue::QueueError::Play(
                        PlayError::NotReady
                    )))
                ),
                "another prepared successor cannot replace the accepted bar-35 transition: {answer:?}"
            );
        }
        assert_eq!(
            fixture.decks[0].control().current().map(|entry| entry.id),
            current
        );
        let incumbent_current_before = current == Some(fixture.items[0]);
        render_partitioned(&fixture, BAR_CAPTURE_END - BAR_34, block).await;
        let samples = fixture.tap.drain();
        assert_eq!(fixture.tap.drops(), 0);
        assert_eq!(samples.len(), (BAR_CAPTURE_END - (BAR_32 + WARM)) * 2);
        let grid = fixture.host.session_grid().await;
        assert_eq!(grid.axis(), axis, "navigation preserves the output epoch");
        assert_eq!(stream_starts() - fixture.start_baseline, 1);
        assert_eq!(
            super::binding::grid_beat_at(&grid, MapPosition::Session(frame(BAR_35)))
                .expect("fixed session bar"),
            136.0,
            "bar 35 is beat 136 on the shared session axis"
        );
        let events = usdt_trace::events();
        let incumbent = Capture::from_events(u64::from(fixture.items[0]), RATE, &events)
            .expect("incumbent native source spans");
        let candidate = Capture::from_events(u64::from(candidate), RATE, &events)
            .expect("candidate native source spans");
        assert_eq!(
            Capture::from_events(u64::from(distant), RATE, &events)
                .expect("distant native source spans")
                .first_frame(),
            None,
            "a distant append never starts itself"
        );
        for capture in [&incumbent, &candidate] {
            // The incumbent ends at the transition and the candidate starts there.
            let range = match capture.first_frame() {
                Some(first) if first == i64::from(frame(BAR_35)) => BAR_35..BAR_CAPTURE_END,
                Some(_) => BAR_32 + WARM..if launch { BAR_35 } else { BAR_CAPTURE_END },
                None => continue,
            };
            for interval in capture
                .covered(i64::from(frame(range.start))..i64::from(frame(range.end)))
                .expect("complete sounding partition")
                .values()
            {
                assert!(
                    interval.source.output_frames() <= u64::try_from(block).expect("native block"),
                    "real consumed spans follow the requested callback partition"
                );
            }
        }
        let take = QueueLaunchTake {
            samples,
            incumbent,
            candidate,
            incumbent_current_before,
        };
        (take, Fixture::close(fixture))
    };
    closing.await;
    take
}

#[kithara::test(native, tokio, multi_thread, timeout(Long))]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::blocks_128(128)]
#[case::blocks_512(512)]
async fn a_loaded_candidate_in_the_same_queue_starts_on_bar_35(#[case] block: usize) {
    let control = same_queue_take(false, block).await;
    let actual = same_queue_take(true, block).await;
    assert_eq!(
        actual.candidate.first_frame(),
        Some(i64::from(frame(BAR_35))),
        "the prepared candidate enters on its assigned session bar"
    );
    assert_eq!(
        pcm_difference(&control.samples, &actual.samples, BAR_32 + WARM),
        Some(BAR_35),
        "master PCM remains bit-identical until the assigned start"
    );
    assert!(
        actual.incumbent_current_before,
        "the incumbent remains current before launch"
    );
    assert!(control.samples.iter().all(|sample| *sample != 0.0));
    assert_eq!(
        coordinates(&actual.incumbent, BAR_32 + WARM..BAR_35),
        coordinates(&control.incumbent, BAR_32 + WARM..BAR_35),
        "preparation and scheduled navigation preserve incumbent source positions"
    );
    assert_eq!(
        coordinates(&actual.candidate, BAR_35..BAR_CAPTURE_END).first(),
        Some(&0)
    );
    let after = (BAR_35 - (BAR_32 + WARM)) * 2;
    assert!(
        actual.samples[after..]
            .iter()
            .all(|sample| sample.to_bits() == 0.3_f32.to_bits())
    );
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn refused_timed_next_keeps_the_sounding_queue_unchanged() {
    let control = take(512, 1, [None, None]).await;
    let actual = {
        let mut fixture = Fixture::new(1, 0..END, 512).await;
        fixture.warm(0).await;
        let helper = TestServerHelper::new().await;
        let candidate = assets::fixed_constant_wav_cd_three_tenths_1323000();
        let gate = helper.register_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(candidate.bytes().to_vec()),
                content_type: Some(candidate.entry().content_type),
            },
            delivery: Delivery::Gated { after_bytes: 0 },
        });
        let next = fixture
            .append_candidate(
                ResourceConfig::for_src(
                    ResourceSrc::parse(gate.child_url("candidate.wav").as_str())
                        .expect("gated source URI"),
                )
                .downloader(helper.modeled_downloader())
                .store(memory_asset_store())
                .maybe_preload_chunks(NonZeroUsize::new(12))
                .maybe_audio_buffer_chunks(NonZeroUsize::new(16))
                .build(),
            )
            .await;
        gate.wait_until_body_reached().await;
        for (at, expected) in [
            (When::At(frame(START)), PlayError::NotReady),
            (When::At(frame(WARM - 1)), PlayError::Late),
            (When::Deferred, PlayError::Untimed),
        ] {
            let answer = fixture
                .post(QueueCommand::Next {
                    at,
                    transition: Transition::None,
                })
                .await;
            assert!(
                matches!(answer,
                    Err(Refused::Owner(kithara::queue::QueueError::Play(ref actual)))
                        if std::mem::discriminant(actual) == std::mem::discriminant(&expected)
                ),
                "explicit refusal while the candidate is held: {answer:?}"
            );
            assert_eq!(
                fixture.decks[0].control().current().map(|entry| entry.id),
                Some(fixture.items[0])
            );
        }
        fixture.host.render(128).await;
        assert!(
            gate.body_reached() > 0 && !gate.body_released(),
            "candidate source remains gated"
        );
        assert!(matches!(
            fixture.decks[0]
                .control()
                .track(next)
                .map(|entry| entry.status),
            Some(TrackStatus::Pending | TrackStatus::Loading | TrackStatus::Slow)
        ));
        gate.release_body();
        wait_for_loader_done(
            fixture.decks[0].control(),
            next,
            __hang_detector.remaining(),
        )
        .await
        .expect("candidate prepares after refusal");
        fixture.capture(512).await
    };
    assert_eq!(first_difference(&control, &actual), None);
    assert_eq!(
        actual.onsets,
        [None],
        "a refused command never launches later"
    );
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn next_convenience_still_launches_the_ready_successor_without_a_timestamp() {
    let control = take(512, 1, [None, None]).await;
    let ((samples, onset, incumbent, candidate), closing) = {
        let mut fixture = Fixture::new(1, 0..END, 512).await;
        fixture.warm(0).await;
        let next = fixture
            .append_candidate(source_config(
                ResourceSrc::parse(asset_source(
                    &assets::fixed_constant_wav_cd_three_tenths_1323000(),
                ))
                .expect("ready successor URI"),
                END - FIRST,
            ))
            .await;
        wait_for_loader_done(
            fixture.decks[0].control(),
            next,
            __hang_detector.remaining(),
        )
        .await
        .expect("ready successor");
        let handle = fixture.decks[0].control().clone();
        let admitted = fixture
            .host
            .run(move || handle.next(Transition::None))
            .await;
        admitted.expect("untimed next");
        fixture.host.render(END - WARM).await;
        let samples = fixture.tap.drain();
        assert_eq!(fixture.tap.drops(), 0);
        let candidate = Capture::for_track(u64::from(next), RATE).expect("candidate source spans");
        let onset = usize::try_from(candidate.first_frame().expect("candidate enters"))
            .expect("nonnegative onset");
        assert!(
            (WARM..START).contains(&onset),
            "untimed Next does not await a future bar"
        );
        let incumbent =
            Capture::for_track(u64::from(fixture.items[0]), RATE).expect("incumbent source spans");
        assert_eq!(stream_starts() - fixture.start_baseline, 1);
        let take = (samples, onset, incumbent, candidate);
        (take, Fixture::close(fixture))
    };
    closing.await;
    assert_eq!(
        pcm_difference(&control.samples, &samples, WARM),
        Some(onset)
    );
    assert_eq!(
        coordinates(&incumbent, WARM..onset),
        control.consumed[..onset - WARM]
    );
    assert_eq!(coordinates(&candidate, onset..END).first(), Some(&0));
    assert!(
        samples[(onset - WARM) * 2..]
            .iter()
            .all(|sample| sample.to_bits() == 0.3_f32.to_bits())
    );
}
