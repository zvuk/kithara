use std::num::NonZeroU32;

use kithara::{
    dsp::param::SmootherConfig,
    events::TrackId,
    host::{HostCommand, HostOwned, HostSettingsChange},
    platform::tokio::task::spawn_blocking,
    play::{CrossfadeSettings, DeckMixerConfig},
    queue::{QueueCommand, QueueSettings},
    warp::{MapPosition, WarpConfig},
};
use kithara_command::When;
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, offline::asset_source, waits::wait_for_loader_done,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::wait_until;

use super::{consumed::Capture, imports::*};

const RATE: u32 = 44_100;
const SEATED: usize = 2048;
const FIRST: usize = 4096;
const WARM: usize = FIRST + 512;
const START: usize = WARM + 4096 + 17;
const TEMPO_AT: usize = WARM + 2048 + 23;
const END: usize = START + 512;

fn frame(value: usize) -> SessionFrame {
    SessionFrame::new(i64::try_from(value).expect("bounded session frame"))
}

fn source_config(source: ResourceSrc) -> ResourceConfig<TestPools> {
    ResourceConfig::for_src(source)
        .store(memory_asset_store())
        .maybe_preload_chunks(NonZeroUsize::new(12))
        .maybe_audio_buffer_chunks(NonZeroUsize::new(16))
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
    async fn new(count: usize) -> Self {
        assert!((1..=3).contains(&count));
        let trace = usdt_trace::scope();
        let start_baseline = stream_starts();
        let preload_baseline = preloaded_frames().len();
        let pools = pools();
        let host = OfflineHostHarness::new(
            HostConfig::offline(pools.clone())
                .max_block_frames(NonZeroU32::new(512).expect("block size"))
                .settings(
                    HostSettings::builder()
                        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
                        .build(),
                )
                .build(),
        )
        .await
        .expect("offline product Host");
        let tap = host
            .attach_tap(Tap::Master, END * 2)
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
                                duration: 0.0,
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
            let source =
                source_config(ResourceSrc::parse(asset_source(&asset)).expect("local PCM source"));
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
                    && prepared
                        .iter()
                        .all(|frames| *frames >= u64::try_from(END - FIRST).expect("capture size"))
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
        assert!(matches!(answer, Ok(Ok(()))), "public Play is admitted");
    }

    async fn warm(&mut self) {
        let prepared = usize::try_from(self.host.position()).expect("prepared cursor");
        let silent = self.host.render(SEATED - prepared).await;
        assert!(silent.iter().all(|sample| *sample == 0.0));
        self.host.run(|| ()).await;
        for (deck, item) in self.decks.iter().zip(&self.items) {
            assert_eq!(deck.control().current().map(|entry| entry.id), Some(*item));
        }
        self.play(0, When::At(frame(FIRST))).await;
        let samples = self.host.render(WARM - SEATED).await;
        assert!(samples.iter().any(|sample| *sample != 0.0));
        assert_eq!(self.tap.drain().len(), WARM * 2);
        assert_eq!(stream_starts() - self.start_baseline, 1);
        let incumbent =
            Capture::for_track(u64::from(self.items[0]), RATE).expect("incumbent consumed source");
        assert_eq!(incumbent.first_frame(), Some(i64::from(frame(FIRST))));
    }

    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn capture(mut self, block: usize) -> Take {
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
        let mut onsets = Vec::new();
        let mut consumed = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let capture = Capture::for_track(u64::from(*item), RATE)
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
        drop(self.decks);
        self.host.close().await;
        Take {
            samples,
            consumed,
            onsets,
        }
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

fn coordinates(capture: &Capture, range: std::ops::Range<usize>) -> Vec<u128> {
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
    assert_eq!(actual.samples.len(), control.samples.len());
    control
        .samples
        .as_chunks::<2>()
        .0
        .iter()
        .zip(actual.samples.as_chunks::<2>().0)
        .position(|(control, actual)| {
            control
                .iter()
                .zip(actual)
                .any(|(control, actual)| control.to_bits() != actual.to_bits())
        })
        .map(|offset| WARM + offset)
}

async fn take(block: usize, count: usize, starts: [Option<usize>; 2]) -> Take {
    let mut fixture = Fixture::new(count).await;
    fixture.warm().await;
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
        let mut fixture = Fixture::new(3).await;
        fixture.warm().await;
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
        let mut fixture = Fixture::new(1).await;
        fixture.warm().await;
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
        gate.wait_until_body_pending().await;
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
        assert!(gate.body_pending() > 0, "candidate source remains held");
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
