//! Whole-path PCM and race proof for `session-timeline-publication` tasks 6.1–6.3.
//!
//! Owner/scope: `tests/crates/sync`. Validation: `just test run -p kithara-sync-tests`.
//!
//! Red-mutation invariants (contract, not left broken in git):
//! - Frontier bypass and cached-interior bypass RED at the Render seam (Wave 2
//!   receipt on tasks 1.1: 4/4 frontier bypass failed; production restored).
//! - Ignoring a second participant refusal RED at the Host owner
//!   (`a_second_member_refusal_preserves_the_root_and_first_lane`).
//! - Timeout/commit races stay single-decision at the Render publication CAS
//!   (`worker_expiry_and_publication_keep_both_pcm_laws_together`).
//! Product cases below exercise the green two-lane path; those unit RED
//! receipts remain the mutation witnesses.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara::{
    dsp::param::SmootherConfig,
    events::TrackId,
    host::{HostCommand, HostOwned, HostSettingsChange},
    platform::tokio::task::spawn_blocking,
    play::{
        CrossfadeCurve, CrossfadeLength, CrossfadeSettings, DeckMixerConfig, PlayError,
        TrackSettings, TrackSettingsChange, WarpControls,
    },
    queue::{Queue, QueueCommand, QueueSettings, Transition},
    warp::{MapPosition, Pitch, WarpConfig, WarpControlsChange},
};
use kithara_command::{Refused, When};
use kithara_integration_tests::{offline::asset_source, waits::wait_for_loader_done};
use kithara_test_fixtures::assets;
use kithara_test_utils::wait_until;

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

    async fn close(self) {
        drop(self.decks);
        self.host.close().await;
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

    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_to(&self, end: usize, block: usize) {
        while self.host.position() < u64::try_from(end).expect("end frame") {
            let remaining = end - usize::try_from(self.host.position()).expect("cursor");
            hang_tick!(format!("render {} through {end}", self.host.position()));
            self.host.render(block.min(remaining)).await;
        }
    }

    async fn capture_take(mut self, block: usize, tempo: Option<(f64, usize)>) -> Take {
        let axis = self.host.session_grid().await.axis();
        if let Some((bpm, at)) = tempo {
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
        let mut expected = HostSettings::builder()
            .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
            .build()
            .trajectory();
        if let Some((bpm, at)) = tempo {
            expected
                .push(frame(at), Tempo::new(bpm).expect("tempo target"))
                .expect("independent owner trajectory accepts the exact tempo frame");
        }
        let expected_beat: f64 = expected.beat_at(frame(END)).into();
        let actual_beat = binding::grid_beat_at(&grid, MapPosition::Session(frame(END)))
            .expect("published Host beat");
        assert_eq!(
            actual_beat, expected_beat,
            "tempo/phase follows the accepted shared frame"
        );
        let events = usdt_trace::events();
        let mut onsets = Vec::new();
        let mut speeds = Vec::new();
        for item in &self.items {
            let capture = Capture::from_events(u64::from(*item), RATE, &events)
                .expect("actual consumed source geometry");
            onsets.push(
                capture
                    .first_frame()
                    .map(|value| usize::try_from(value).expect("nonnegative onset")),
            );
            speeds.push(capture);
        }
        let take = Take {
            samples,
            onsets,
            speeds,
            tempo_at: tempo.map(|(_, at)| at),
        };
        Self::close(self).await;
        take
    }
}

struct Take {
    samples: Vec<f32>,
    onsets: Vec<Option<usize>>,
    speeds: Vec<Capture>,
    tempo_at: Option<usize>,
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

async fn two_sounding_take(block: usize, tempo: Option<(f64, usize)>) -> Take {
    let mut fixture = Fixture::new(2, 0..END, 512).await;
    fixture.warm_two_sounding().await;
    fixture.capture_take(block, tempo).await
}

// --- 6.1: two sounding tracks + tempo edit at T ---

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::blocks_128(128)]
#[case::blocks_256(256)]
#[case::blocks_512(512)]
async fn two_sounding_tracks_share_one_tempo_frontier(#[case] block: usize) {
    let control = two_sounding_take(block, None).await;
    let actual = two_sounding_take(block, Some((60.0, TEMPO_AT))).await;
    assert_eq!(control.onsets[0], Some(FIRST));
    assert_eq!(actual.onsets[0], Some(FIRST));
    assert_eq!(control.onsets[1], Some(PEER_START));
    assert_eq!(actual.onsets[1], Some(PEER_START));
    prefix_matches(&control, &actual, TEMPO_AT);
    assert_eq!(
        pcm_difference(&control.samples, &actual.samples, WARM),
        Some(TEMPO_AT),
        "both sounding lanes change only at the shared admitted frame T"
    );
    assert_eq!(actual.tempo_at, Some(TEMPO_AT));
    for capture in &actual.speeds {
        assert!(
            capture.first_frame().is_some(),
            "each sounding lane keeps an independent onset under the shared tempo"
        );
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
    let mut rig = ProductHarness::new_with_track(
        case,
        &sources,
        CUE,
        Audible::Mix,
        keylock_settings(),
        vec![],
    )
    .await;
    rig.request_sync(case).await;
    let warm = case.sample_rate as usize;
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
            .keylock_reference(case, deck, warm, keylock_settings().controls())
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
    for (deck, expected) in expected.iter().enumerate() {
        let retained = &after[after.len().saturating_sub(expected.len())..];
        KeylockReference::check(retained, expected, case.sample_rate, 150.0)
            .unwrap_or_else(|error| panic!("deck {deck} key-lock check: {error}"));
    }
    assert!(
        i64::from(issued) < i64::try_from(rig.host.position()).expect("cursor"),
        "shared tempo advanced the session while key-lock stayed armed"
    );
    drop(rig);
}

// --- 6.2: refusal, overtake, owner delay, exact deadline, timeout/commit ---

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn an_exact_late_tempo_is_refused_on_two_sounding_lanes() {
    let mut fixture = Fixture::new(2, 0..END, 512).await;
    fixture.warm_two_sounding().await;
    fixture.render_to(TEMPO_AT + 64, 512).await;
    let refused = fixture
        .configure_tempo(60.0, TEMPO_AT)
        .await
        .expect_err("exact late tempo must refuse");
    assert!(
        matches!(refused, PlayError::Late),
        "exact deadline stays exact: {refused:?}"
    );
    let control = two_sounding_take(512, None).await;
    let after = fixture.capture_take(512, None).await;
    prefix_matches(&control, &after, TEMPO_AT.min(END - 1));
    assert_eq!(after.onsets[0], Some(FIRST));
    assert_eq!(after.onsets[1], Some(PEER_START));
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_late_exact_start_leaves_the_peer_sounding() {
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
    assert!(
        matches!(
            answer,
            Err(Refused::Owner(kithara::queue::QueueError::Play(
                PlayError::Late
            )))
        ),
        "exact start deadline refuses without retiming: {answer:?}"
    );
    fixture.render_to(END, 512).await;
    let samples = fixture.tap.drain();
    assert!(
        samples.iter().any(|sample| *sample != 0.0),
        "peer lane keeps sounding after the refused exact start"
    );
    assert_eq!(stream_starts() - fixture.start_baseline, 1);
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn seeking_past_a_pending_frontier_refuses_the_overtaken_tempo() {
    let mut fixture = Fixture::new(2, 0..END + 4_096, 512).await;
    fixture.warm_two_sounding().await;
    let pending = TEMPO_AT + 512;
    fixture
        .configure_tempo(60.0, pending)
        .await
        .expect("future tempo admitted while both lanes sound");
    let control = fixture.decks[0].control().clone();
    fixture
        .host
        .run(move || control.seek(8.0).expect("seek past the pending frontier"))
        .await;
    fixture.render_to(pending + 1_024, 512).await;
    let late = fixture
        .configure_tempo(90.0, pending)
        .await
        .expect_err("producer overtake of the shared frontier refuses the stale exact frame");
    assert!(
        matches!(late, PlayError::Late | PlayError::Superseded),
        "overtaken frontier stays protected: {late:?}"
    );
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn owner_delay_keeps_refill_while_a_shared_tempo_waits() {
    let control = two_sounding_take(512, None).await;
    let mut fixture = Fixture::new(2, 0..END, 512).await;
    fixture.warm_two_sounding().await;
    fixture
        .configure_tempo(60.0, TEMPO_AT)
        .await
        .expect("shared tempo waits at its exact frame");
    // Owner stays idle across many worker quanta: only render advances PCM.
    for _ in 0..8 {
        let _ = fixture.host.render(128).await;
    }
    assert!(
        fixture.host.position() < u64::try_from(TEMPO_AT).expect("frontier"),
        "owner delay must not jump past the accepted frontier"
    );
    let delayed = fixture.capture_take(512, None).await;
    // Tempo was already admitted before the delay; capture_take(None) only
    // continues the already-accepted law, so pre-T PCM still matches control.
    prefix_matches(&control, &delayed, TEMPO_AT);
    assert_eq!(
        pcm_difference(&control.samples, &delayed.samples, WARM),
        Some(TEMPO_AT),
        "delayed owner still applies the previously accepted shared frontier"
    );
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_tight_exact_deadline_keeps_one_shared_outcome() {
    let mut fixture = Fixture::new(2, 0..END, 128).await;
    fixture.warm_two_sounding().await;
    let cursor = usize::try_from(fixture.host.position()).expect("cursor");
    let tight = cursor + 256;
    match fixture.configure_tempo(60.0, tight).await {
        Ok(()) => {
            fixture.render_to(tight + 1_024, 128).await;
            let grid = fixture.host.session_grid().await;
            let mut expected = HostSettings::builder()
                .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
                .build()
                .trajectory();
            expected
                .push(frame(tight), Tempo::new(60.0).expect("tempo"))
                .expect("accepted tight deadline");
            let expected: f64 = expected.beat_at(frame(tight + 512)).into();
            let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(tight + 512)))
                .expect("published beat");
            assert_eq!(
                actual, expected,
                "timeout/commit race resolves to one shared accepted frame"
            );
        }
        Err(PlayError::Late) => {
            // The frontier expired before both lanes voted: one refusal, no
            // partial apply. Same single-decision outcome as the Render CAS.
            let grid = fixture.host.session_grid().await;
            let expected: f64 = HostSettings::builder()
                .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
                .build()
                .trajectory()
                .beat_at(frame(tight))
                .into();
            let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(tight)))
                .expect("unchanged beat");
            assert_eq!(
                actual, expected,
                "refused tight deadline leaves prior tempo"
            );
        }
        Err(other) => panic!("unexpected tight-deadline outcome: {other:?}"),
    }
    assert_eq!(stream_starts() - fixture.start_baseline, 1);
    Fixture::close(fixture).await;
}

// --- 6.3: far-future replacement and conflicting seek ---

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_tempo_supersedes_the_old_action() {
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
    let grid = fixture.host.session_grid().await;
    let mut expected = HostSettings::builder()
        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
        .build()
        .trajectory();
    expected
        .push(frame(FAR_TEMPO), Tempo::new(90.0).expect("replacement"))
        .expect("replacement trajectory");
    let expected: f64 = expected.beat_at(frame(FAR_TEMPO + 512)).into();
    let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(FAR_TEMPO + 512)))
        .expect("published beat");
    assert_eq!(
        actual, expected,
        "old far-future tempo does not resurrect after replacement"
    );
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_refused_tempo_replacement_keeps_the_prior_accepted_tempo() {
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
    assert!(
        matches!(refused, PlayError::Late),
        "rejected replacement stays exact: {refused:?}"
    );
    let grid = fixture.host.session_grid().await;
    let mut expected = HostSettings::builder()
        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
        .build()
        .trajectory();
    expected
        .push(frame(FAR_TEMPO), Tempo::new(60.0).expect("prior tempo"))
        .expect("prior trajectory");
    let expected: f64 = expected.beat_at(frame(FAR_TEMPO + 512)).into();
    let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(FAR_TEMPO + 512)))
        .expect("published beat");
    assert_eq!(
        actual, expected,
        "rejected replacement leaves the prior accepted tempo live"
    );
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_start_does_not_resurrect_the_old_start() {
    let mut fixture = Fixture::new(2, 0..FAR_START + 2_048, 512).await;
    let prepared = usize::try_from(fixture.host.position()).expect("prepared cursor");
    let silent = fixture.host.render(SEATED.saturating_sub(prepared)).await;
    assert!(silent.iter().all(|sample| *sample == 0.0));
    fixture.play(0, When::At(frame(FIRST))).await;
    fixture.render_to(WARM, 512).await;
    // Deck 1 stays prepared and silent; only the last admitted far-future
    // start may create its first onset.
    fixture
        .post(
            1,
            QueueCommand::Play {
                at: When::At(frame(FAR_START)),
            },
        )
        .await
        .expect("far-future start accepted");
    let later = FAR_START + 1_024;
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
    assert_ne!(
        onset,
        Some(FAR_START),
        "superseded far-future start must not resurrect"
    );
    assert_eq!(onset, Some(later));
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_fade_keeps_independent_tempo() {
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
    let control = fixture.decks[0].control().clone();
    fixture
        .host
        .run(move || {
            control
                .set_crossfade_settings(CrossfadeSettings {
                    duration: CrossfadeLength::Seconds(0.0),
                    ..settings
                })
                .expect("replace future fade defaults without touching accepted tempo");
        })
        .await;
    fixture.render_to(TEMPO_AT + 512, 512).await;
    let grid = fixture.host.session_grid().await;
    let mut expected = HostSettings::builder()
        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
        .build()
        .trajectory();
    expected
        .push(
            frame(TEMPO_AT),
            Tempo::new(60.0).expect("independent tempo"),
        )
        .expect("tempo trajectory");
    let expected: f64 = expected.beat_at(frame(TEMPO_AT + 256)).into();
    let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(TEMPO_AT + 256)))
        .expect("published beat");
    assert_eq!(
        actual, expected,
        "fade replacement must not disturb the independent accepted tempo"
    );
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::seek_before_frontier(TEMPO_AT - 1_024)]
#[case::seek_after_frontier(TEMPO_AT + 1_024)]
async fn conflicting_seek_around_the_frontier_keeps_independent_actions(#[case] seek_at: usize) {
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
                .seek(4.5)
                .expect("conflicting seek around the frontier")
        })
        .await;
    fixture.render_to(FAR_TEMPO + 512, 512).await;
    let grid = fixture.host.session_grid().await;
    let mut expected = HostSettings::builder()
        .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
        .build()
        .trajectory();
    expected
        .push(frame(TEMPO_AT), Tempo::new(60.0).expect("first tempo"))
        .expect("first step");
    expected
        .push(frame(FAR_TEMPO), Tempo::new(90.0).expect("later tempo"))
        .expect("independent later step");
    let expected: f64 = expected.beat_at(frame(FAR_TEMPO + 256)).into();
    let actual = binding::grid_beat_at(&grid, MapPosition::Session(frame(FAR_TEMPO + 256)))
        .expect("published beat");
    assert_eq!(
        actual, expected,
        "seek before/after the frontier must not resurrect superseded tempos or drop independent ones"
    );
    assert_eq!(stream_starts() - fixture.start_baseline, 1);
    Fixture::close(fixture).await;
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Duration::from_secs(120)))]
async fn shared_tempo_control_pcm_stays_clean_under_partition_variance() {
    // Product-path partition variance beside the OfflineHostHarness cases:
    // the existing bound tempo oracle keeps its tolerances while two decks sync.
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
            .capture_frames(case, case.sample_rate as usize, block)
            .await;
        drop(control);

        let mut candidate =
            ProductHarness::new_for_block(case, &sources, CUE, Audible::Mix, block).await;
        candidate.request_sync(case).await;
        candidate.settle(case, 32).await;
        let pre = candidate
            .capture_frames(case, case.sample_rate as usize / 2, block)
            .await;
        candidate.set_tempo(case, 132.0, true).await;
        let mut pcm = pre;
        pcm.extend(
            candidate
                .capture_frames(case, case.sample_rate as usize, block)
                .await,
        );
        if pcm
            .chunks_exact(usize::from(CHANNELS))
            .zip(control_pcm.chunks_exact(usize::from(CHANNELS)))
            .take(case.sample_rate as usize / 4)
            .any(|(a, b)| a.iter().zip(b).any(|(a, b)| (a - b).abs() > 1e-3))
        {
            failures.push(format!(
                "{block}-frame partition: pre-tempo mix drifted from the control beyond tolerance"
            ));
        }
        if !pcm.iter().any(|sample| sample.abs() > 0.01) {
            failures.push(format!(
                "{block}-frame partition: silent mix after shared tempo"
            ));
        }
        failures.extend(candidate.failures.drain(..));
        drop(candidate);
    }
    assert!(
        failures.is_empty(),
        "callback partitions around T must keep tolerances:\n{}",
        failures.join("\n")
    );
}
