#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara::{
    dsp::param::SmootherConfig,
    effects::reverb::{Decay, ReverbConfig},
    events::TrackId,
    host::{HostCommand, HostOwned, HostSettingsChange},
    platform::tokio::task::spawn_blocking,
    play::{
        CrossfadeCurve, CrossfadeLength, CrossfadeSettings, DeckFxChange, DeckMixerConfig,
        PlayError, RouteKnob, TrackSettings, TrackSettingsChange, WarpControls,
    },
    queue::{Queue, QueueCommand, QueueSettings, Transition},
    warp::{MapPosition, Pitch, WarpConfig, WarpControlsChange},
};
use kithara_command::{Refused, Ticket, When};
use kithara_integration_tests::{
    offline::{asset_source, effect_reference::capture_slot},
    waits::wait_for_loader_done,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::wait_until;
use num_traits::ToPrimitive;

use super::{
    Audible, CHANNELS, CUE, ProductHarness, SEQUENTIAL_SYNC, SyncCase, binding,
    cases::TempoRide,
    consumed::Capture,
    control::KeylockReference,
    imports::*,
    providers::{CROSS_STYLE_PROVIDER, prepared_sources},
};

const RATE: u32 = 44_100;
const SEATED: usize = 2_048;
const FIRST: usize = 4_096;
const WARM: usize = FIRST + 512;
const TEMPO_AT: usize = WARM + 2_048 + 23;
const PEER_START: usize = WARM + 1_024 + 11;
const END: usize = TEMPO_AT + 3_072;
const FAR_TEMPO: usize = TEMPO_AT + 8_192;
const FAR_START: usize = TEMPO_AT + 6_144;
const FAR_FADE: usize = TEMPO_AT + 10_240;
const HOST_TEMPO: f64 = 132.0;
const RATE_TOLERANCE: f64 = 0.08;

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

fn keylock_settings() -> TrackSettings {
    TrackSettings::builder()
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .build()
}

fn default_trajectory() -> TempoTrajectory {
    HostSettings::builder()
        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
        .build()
        .trajectory()
}

fn trajectory_with(steps: &[(usize, f64)]) -> TempoTrajectory {
    let mut expected = default_trajectory();
    for &(at, bpm) in steps {
        expected
            .push(frame(at), Tempo::new(bpm).expect("tempo step"))
            .expect("trajectory accepts the step");
    }
    expected
}

fn assert_beat(grid: &kithara::warp::BeatGridSnapshot, at: usize, expected: f64) {
    let actual = binding::grid_beat_at(grid, MapPosition::Session(frame(at))).expect("Host beat");
    assert_eq!(actual, expected, "session beat at {at}");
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
                                duration: CrossfadeLength::Seconds(0.0),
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

    #[kithara_test_utils::kithara::hang_watchdog]
    async fn post(
        &self,
        deck: usize,
        command: QueueCommand<TestPools>,
    ) -> Result<(), Refused<kithara::queue::QueueError>> {
        let control = self.decks[deck].control().clone();
        let remaining = __hang_detector.remaining();
        self.host
            .run(move || {
                control
                    .post(command)
                    .expect("post public Queue command")
                    .wait_until(Instant::now() + remaining)
                    .ok()
                    .expect("Queue admission answers")
            })
            .await
    }

    async fn close(self) -> usize {
        let Self {
            host,
            decks,
            _trace,
            ..
        } = self;
        let starts = stream_starts();
        drop(decks);
        drop(_trace);
        host.close().await;
        starts
    }

    async fn warm_two_sounding(&mut self) {
        let prepared = usize::try_from(self.host.position()).expect("prepared cursor");
        let silent = self.host.render(SEATED.saturating_sub(prepared)).await;
        assert!(silent.iter().all(|sample| *sample == 0.0));
        self.host.run(|| ()).await;
        self.play(0, When::At(frame(FIRST))).await;
        let samples = self.host.render(WARM - SEATED).await;
        assert!(samples.iter().any(|sample| *sample != 0.0));
        assert_eq!(self.tap.drain().len(), WARM * 2);
        assert_eq!(stream_starts() - self.start_baseline, 1);
        if self.decks.len() > 1 {
            self.play(1, When::At(frame(PEER_START))).await;
        }
    }

    async fn configure_tempo(&self, bpm: f64, at: usize) -> Result<(), PlayError> {
        self.host
            .send(HostCommand::Configure(
                HostSettingsChange::Tempo(Tempo::new(bpm).expect("tempo target")),
                When::At(frame(at)),
            ))
            .await
    }

    async fn post_tempo_ticket(&self, bpm: f64, at: usize) -> Ticket<PlayError> {
        let tempo = Tempo::new(bpm).expect("tempo target");
        self.host
            .with(move |host| {
                host.send(HostCommand::Configure(
                    HostSettingsChange::Tempo(tempo),
                    When::At(frame(at)),
                ))
            })
            .await
            .expect("tempo command posted")
    }

    async fn wait_ticket(&self, ticket: Ticket<PlayError>) -> Result<(), PlayError> {
        let remaining = Duration::from_secs(30);
        let answer = spawn_blocking(move || ticket.wait_until(Instant::now() + remaining))
            .await
            .expect("tempo ticket joins")
            .ok()
            .expect("tempo ticket answers");
        answer.map_err(|refused| match refused {
            Refused::Owner(error) => error,
            Refused::Unanswered => PlayError::SessionGone {
                reason: "the owner dropped a tempo unanswered",
            },
        })
    }

    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_to(&self, end: usize, block: usize) {
        while self.host.position() < u64::try_from(end).expect("end frame") {
            let remaining = end - usize::try_from(self.host.position()).expect("cursor");
            hang_tick!(format!("render {} through {end}", self.host.position()));
            self.host.render(block.min(remaining)).await;
        }
    }

    async fn capture_take(
        mut self,
        block: usize,
        admit: Option<(f64, usize)>,
        oracle: &[(usize, f64)],
    ) -> Take {
        let axis = self.host.session_grid().await.axis();
        if let Some((bpm, at)) = admit {
            self.configure_tempo(bpm, at)
                .await
                .expect("fixed tempo frame admitted");
        }
        self.render_to(END, block).await;
        let samples = self.tap.drain();
        assert_eq!(self.tap.drops(), 0);
        assert_eq!(samples.len(), (END - WARM) * 2);
        let grid = self.host.session_grid().await;
        assert_eq!(grid.axis(), axis, "publication preserves the output epoch");
        assert_eq!(
            stream_starts() - self.start_baseline,
            1,
            "publication never restarts the stream"
        );
        let expected = trajectory_with(oracle);
        let expected_beat: f64 = expected.beat_at(frame(END)).into();
        assert_beat(&grid, END, expected_beat);
        let events = usdt_trace::events();
        let mut onsets = Vec::new();
        let mut lanes = Vec::new();
        for item in &self.items {
            let capture = Capture::from_events(u64::from(*item), RATE, &events)
                .expect("actual consumed source geometry");
            onsets.push(
                capture
                    .first_frame()
                    .map(|value| usize::try_from(value).expect("nonnegative onset")),
            );
            lanes.push(capture);
        }
        let take = Take {
            samples,
            onsets,
            lanes,
            tap_drops: 0,
        };
        let _ = Self::close(self).await;
        take
    }
}

struct Take {
    samples: Vec<f32>,
    onsets: Vec<Option<usize>>,
    lanes: Vec<Capture>,
    tap_drops: usize,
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

fn prefix_matches(control: &Take, actual: &Take, through: usize) {
    let start = WARM;
    let control_prefix = &control.samples[..(through - start) * 2];
    let actual_prefix = &actual.samples[..(through - start) * 2];
    assert_eq!(
        control_prefix, actual_prefix,
        "PCM before the shared frontier T must match the untouched control"
    );
}

fn source_positions(capture: &Capture, range: Range<usize>) -> Vec<f64> {
    let intervals = capture
        .covered(i64::from(frame(range.start))..i64::from(frame(range.end)))
        .expect("unbroken lane consumption");
    let mut positions = Vec::new();
    for (start, interval) in intervals {
        let start = usize::try_from(start).expect("nonnegative session frame");
        let end = start + usize::try_from(interval.source.output_frames()).expect("span size");
        for at in start.max(range.start)..end.min(range.end) {
            let (numerator, denominator) = interval
                .source
                .source_ratio_at(u64::try_from(at - start).expect("span offset"))
                .expect("consumed source position");
            let position = numerator
                .to_f64()
                .zip(denominator.get().to_f64())
                .map(|(numerator, denominator)| numerator / denominator)
                .expect("consumed source position fits f64");
            positions.push(position);
        }
    }
    assert_eq!(positions.len(), range.len());
    positions
}

fn mean_source_rate(capture: &Capture, range: Range<usize>) -> f64 {
    let positions = source_positions(capture, range);
    assert!(positions.len() > 1);
    (positions[positions.len() - 1] - positions[0])
        / f64::from(u32::try_from(positions.len() - 1).expect("positions count"))
}

fn assert_lane_tempo_phase(
    control: &Capture,
    actual: &Capture,
    onset: usize,
    from_bpm: f64,
    to_bpm: f64,
) {
    let pre = onset.max(WARM)..TEMPO_AT;
    let post = TEMPO_AT..(TEMPO_AT + 1_024).min(END);
    if pre.end > pre.start + 8 {
        let control_pre = mean_source_rate(control, pre.clone());
        let actual_pre = mean_source_rate(actual, pre);
        assert!(
            (control_pre - actual_pre).abs() <= RATE_TOLERANCE,
            "pre-T lane source rate drifted: control={control_pre} actual={actual_pre}"
        );
    }
    let control_post = mean_source_rate(control, post.clone());
    let actual_post = mean_source_rate(actual, post);
    assert!(
        (actual_post - control_post).abs() > RATE_TOLERANCE,
        "post-T lane source rate must change with the shared tempo: control={control_post} actual={actual_post}"
    );
    if to_bpm < from_bpm {
        assert!(
            actual_post < control_post,
            "{to_bpm} BPM after {from_bpm} BPM slows the lane source advance: control={control_post} actual={actual_post}"
        );
    } else if to_bpm > from_bpm {
        assert!(
            actual_post > control_post,
            "{to_bpm} BPM after {from_bpm} BPM speeds the lane source advance: control={control_post} actual={actual_post}"
        );
    }
}

async fn two_sounding_take(
    block: usize,
    admit: Option<(f64, usize)>,
    oracle: &[(usize, f64)],
) -> Take {
    let mut fixture = Fixture::new(2, 0..END, 512).await;
    fixture.warm_two_sounding().await;
    fixture.capture_take(block, admit, oracle).await
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::blocks_128(128)]
#[case::blocks_256(256)]
#[case::blocks_512(512)]
async fn two_sounding_tracks_share_one_tempo_frontier(#[case] block: usize) {
    let control = two_sounding_take(block, None, &[]).await;
    let actual = two_sounding_take(block, Some((60.0, TEMPO_AT)), &[(TEMPO_AT, 60.0)]).await;
    assert_eq!(control.onsets[0], Some(FIRST));
    assert_eq!(actual.onsets[0], Some(FIRST));
    assert_eq!(control.onsets[1], Some(PEER_START));
    assert_eq!(actual.onsets[1], Some(PEER_START));
    prefix_matches(&control, &actual, TEMPO_AT);
    assert_eq!(control.lanes.len(), 2);
    assert_eq!(actual.lanes.len(), 2);
    for (lane, (control_lane, actual_lane)) in
        control.lanes.iter().zip(actual.lanes.iter()).enumerate()
    {
        let onset = actual.onsets[lane].expect("sounding onset");
        assert_lane_tempo_phase(control_lane, actual_lane, onset, 120.0, 60.0);
    }
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Duration::from_secs(180)))]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn key_lock_shared_tempo_keeps_native_pitch_on_both_lanes() {
    let sources = prepared_sources(CROSS_STYLE_PROVIDER).await;
    let case = SyncCase {
        decks: 2,
        sample_rate: 48_000,
        ride: TempoRide::Hold(HOST_TEMPO),
        ..SEQUENTIAL_SYNC
    }
    .gridded();
    let warm = case.sample_rate as usize;
    let capture_frames = warm * 3;
    let (input_tx, input_rx) = kithara::platform::sync::mpsc::channel();
    let mut rig = ProductHarness::new_with_track(
        case,
        &sources,
        CUE,
        Audible::Mix,
        keylock_settings(),
        vec![capture_slot(
            Arc::new(ReverbConfig::builder().decay(Decay::MIN).build()),
            capture_frames * usize::from(CHANNELS),
            input_tx,
        )],
    )
    .await;
    let mut inputs: Vec<TapProbe> = input_rx.try_iter().collect();
    assert_eq!(
        inputs.len(),
        case.decks,
        "the session rack prepares one capture per deck"
    );
    rig.request_sync(case).await;
    for deck in &rig.decks {
        let control = deck.control().clone();
        rig.host
            .run(move || {
                control
                    .fx(
                        When::Next,
                        vec![DeckFxChange::Route {
                            unit: 0,
                            value: RouteKnob::MAX,
                        }],
                    )
                    .expect("pre-effect capture opens on each sounding lane");
            })
            .await;
    }
    let before = rig.capture_paced(case, warm).await;
    assert!(before.iter().any(|sample| sample.abs() > 1e-4));
    for deck in 0..case.decks {
        let control = rig.decks[deck].control().clone();
        rig.host
            .run(move || {
                control
                    .configure_track(TrackSettingsChange::Controls(WarpControlsChange::Pitch(
                        Pitch::HELD,
                    )))
                    .expect("key-lock stays armed on each sounding lane");
            })
            .await;
    }
    let issued = SessionFrame::new(i64::try_from(rig.host.position()).expect("session frame"));
    rig.set_tempo(case, 150.0, true).await;
    let after = rig.capture_paced(case, warm * 2).await;
    assert!(after.iter().any(|sample| sample.abs() > 1e-4));
    let mut references = Vec::new();
    for deck in 0..case.decks {
        hang_tick!(format!("key-lock reference deck {deck}"));
        let reference = rig
            .keylock_reference(case, deck, warm * 2, keylock_settings().controls())
            .expect("complete key-lock replay snapshot");
        references.push(reference);
        hang_reset!();
    }
    let expected: Vec<_> = spawn_blocking(move || {
        references
            .into_iter()
            .map(|reference| {
                reference
                    .render()
                    .expect("independent key-lock source replay")
            })
            .collect()
    })
    .await
    .expect("key-lock replay joins");
    assert_eq!(expected.len(), case.decks);
    for (deck, (expected, input)) in expected.iter().zip(inputs.iter_mut()).enumerate() {
        let pcm = input.drain();
        assert_eq!(
            input.drops(),
            0,
            "deck {deck} pre-effect capture must not lose PCM"
        );
        assert_eq!(
            pcm.len(),
            capture_frames * usize::from(CHANNELS),
            "deck {deck} pre-effect input covers the shared tempo change"
        );
        let retained = &pcm[pcm.len().saturating_sub(expected.len())..];
        KeylockReference::check(retained, expected, case.sample_rate, 150.0)
            .unwrap_or_else(|error| panic!("deck {deck} key-lock check: {error}"));
    }
    assert!(
        i64::from(issued) < i64::try_from(rig.host.position()).expect("cursor"),
        "shared tempo advanced the session while key-lock stayed armed"
    );
    drop(rig);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn an_exact_late_tempo_is_refused_on_two_sounding_lanes() {
    let (refused, grid, expected, start_baseline, closing) = {
        let mut fixture = Fixture::new(2, 0..END, 512).await;
        fixture.warm_two_sounding().await;
        fixture.render_to(TEMPO_AT + 64, 512).await;
        let refused = fixture
            .configure_tempo(60.0, TEMPO_AT)
            .await
            .expect_err("exact late tempo must refuse");
        let grid = fixture.host.session_grid().await;
        let expected: f64 = default_trajectory().beat_at(frame(END)).into();
        let start_baseline = fixture.start_baseline;
        (
            refused,
            grid,
            expected,
            start_baseline,
            Fixture::close(fixture),
        )
    };
    let starts = closing.await;
    assert!(
        matches!(refused, PlayError::Late),
        "exact deadline stays exact: {refused:?}"
    );
    assert_beat(&grid, END, expected);
    assert_eq!(starts - start_baseline, 1);
    assert!(matches!(refused, PlayError::Late));
    let control = two_sounding_take(512, None, &[]).await;
    assert_eq!(control.onsets[0], Some(FIRST));
    assert_eq!(control.onsets[1], Some(PEER_START));
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_late_exact_start_leaves_the_peer_sounding() {
    let (answer, samples, start_baseline, closing) = {
        let mut fixture = Fixture::new(2, 0..END, 512).await;
        fixture.warm_two_sounding().await;
        fixture.render_to(PEER_START + 128, 512).await;
        let answer = fixture
            .post(
                1,
                QueueCommand::Play {
                    at: When::At(frame(PEER_START)),
                },
            )
            .await;
        fixture.render_to(END, 512).await;
        let samples = fixture.tap.drain();
        let start_baseline = fixture.start_baseline;
        (answer, samples, start_baseline, Fixture::close(fixture))
    };
    let starts = closing.await;
    assert!(
        matches!(
            answer,
            Err(Refused::Owner(kithara::queue::QueueError::Play(
                PlayError::Late
            )))
        ),
        "exact start deadline refuses without retiming: {answer:?}"
    );
    assert!(
        samples.iter().any(|sample| *sample != 0.0),
        "peer lane keeps sounding after the refused exact start"
    );
    assert_eq!(starts - start_baseline, 1);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_second_lane_refusal_preserves_the_first_sounding_tempo() {
    let control = {
        let mut fixture = Fixture::new(2, 0..END, 512).await;
        fixture.warm_two_sounding().await;
        fixture.capture_take(512, None, &[]).await
    };
    let (refused, grid, expected, samples, drops, first_onset, peer_onset, closing) = {
        let mut fixture = Fixture::new(2, 0..END, 512).await;
        fixture.warm_two_sounding().await;
        let pending = TEMPO_AT + 2_048;
        let ticket = fixture.post_tempo_ticket(60.0, pending).await;
        let peer = fixture.decks.pop().expect("second sounding lane");
        let peer_item = fixture.items.pop().expect("second item");
        drop(peer);
        fixture.host.render(512).await;
        let refused = fixture
            .wait_ticket(ticket)
            .await
            .expect_err("second participant withdrawal aborts the shared tempo");
        fixture.render_to(END, 512).await;
        let expected: f64 = default_trajectory().beat_at(frame(END)).into();
        let samples = fixture.tap.drain();
        let drops = fixture.tap.drops();
        let peer_onset = Capture::for_track(u64::from(peer_item), RATE)
            .expect("withdrawn lane geometry")
            .first_frame();
        let grid = fixture.host.session_grid().await;
        let first_onset = Capture::for_track(u64::from(fixture.items[0]), RATE)
            .expect("first lane geometry")
            .first_frame();
        (
            refused,
            grid,
            expected,
            samples,
            drops,
            first_onset,
            peer_onset,
            Fixture::close(fixture),
        )
    };
    closing.await;
    assert!(
        matches!(refused, PlayError::SessionGone { .. }),
        "participant mailbox drop refuses as SessionGone: {refused:?}"
    );
    assert_beat(&grid, END, expected);
    assert_eq!(drops, 0);
    assert!(samples.iter().any(|sample| *sample != 0.0));
    assert_eq!(first_onset, Some(i64::from(frame(FIRST))));
    assert_eq!(peer_onset, Some(i64::from(frame(PEER_START))));
    assert_eq!(samples.len(), control.samples.len());
    assert_eq!(
        &samples[..(TEMPO_AT - WARM) * 2],
        &control.samples[..(TEMPO_AT - WARM) * 2],
        "first sounding lane keeps its pre-frontier PCM after the peer refusal"
    );
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn seeking_past_a_pending_frontier_refuses_the_overtaken_tempo() {
    let pending = TEMPO_AT + 512;
    let (late, grid, expected, closing) = {
        let mut fixture = Fixture::new(2, 0..END + 4_096, 512).await;
        fixture.warm_two_sounding().await;
        let ticket = fixture.post_tempo_ticket(60.0, pending).await;
        let control = fixture.decks[0].control().clone();
        fixture
            .host
            .run(move || control.seek(8.0).expect("seek past the pending frontier"))
            .await;
        fixture.render_to(pending + 1_024, 512).await;
        let late = fixture
            .wait_ticket(ticket)
            .await
            .expect_err("producer overtake of the shared frontier refuses the stale exact frame");
        let expected: f64 = default_trajectory().beat_at(frame(pending + 512)).into();
        let grid = fixture.host.session_grid().await;
        (late, grid, expected, Fixture::close(fixture))
    };
    closing.await;
    assert!(
        matches!(late, PlayError::Late),
        "overtaken frontier stays Late: {late:?}"
    );
    assert_beat(&grid, pending + 512, expected);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn owner_delay_keeps_refill_while_a_shared_tempo_waits() {
    let control = two_sounding_take(512, None, &[]).await;
    let delayed = {
        let mut fixture = Fixture::new(2, 0..END, 512).await;
        fixture.warm_two_sounding().await;
        fixture
            .configure_tempo(60.0, TEMPO_AT)
            .await
            .expect("shared tempo waits at its exact frame");
        for _ in 0..8 {
            let _ = fixture.host.render(128).await;
        }
        assert!(
            fixture.host.position() < u64::try_from(TEMPO_AT).expect("frontier"),
            "owner delay must not jump past the accepted frontier"
        );
        fixture.capture_take(512, None, &[(TEMPO_AT, 60.0)]).await
    };
    prefix_matches(&control, &delayed, TEMPO_AT);
    assert_eq!(delayed.tap_drops, 0);
    assert_eq!(control.tap_drops, 0);
    assert_eq!(
        delayed.samples.len(),
        control.samples.len(),
        "owner delay retains the same coverage as the control"
    );
    for (lane, (control_lane, actual_lane)) in
        control.lanes.iter().zip(delayed.lanes.iter()).enumerate()
    {
        let onset = delayed.onsets[lane].expect("sounding onset");
        assert_lane_tempo_phase(control_lane, actual_lane, onset, 120.0, 60.0);
    }
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_commit_racing_expiry_keeps_one_shared_outcome() {
    let (outcome, grid, start_baseline, tight, lane_rates, closing) = {
        let mut fixture = Fixture::new(2, 0..END, 128).await;
        fixture.warm_two_sounding().await;
        let cursor = usize::try_from(fixture.host.position()).expect("cursor");
        let tight = cursor + 256;
        let ticket = fixture.post_tempo_ticket(60.0, tight).await;
        fixture.render_to(tight + 1_024, 128).await;
        let outcome = fixture.wait_ticket(ticket).await;
        let grid = fixture.host.session_grid().await;
        let start_baseline = fixture.start_baseline;
        let lane_rates: Vec<_> = fixture
            .items
            .iter()
            .map(|item| {
                let capture = Capture::for_track(u64::from(*item), RATE).expect("lane geometry");
                (
                    mean_source_rate(&capture, WARM..(WARM + 512)),
                    mean_source_rate(&capture, tight..(tight + 512).min(END)),
                )
            })
            .collect();
        (
            outcome,
            grid,
            start_baseline,
            tight,
            lane_rates,
            Fixture::close(fixture),
        )
    };
    let starts = closing.await;
    match outcome {
        Ok(()) => {
            let expected: f64 = trajectory_with(&[(tight, 60.0)])
                .beat_at(frame(tight + 512))
                .into();
            assert_beat(&grid, tight + 512, expected);
            for (_, after) in &lane_rates {
                assert!(
                    *after < 1.0 - RATE_TOLERANCE,
                    "accepted tight commit slows both lanes together: {after}"
                );
            }
        }
        Err(PlayError::Late) => {
            let expected: f64 = default_trajectory().beat_at(frame(tight + 512)).into();
            assert_beat(&grid, tight + 512, expected);
            for (before, after) in &lane_rates {
                assert!(
                    (*before - *after).abs() <= RATE_TOLERANCE,
                    "late commit must not partially retarget a lane: before={before} after={after}"
                );
            }
        }
        Err(other) => panic!("unexpected tight-deadline outcome: {other:?}"),
    }
    assert_eq!(starts - start_baseline, 1);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_tempo_supersedes_the_old_action() {
    let (grid, expected, sixty, closing) = {
        let mut fixture = Fixture::new(2, 0..FAR_TEMPO + 2_048, 512).await;
        fixture.warm_two_sounding().await;
        fixture
            .configure_tempo(60.0, FAR_TEMPO)
            .await
            .expect("far-future tempo accepted");
        fixture
            .configure_tempo(90.0, FAR_TEMPO)
            .await
            .expect("replacement at the same frame supersedes the old action");
        fixture.render_to(FAR_TEMPO + 1_024, 512).await;
        let expected: f64 = trajectory_with(&[(FAR_TEMPO, 90.0)])
            .beat_at(frame(FAR_TEMPO + 512))
            .into();
        let sixty: f64 = trajectory_with(&[(FAR_TEMPO, 60.0)])
            .beat_at(frame(FAR_TEMPO + 512))
            .into();
        let grid = fixture.host.session_grid().await;
        (grid, expected, sixty, Fixture::close(fixture))
    };
    closing.await;
    let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(FAR_TEMPO + 512)))
        .expect("published beat");
    assert_beat(&grid, FAR_TEMPO + 512, expected);
    assert_ne!(actual, sixty, "superseded 60 BPM must not resurrect");
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_refused_tempo_replacement_keeps_the_prior_accepted_tempo() {
    let (refused, grid, expected, closing) = {
        let mut fixture = Fixture::new(2, 0..FAR_TEMPO + 2_048, 512).await;
        fixture.warm_two_sounding().await;
        fixture
            .configure_tempo(60.0, FAR_TEMPO)
            .await
            .expect("accepted far-future tempo");
        fixture.render_to(FAR_TEMPO + 64, 512).await;
        let refused = fixture
            .configure_tempo(90.0, FAR_TEMPO)
            .await
            .expect_err("late replacement refuses without withdrawing the prior action");
        let expected: f64 = trajectory_with(&[(FAR_TEMPO, 60.0)])
            .beat_at(frame(FAR_TEMPO + 512))
            .into();
        let grid = fixture.host.session_grid().await;
        (refused, grid, expected, Fixture::close(fixture))
    };
    closing.await;
    assert!(
        matches!(refused, PlayError::Late),
        "rejected replacement stays exact: {refused:?}"
    );
    assert_beat(&grid, FAR_TEMPO + 512, expected);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_start_does_not_resurrect_the_old_start() {
    let later = FAR_START + 1_024;
    let (onset, closing) = {
        let fixture = Fixture::new(2, 0..FAR_START + 2_048, 512).await;
        let prepared = usize::try_from(fixture.host.position()).expect("prepared cursor");
        let silent = fixture.host.render(SEATED.saturating_sub(prepared)).await;
        assert!(silent.iter().all(|sample| *sample == 0.0));
        fixture.play(0, When::At(frame(FIRST))).await;
        fixture.render_to(WARM, 512).await;
        fixture
            .post(
                1,
                QueueCommand::Play {
                    at: When::At(frame(FAR_START)),
                },
            )
            .await
            .expect("far-future start accepted");
        fixture
            .post(
                1,
                QueueCommand::Play {
                    at: When::At(frame(later)),
                },
            )
            .await
            .expect("replacement start supersedes the earlier far-future start");
        fixture.render_to(later + 512, 512).await;
        let onset = Capture::for_track(u64::from(fixture.items[1]), RATE)
            .expect("peer consumed geometry")
            .first_frame()
            .map(|value| usize::try_from(value).expect("onset"));
        (onset, Fixture::close(fixture))
    };
    closing.await;
    assert_ne!(
        onset,
        Some(FAR_START),
        "superseded far-future start must not resurrect"
    );
    assert_eq!(onset, Some(later));
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_fade_keeps_independent_tempo() {
    let (samples, onset, grid, expected, closing) = {
        let mut fixture = Fixture::new(1, 0..FAR_FADE + 4_096, 512).await;
        let prepared = usize::try_from(fixture.host.position()).expect("prepared cursor");
        let silent = fixture.host.render(SEATED.saturating_sub(prepared)).await;
        assert!(silent.iter().all(|sample| *sample == 0.0));
        fixture.play(0, When::At(frame(FIRST))).await;
        fixture.render_to(WARM, 512).await;
        let candidate = fixture.decks[0].control().clone();
        let asset = assets::fixed_constant_wav_cd_three_tenths_1323000();
        let source = source_config(
            ResourceSrc::parse(asset_source(&asset)).expect("incoming PCM"),
            FAR_FADE,
        );
        let next = fixture
            .host
            .run(move || candidate.append(source))
            .await
            .expect("append fade successor");
        wait_for_loader_done(fixture.decks[0].control(), next, Duration::from_secs(30))
            .await
            .expect("fade successor prepared");
        let settings = CrossfadeSettings {
            duration: CrossfadeLength::Bars(NonZeroU16::new(2).expect("two bars")),
            curve: CrossfadeCurve::Linear,
            depth: 1.0,
            position: 0.5,
        };
        let control = fixture.decks[0].control().clone();
        fixture
            .host
            .run(move || {
                control
                    .set_crossfade_settings(settings)
                    .expect("arm far-future fade profile");
            })
            .await;
        fixture
            .post(
                0,
                QueueCommand::Next {
                    transition: Transition::Crossfade,
                    at: When::At(frame(FAR_FADE)),
                },
            )
            .await
            .expect("far-future fade accepted");
        fixture
            .configure_tempo(60.0, TEMPO_AT)
            .await
            .expect("independent earlier tempo stays while the fade waits");
        fixture
            .post(
                0,
                QueueCommand::Next {
                    transition: Transition::None,
                    at: When::At(frame(FAR_FADE)),
                },
            )
            .await
            .expect("hard-cut replacement supersedes the far-future fade");
        fixture.render_to(FAR_FADE + 1_024, 512).await;
        let expected: f64 = trajectory_with(&[(TEMPO_AT, 60.0)])
            .beat_at(frame(TEMPO_AT + 256))
            .into();
        let onset = Capture::for_track(u64::from(next), RATE)
            .expect("successor geometry")
            .first_frame()
            .map(|value| usize::try_from(value).expect("onset"));
        let samples = fixture.tap.drain();
        let grid = fixture.host.session_grid().await;
        (samples, onset, grid, expected, Fixture::close(fixture))
    };
    closing.await;
    assert_eq!(onset, Some(FAR_FADE));
    assert_beat(&grid, TEMPO_AT + 256, expected);
    let offset = (FAR_FADE - WARM) * 2;
    let after = &samples[offset..offset + 256];
    assert!(
        after
            .iter()
            .all(|sample| (sample.to_bits() == 0.3_f32.to_bits()) || *sample == 0.0),
        "hard-cut replacement must not leave a Bars(2) crossfade ramp"
    );
    assert!(
        after
            .iter()
            .any(|sample| sample.to_bits() == 0.3_f32.to_bits())
    );
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::seek_before_frontier(TEMPO_AT - 1_024, 2.0)]
#[case::seek_after_frontier(TEMPO_AT + 1_024, 6.0)]
async fn conflicting_seek_around_the_frontier_keeps_independent_actions(
    #[case] seek_at: usize,
    #[case] seek_seconds: f64,
) {
    let (positions, expected_source, covered, grid, expected, start_baseline, closing) = {
        let mut fixture = Fixture::new(2, 0..END + 4_096, 512).await;
        fixture.warm_two_sounding().await;
        fixture
            .configure_tempo(60.0, TEMPO_AT)
            .await
            .expect("shared tempo accepted");
        fixture
            .configure_tempo(90.0, FAR_TEMPO)
            .await
            .expect("independent later tempo stays accepted");
        fixture.render_to(seek_at.max(WARM + 512), 512).await;
        let control = fixture.decks[0].control().clone();
        fixture
            .host
            .run(move || {
                control
                    .seek(seek_seconds)
                    .expect("conflicting seek around the frontier");
            })
            .await;
        fixture.render_to(FAR_TEMPO + 512, 512).await;
        let after =
            Capture::for_track(u64::from(fixture.items[0]), RATE).expect("post-seek geometry");
        let seek_frontier = seek_at.max(WARM + 512);
        let post_seek = seek_frontier..(seek_frontier + 64);
        let positions = source_positions(&after, post_seek.clone());
        let expected_source = seek_seconds * f64::from(RATE);
        let covered = after
            .covered(i64::from(frame(post_seek.start))..i64::from(frame(post_seek.end)))
            .expect("newly consumed intervals past the seek frontier");
        let expected: f64 = trajectory_with(&[(TEMPO_AT, 60.0), (FAR_TEMPO, 90.0)])
            .beat_at(frame(FAR_TEMPO + 256))
            .into();
        let grid = fixture.host.session_grid().await;
        let start_baseline = fixture.start_baseline;
        (
            positions,
            expected_source,
            covered,
            grid,
            expected,
            start_baseline,
            Fixture::close(fixture),
        )
    };
    let starts = closing.await;
    assert!(
        !covered.is_empty(),
        "seek must publish fresh consumption past the seek frontier"
    );
    assert!(
        (positions[0] - expected_source).abs() < f64::from(RATE) * 0.25,
        "seek target {seek_seconds}s must move source geometry: got {} want ~{expected_source}",
        positions[0]
    );
    assert_beat(&grid, FAR_TEMPO + 256, expected);
    assert_eq!(starts - start_baseline, 1);
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Duration::from_secs(180)))]
async fn shared_tempo_control_pcm_stays_clean_under_partition_variance() {
    let sources = super::synthetic_sources().await;
    let case = SyncCase {
        decks: 2,
        sample_rate: 48_000,
        ride: TempoRide::Hold(120.0),
        ..SEQUENTIAL_SYNC
    };
    let mut failures = Vec::new();
    for block in [128usize, 256, 512] {
        let mut control =
            ProductHarness::new_for_block(case, &sources, CUE, Audible::Mix, block).await;
        control.request_sync(case).await;
        control.settle(case, 32).await;
        let control_pcm = control
            .capture_frames(case, case.sample_rate as usize * 2, block)
            .await;
        drop(control);

        let mut candidate =
            ProductHarness::new_for_block(case, &sources, CUE, Audible::Mix, block).await;
        candidate.request_sync(case).await;
        candidate.settle(case, 32).await;
        let pre_frames = case.sample_rate as usize / 2;
        let pre = candidate.capture_frames(case, pre_frames, block).await;
        candidate.set_tempo(case, 132.0, true).await;
        let mut pcm = pre;
        pcm.extend(
            candidate
                .capture_frames(
                    case,
                    case.sample_rate as usize + case.sample_rate as usize / 2,
                    block,
                )
                .await,
        );
        let pre_end = pre_frames.min(control_pcm.len() / usize::from(CHANNELS));
        if pcm
            .chunks_exact(usize::from(CHANNELS))
            .zip(control_pcm.chunks_exact(usize::from(CHANNELS)))
            .take(pre_end)
            .any(|(a, b)| a.iter().zip(b).any(|(a, b)| (a - b).abs() > 1e-3))
        {
            failures.push(format!(
                "{block}-frame partition: pre-tempo mix drifted from the control beyond tolerance"
            ));
        }
        let changed = pcm_difference(&control_pcm, &pcm, 0);
        match changed {
            Some(frame) if frame > pre_end => {}
            Some(frame) => failures.push(format!(
                "{block}-frame partition: tempo PCM changed too early at {frame}, pre_end={pre_end}"
            )),
            None => failures.push(format!(
                "{block}-frame partition: tempo edit left PCM identical past the frontier"
            )),
        }
        if !pcm.iter().any(|sample| sample.abs() > 0.01) {
            failures.push(format!(
                "{block}-frame partition: silent mix after shared tempo"
            ));
        }
        failures.append(&mut candidate.failures);
        drop(candidate);
    }
    assert!(
        failures.is_empty(),
        "callback partitions around T must keep tolerances:\n{}",
        failures.join("\n")
    );
}
