#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara::{
    command::{PublicationGuard, PublicationState, Refused, Rejection, Ticket, When},
    dsp::param::SmootherConfig,
    effects::reverb::{Decay, ReverbConfig},
    events::TrackId,
    host::{HostCommand, HostSettingsChange, HostSettled},
    link::SyncStatus,
    platform::tokio::task::spawn_blocking,
    play::{
        CrossfadeCurve, CrossfadeLength, CrossfadeSettings, DeckFxChange, DeckMixerConfig,
        PlayError, RouteKnob, Settled, TrackSettings, TrackSettingsChange, TrackStatus,
        WarpControls,
    },
    queue::{QueueCommand, QueueSettings, Transition},
    render::bridge::DeckEvent,
    warp::{MapPosition, Pitch, WarpConfig, WarpControlsChange},
};
use kithara_integration_tests::{
    offline::{
        AdmittedTempo, PublicationLog, PublicationOwner, asset_source,
        effect_reference::capture_slot,
        linked::{LinkCapture, LinkReceiptOrigin},
    },
    waits::wait_for_loader_done,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::{TestTempDir, wait_until};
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
const WARM_AFTER_FIRST: usize = 512;
const PEER_AFTER_WARM: usize = 1_024 + 11;
const TEMPO_AFTER_WARM: usize = 2_048 + 23;
const MEASURED_AFTER_TEMPO: usize = 3_072;
const FAR_TEMPO_AFTER: usize = 8_192;
const FAR_START_AFTER: usize = 6_144;
const FAR_FADE_AFTER: usize = 10_240;
const HOST_TEMPO: f64 = 132.0;
const RATE_TOLERANCE: f64 = 0.08;

#[derive(Clone, Copy, Debug)]
struct Axes {
    first: usize,
    warm: usize,
    peer: usize,
    tempo: usize,
    end: usize,
    far_tempo: usize,
    far_start: usize,
    far_fade: usize,
    lead: usize,
}

enum Readiness {
    /// Future starts stay exact on a bounded ring. Sync is not required.
    Scheduled,
    /// Shared source-rate publication needs both lanes sounding and synced.
    SoundingSynced,
}

fn frame(value: usize) -> SessionFrame {
    SessionFrame::new(i64::try_from(value).expect("bounded session frame"))
}

fn source_config(source: ResourceSrc) -> ResourceConfig<TestPools> {
    ResourceConfig::for_src(source)
        .store(memory_asset_store())
        .build()
}

fn publication_grid() -> BeatGridModel {
    BeatGridModel::try_from(RawBeatGrid {
        schema_version: SCHEMA_VERSION,
        model_id: "publication".to_owned(),
        revision: 1,
        state: BeatGridState::Final,
        duration: None,
        bpm: 120.0,
        beats: (0..32u32)
            .map(|ordinal| GridBeat {
                at: f64::from(ordinal) * 0.5,
                ordinal: i64::from(ordinal),
            })
            .collect(),
        meter: None,
    })
    .expect("two-beat spacing is a grid")
}

fn axes_from(first: usize, warm: usize, peer: usize, tempo: usize, lead: usize) -> Axes {
    Axes {
        first,
        warm,
        peer,
        tempo,
        end: tempo + MEASURED_AFTER_TEMPO,
        far_tempo: tempo + FAR_TEMPO_AFTER,
        far_start: tempo + FAR_START_AFTER,
        far_fade: tempo + FAR_FADE_AFTER,
        lead,
    }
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
    let scale = actual.abs().max(expected.abs()).max(1.0);
    assert!(
        (actual - expected).abs() <= f64::EPSILON * scale,
        "session beat at {at}: {actual} vs {expected}"
    );
}

fn write_saw(dir: &TestTempDir, phase: u32) -> String {
    let rate = 44_100_u32;
    let frames = rate * 30;
    let mut body = Vec::with_capacity(usize::try_from(frames).expect("frames") * 4);
    for index in 0..frames {
        let sample = i16::try_from((index.wrapping_add(phase) % 2_000) * 16).expect("saw sample");
        body.extend_from_slice(&sample.to_le_bytes());
        body.extend_from_slice(&sample.to_le_bytes());
    }
    let mut wav = Vec::with_capacity(44 + body.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(
        &u32::try_from(36 + body.len())
            .expect("wav size")
            .to_le_bytes(),
    );
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * 4).to_le_bytes());
    wav.extend_from_slice(&4_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&u32::try_from(body.len()).expect("data size").to_le_bytes());
    wav.extend_from_slice(&body);
    dir.write(&format!("saw-{phase}.wav"), &wav)
        .display()
        .to_string()
}

struct Fixture {
    host: OfflineHostHarness<TestPools, PublicationOwner<LinkedOwner<TestPools>>>,
    decks: Vec<LinkedQueueHandle<TestPools>>,
    items: Vec<TrackId>,
    tap: TapProbe,
    axes: Axes,
    start_baseline: usize,
    block: usize,
    log: Arc<Mutex<PublicationLog>>,
    _trace: usdt_trace::Scope,
    _source_dir: TestTempDir,
}

impl Fixture {
    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn new(count: usize, block: usize, readiness: Readiness) -> Self {
        Self::open(count, block, readiness, false).await
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn open(count: usize, block: usize, readiness: Readiness, varying: bool) -> Self {
        assert!((1..=3).contains(&count));
        assert!(block > 0);
        let trace = usdt_trace::scope();
        let start_baseline = stream_starts();
        let pools = pools();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
        let settings = HostSettings::builder()
            .sample_rate(NonZeroU32::new(RATE).expect("sample rate"))
            .build();
        let trajectory = settings.trajectory();
        let log = Arc::new(Mutex::new(PublicationLog::default()));
        let owner_log = Arc::clone(&log);
        let source_dir = TestTempDir::new();
        let host = OfflineHostHarness::layered(
            HostConfig::offline(pools)
                .max_block_frames(
                    NonZeroU32::new(u32::try_from(block).expect("block")).expect("block"),
                )
                .settings(settings)
                .build(),
            None,
            move |core| {
                PublicationOwner::new(
                    LinkedHost::new(LinkedHostConfig::builder().inner(core).build()),
                    owner_log,
                )
            },
        )
        .await
        .expect("offline product Host");
        let _ = host.render(block).await;
        let mut decks = Vec::new();
        let mut items = Vec::new();
        let sources: Vec<String> = if varying {
            (0..count)
                .map(|lane| write_saw(&source_dir, u32::try_from(lane).expect("lane") * 1_000))
                .collect()
        } else {
            [
                assets::fixed_constant_wav_cd_fifth_1323000(),
                assets::fixed_constant_wav_cd_three_tenths_1323000(),
                assets::fixed_constant_wav_cd_tenth_1323000(),
            ]
            .into_iter()
            .take(count)
            .map(|asset| asset_source(&asset))
            .collect()
        };
        for source in sources {
            let observation = Arc::new(Mutex::new(LinkObservation {
                mixer: Some(kithara::render::bridge::DeckSnapshot::default()),
                capture: Some(LinkCapture::default()),
                ..LinkObservation::default()
            }));
            let queue = Queue::new(
                QueueConfig::with_factory(LinkedFactory::new(
                    LinkedConfig::builder()
                        .inner(ObservedFactory::new(observation.clone()))
                        .settings(LinkConfig::default())
                        .trajectory(trajectory.clone())
                        .build(),
                ))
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
                .prep(
                    ResourcePrep::builder()
                        .worker(worker.clone())
                        .block_on_underrun(true)
                        .warp(
                            WarpConfig::builder()
                                .render_quantum_frames(
                                    NonZeroUsize::new(block.min(128)).expect("render quantum"),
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
                .expect("resident queue");
            let source = source_config(ResourceSrc::parse(&source).expect("local PCM source"));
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
        let tap = host
            .attach_tap(Tap::Master, 2)
            .await
            .expect("placeholder master tap");
        let mut fixture = Self {
            host,
            decks,
            items,
            tap,
            axes: axes_from(0, 0, 0, 0, block),
            start_baseline,
            block,
            log,
            _trace: trace,
            _source_dir: source_dir,
        };
        match readiness {
            Readiness::Scheduled => fixture.place_scheduled_axes(),
            Readiness::SoundingSynced => fixture.sound_synced().await,
        }
        fixture.attach_measured_tap().await;
        fixture
    }

    fn place_scheduled_axes(&mut self) {
        let now = usize::try_from(self.host.position()).expect("cursor");
        let first = now + self.block;
        let warm = first + WARM_AFTER_FIRST;
        let peer = warm + PEER_AFTER_WARM;
        let tempo = warm + TEMPO_AFTER_WARM;
        self.axes = axes_from(first, warm, peer, tempo, self.block);
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn sound_synced(&mut self) {
        let now = usize::try_from(self.host.position()).expect("cursor");
        let first = now + self.block;
        let peer = first + WARM_AFTER_FIRST + PEER_AFTER_WARM;
        self.play(0, When::At(frame(first))).await;
        if self.decks.len() > 1 {
            self.play(1, When::At(frame(peer))).await;
        }
        self.render_until(peer + self.block).await;
        for (index, item) in self.items.clone().into_iter().enumerate() {
            let deck_id = self.decks[index].id();
            self.host
                .send(LinkedHostCommand::Grid {
                    deck: deck_id,
                    answer: GridAnswer {
                        item,
                        model: Ok(publication_grid()),
                    },
                })
                .await
                .expect("grid reaches the sounding deck");
            self.host
                .send(LinkedHostCommand::Sync {
                    deck: deck_id,
                    on: true,
                })
                .await
                .expect("sync reaches the sounding deck");
        }
        self.render_blocks(16, self.block).await;
        assert!(
            self.decks.iter().all(participant_ready) && self.fresh_pcm(),
            "sounding lanes did not publish fresh PCM after sync"
        );
        let warm = usize::try_from(self.host.position()).expect("ready cursor");
        let lead = self.tempo_lead();
        let tempo = warm + lead + 23;
        let onsets = self.consumed_onsets();
        let first = onsets.first().copied().flatten().unwrap_or(first);
        let peer = onsets.get(1).copied().flatten().unwrap_or(peer);
        self.axes = axes_from(first, warm, peer, tempo, lead);
        assert!(
            self.axes.tempo >= warm + lead,
            "shared tempo must sit on the far side of the delivery lead"
        );
    }

    fn tempo_lead(&self) -> usize {
        let quantum = self.block.min(128);
        let ring_floor = (10 + 1) * quantum - 1;
        let observed = self
            .decks
            .iter()
            .filter_map(|deck| {
                deck.observe(|observation| {
                    observation.tracks.iter().find_map(|track| {
                        matches!(track.track.status, TrackStatus::Playing { .. }).then_some(
                            self.block
                                + track.track.ring_depth.get()
                                + track.track.engine_latency.get()
                                + track.track.declick.get(),
                        )
                    })
                })
            })
            .max()
            .unwrap_or(self.block);
        observed.max(self.block + ring_floor + self.block)
    }

    fn consumed_onsets(&self) -> Vec<Option<usize>> {
        self.items
            .iter()
            .map(|item| {
                Capture::for_track(u64::from(*item), RATE)
                    .ok()
                    .and_then(|capture| capture.first_frame())
                    .map(|frame| usize::try_from(frame).expect("nonnegative onset"))
            })
            .collect()
    }

    fn fresh_pcm(&self) -> bool {
        self.decks.iter().all(|deck| {
            deck.observe(|observation| {
                observation.mixer.as_ref().is_some_and(|mixer| {
                    mixer
                        .slots
                        .iter()
                        .any(|slot| slot.source.is_some_and(|source| source.frames > 0))
                })
            })
        })
    }

    fn cursor(&self) -> usize {
        usize::try_from(self.host.position()).expect("cursor")
    }

    #[kithara::flash(io)]
    async fn attach_measured_tap(&mut self) {
        let frames = self.axes.far_fade + 4_096;
        let _ = self.host.detach_tap(Tap::Master).await;
        self.tap = self
            .host
            .attach_tap(Tap::Master, frames.saturating_mul(2))
            .await
            .expect("bounded master capture");
        let _ = self.tap.drain();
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
                    .map(drop)
            })
            .await
    }

    async fn close(self) -> usize {
        let Self {
            host,
            decks,
            _trace,
            _source_dir,
            ..
        } = self;
        let starts = stream_starts();
        drop(decks);
        drop(_trace);
        host.close().await;
        drop(_source_dir);
        starts
    }

    async fn warm_two_sounding(&mut self) {
        self.play(0, When::At(frame(self.axes.first))).await;
        self.render_until(self.axes.warm).await;
        let _ = self.tap.drain();
        if self.decks.len() > 1 {
            self.play(1, When::At(frame(self.axes.peer))).await;
        }
    }

    async fn configure_tempo(&self, bpm: f64, at: usize) -> Result<(), PlayError> {
        self.host
            .send(LinkedHostCommand::Host(HostCommand::Configure(
                HostSettingsChange::Tempo(Tempo::new(bpm).expect("tempo target")),
                When::At(frame(at)),
            )))
            .await
    }

    async fn post_tempo_ticket(
        &self,
        bpm: f64,
        at: usize,
    ) -> (
        Ticket<PlayError, Option<kithara::command::Seq>>,
        kithara::command::Seq,
    ) {
        let tempo = Tempo::new(bpm).expect("tempo target");
        let at_frame = frame(at);
        let ticket = self
            .host
            .with(move |host| {
                host.send(LinkedHostCommand::Host(HostCommand::Configure(
                    HostSettingsChange::Tempo(tempo),
                    When::At(at_frame),
                )))
            })
            .await
            .expect("tempo command posted");
        let seq = ticket.seq();
        (ticket, seq)
    }

    /// Holds the second sounding lane at the pending frontier.
    ///
    /// The owner admits the root before the second lane votes.
    async fn hold_second_vote_at_pending(&self) -> (AdmittedTempo, PublicationGuard) {
        let pending = self.axes.tempo;
        assert!(
            self.decks.iter().all(participant_ready),
            "both lanes are sounding participants"
        );
        self.decks[1].hold_tempo_vote();
        self.configure_tempo(60.0, pending)
            .await
            .expect("the owner admits the pending tempo");
        self.render_until_vote(1, PublicationState::Preparing).await;
        let root = self.admitted_root(60.0, pending);
        assert!(
            self.root_settlements(root.seq).is_empty(),
            "the root has no terminal outcome while the second vote is held"
        );
        assert!(self.cursor() < pending);
        assert!(
            self.decks[0].observe(|observation| !observation.speeds.is_empty()),
            "the first lane prepares while the second vote is held"
        );
        let guard = self.decks[1]
            .publication_guard()
            .expect("the held vote captured the publication");
        assert_eq!(guard.state(), PublicationState::Preparing);
        (root, guard)
    }

    fn hold_owner(&self, hold: bool) {
        self.log.lock().hold_passes = hold;
    }

    fn admitted_root(&self, bpm: f64, at: usize) -> AdmittedTempo {
        let at = frame(at);
        self.log
            .lock()
            .admitted
            .iter()
            .rev()
            .find(|item| item.at == at && (item.tempo.beats_per_minute() - bpm).abs() < 1.0e-6)
            .copied()
            .expect("owner admitted the root tempo")
    }

    fn root_settlements(&self, seq: kithara::command::Seq) -> Vec<HostSettled> {
        self.log.lock().settlements(seq)
    }

    /// The peer applies the prior tempo before a later hold. One block is not
    /// enough when that vote is still queued: the hold then captures it, and
    /// the replacement has not been admitted.
    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_until_speed(&self, deck: usize, at: usize) {
        let at_frame = frame(at);
        for _ in 0..32 {
            let applied = self.decks[deck].observe(|observation| {
                observation
                    .speeds
                    .iter()
                    .any(|speed| speed.at == When::At(at_frame))
            });
            if applied {
                return;
            }
            hang_tick!(format!("wait for deck {deck} speed at {at}"));
            self.host.render(self.block).await;
        }
        panic!("deck {deck} did not apply a speed at {at}");
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_until_vote(&self, deck: usize, state: PublicationState) {
        for _ in 0..32 {
            if self.decks[deck]
                .publication_guard()
                .is_some_and(|guard| guard.state() == state)
            {
                return;
            }
            hang_tick!(format!("wait for tempo vote {state:?}"));
            self.host.render(self.block).await;
        }
        let seen = self.decks[deck]
            .publication_guard()
            .map(|guard| guard.state());
        panic!("tempo vote did not reach {state:?}: {seen:?}");
    }

    async fn render_until_vote_before(
        &self,
        guard: &PublicationGuard,
        before: usize,
    ) -> PublicationState {
        const STEP: usize = 128;
        while self.cursor() + 1 < before {
            let state = guard.state();
            if state != PublicationState::Preparing {
                return state;
            }
            let remaining = (before - 1) - self.cursor();
            self.render_blocks(1, STEP.min(remaining)).await;
        }
        wait_until(
            Duration::from_secs(5),
            "producer frontier past pending aborts tempo vote",
            || guard.state() != PublicationState::Preparing,
        )
        .await
        .expect("producer frontier must settle unpublished tempo vote");
        guard.state()
    }

    fn lane_speed_applied(&self, deck: usize, at: usize) -> bool {
        let item = self.items[deck];
        let due = When::At(frame(at));
        self.decks[deck].observe(|observation| {
            observation.speeds.iter().any(|speed| {
                speed.item == item
                    && speed.at == due
                    && observation.placement_receipts.iter().any(|(owner, origin, receipt)| {
                        *owner == item
                            && *origin == LinkReceiptOrigin::Lane
                            && matches!(receipt, Settled::Applied { seq, .. } if *seq == speed.seq)
                    })
            })
        })
    }

    /// Renders, never past frame `by`, until the deck's lane has applied the
    /// speed due at `at`. A lane batch is refused while an accepted speed
    /// awaits it.
    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_until_speed_applied(&self, deck: usize, at: usize, by: usize) {
        loop {
            if self.lane_speed_applied(deck, at) {
                return;
            }
            let cursor = self.cursor();
            assert!(
                cursor < by,
                "deck {deck} has no lane receipt for its speed at {at} by frame {by}; \
                 cursor {cursor}"
            );
            hang_tick!(format!("wait for deck {deck} speed receipt at {cursor}"));
            self.host.render(self.block.min(by - cursor)).await;
        }
    }

    async fn wait_ticket(
        &self,
        ticket: Ticket<PlayError, Option<kithara::command::Seq>>,
    ) -> Result<(), PlayError> {
        let remaining = Duration::from_secs(30);
        let answer = spawn_blocking(move || ticket.wait_until(Instant::now() + remaining))
            .await
            .expect("tempo ticket joins")
            .ok()
            .expect("tempo ticket answers");
        answer.map(drop).map_err(|refused| match refused {
            Refused::Owner(error) => error,
            Refused::Unanswered => PlayError::SessionGone {
                reason: "the owner dropped a tempo unanswered",
            },
        })
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_until(&self, end: usize) {
        while self.cursor() < end {
            let remaining = end - self.cursor();
            hang_tick!(format!("render {} through {end}", self.host.position()));
            self.host.render(self.block.min(remaining)).await;
        }
    }

    #[kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn render_blocks(&self, blocks: usize, frames: usize) {
        for _ in 0..blocks {
            hang_tick!(format!("render block at {}", self.host.position()));
            self.host.render(frames.min(self.block)).await;
        }
    }

    fn assert_no_underrun(&self) {
        for (index, deck) in self.decks.iter().enumerate() {
            let underran = deck.observe(|observation| {
                observation.capture.as_ref().is_some_and(|capture| {
                    capture
                        .faults
                        .iter()
                        .any(|event| matches!(event, DeckEvent::UnderrunStarted { .. }))
                })
            });
            assert!(
                !underran,
                "deck {index} underran inside the measured window"
            );
        }
    }

    async fn capture_take(mut self, admit: Option<(f64, usize)>, oracle: &[(usize, f64)]) -> Take {
        let axis = self.host.session_grid().await.axis();
        let axes = self.axes;
        if let Some((bpm, at)) = admit {
            self.configure_tempo(bpm, at)
                .await
                .expect("fixed tempo frame admitted");
        }
        self.render_until(axes.end).await;
        self.assert_no_underrun();
        let samples = self.tap.drain();
        assert_eq!(self.tap.drops(), 0);
        assert_eq!(samples.len(), (axes.end - axes.warm) * 2);
        let grid = self.host.session_grid().await;
        assert_eq!(grid.axis(), axis, "publication preserves the output epoch");
        assert_eq!(
            stream_starts() - self.start_baseline,
            1,
            "publication never restarts the stream"
        );
        let expected = trajectory_with(oracle);
        let expected_beat: f64 = expected.beat_at(frame(axes.end)).into();
        assert_beat(&grid, axes.end, expected_beat);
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
            axes,
        };
        let _ = Self::close(self).await;
        take
    }
}

fn participant_ready(deck: &LinkedQueueHandle<TestPools>) -> bool {
    deck.observe(|observation| {
        observation.tracks.iter().any(|track| {
            matches!(track.sync, SyncStatus::On)
                && matches!(track.track.status, TrackStatus::Playing { .. })
                && !track.track.pending_lane
        })
    })
}

struct Take {
    samples: Vec<f32>,
    onsets: Vec<Option<usize>>,
    lanes: Vec<Capture>,
    tap_drops: usize,
    axes: Axes,
}

fn stream_starts() -> usize {
    usdt_trace::events()
        .iter()
        .filter(|event| event.target == "kithara_host_probe" && event.probe == "start_stream")
        .count()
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

fn prefix_matches(control: &Take, actual: &Take) {
    assert_eq!(control.axes.warm, actual.axes.warm);
    assert_eq!(control.axes.tempo, actual.axes.tempo);
    let through = control.axes.tempo - control.axes.warm;
    let control_prefix = &control.samples[..through * 2];
    let actual_prefix = &actual.samples[..through * 2];
    assert_eq!(
        control_prefix, actual_prefix,
        "PCM before the shared frontier T must match the untouched control"
    );
}

fn consumed_range(capture: &Capture, requested: Range<usize>) -> Range<usize> {
    let origin = capture
        .first_frame()
        .map(|frame| usize::try_from(frame).expect("nonnegative consumed origin"))
        .expect("lane consumed PCM");
    let start = requested.start.max(origin);
    assert!(
        start < requested.end,
        "requested interval {requested:?} ends before consumed origin {origin}"
    );
    start..requested.end
}

fn source_positions(capture: &Capture, range: Range<usize>) -> Vec<f64> {
    let range = consumed_range(capture, range);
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

fn one_ulp(left: f64, right: f64) -> bool {
    left == right || left.to_bits().abs_diff(right.to_bits()) <= 1
}

fn law_spans(capture: &Capture, range: Range<usize>) -> Vec<(i64, u64)> {
    let range = consumed_range(capture, range);
    capture
        .covered(i64::from(frame(range.start))..i64::from(frame(range.end)))
        .expect("unbroken lane consumption")
        .into_iter()
        .map(|(start, interval)| (start, interval.source.render_revision()))
        .collect()
}

fn activation_frame(spans: &[(i64, u64)]) -> Option<i64> {
    spans
        .windows(2)
        .find(|pair| pair[0].1 != pair[1].1)
        .map(|pair| pair[1].0)
}

/// The activating span is pinned to `at`. Removing it, delaying it by one
/// frame, or splitting its revision onto the next frame each moves the
/// boundary; the captured spans are left unchanged.
fn assert_activation_pinned(spans: &[(i64, u64)], at: i64) {
    assert_eq!(
        activation_frame(spans),
        Some(at),
        "consumed source span activates at {at}, spans={spans:?}"
    );
    let index = spans
        .iter()
        .position(|(start, _)| *start == at)
        .expect("activating span starts at T");
    let mut removed = spans.to_vec();
    removed.remove(index);
    assert_ne!(
        activation_frame(&removed),
        Some(at),
        "removing the activating span must move the boundary"
    );
    let mut delayed = spans.to_vec();
    delayed[index].0 += 1;
    assert_ne!(
        activation_frame(&delayed),
        Some(at),
        "delaying the activating span must move the boundary"
    );
    let mut split = spans.to_vec();
    let revision = split[index].1;
    let previous = split[index.saturating_sub(1)].1;
    split[index].1 = previous;
    split.insert(index + 1, (at + 1, revision));
    assert_ne!(
        activation_frame(&split),
        Some(at),
        "splitting the activating span must move the boundary"
    );
    assert_eq!(activation_frame(spans), Some(at));
}

fn assert_lane_tempo_phase(
    control: &Capture,
    actual: &Capture,
    onset: usize,
    axes: Axes,
    from_bpm: f64,
    to_bpm: f64,
) -> usize {
    let from = onset.max(axes.warm);
    let pre = from..axes.tempo;
    if pre.end > pre.start + 8 {
        let control_pre = source_positions(control, pre.clone());
        let actual_pre = source_positions(actual, pre);
        for (index, (control_at, actual_at)) in control_pre.iter().zip(&actual_pre).enumerate() {
            assert!(
                one_ulp(*control_at, *actual_at),
                "pre-T source position drifted at frame {}: control={control_at} actual={actual_at}",
                from + index
            );
        }
    }
    let spans = law_spans(actual, from..axes.end);
    let boundary = usize::try_from(
        activation_frame(&spans).expect("shared tempo changes the consumed source span"),
    )
    .expect("activation frame");
    assert_activation_pinned(&spans, i64::from(frame(axes.tempo)));
    let post = axes.tempo..(axes.tempo + 256).min(axes.end);
    let control_post = mean_source_rate(control, post.clone());
    let actual_post = mean_source_rate(actual, post);
    if to_bpm < from_bpm {
        assert!(
            actual_post < control_post * 0.9,
            "{to_bpm} BPM after {from_bpm} BPM slows the lane after T: control={control_post} actual={actual_post}"
        );
    } else if to_bpm > from_bpm {
        assert!(
            actual_post > control_post * 1.1,
            "{to_bpm} BPM after {from_bpm} BPM speeds the lane after T: control={control_post} actual={actual_post}"
        );
    }
    boundary
}

async fn two_sounding_take(block: usize, bpm: Option<f64>) -> Take {
    let fixture = Fixture::open(2, block, Readiness::SoundingSynced, true).await;
    let tempo = fixture.axes.tempo;
    let admit = bpm.map(|bpm| (bpm, tempo));
    let oracle: Vec<(usize, f64)> = bpm.map(|bpm| (tempo, bpm)).into_iter().collect();
    fixture.capture_take(admit, &oracle).await
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::blocks_128(128)]
#[case::blocks_256(256)]
#[case::blocks_512(512)]
async fn two_sounding_tracks_share_one_tempo_frontier(#[case] block: usize) {
    let control = two_sounding_take(block, None).await;
    let actual = two_sounding_take(block, Some(60.0)).await;
    assert_eq!(control.axes.first, actual.axes.first);
    assert_eq!(control.onsets[0], Some(control.axes.first));
    assert_eq!(actual.onsets[0], Some(actual.axes.first));
    assert_eq!(control.onsets[1], Some(control.axes.peer));
    assert_eq!(actual.onsets[1], Some(actual.axes.peer));
    prefix_matches(&control, &actual);
    assert_eq!(control.lanes.len(), 2);
    assert_eq!(actual.lanes.len(), 2);
    let mut boundaries = Vec::new();
    for (lane, (control_lane, actual_lane)) in
        control.lanes.iter().zip(actual.lanes.iter()).enumerate()
    {
        let onset = actual.onsets[lane].expect("sounding onset");
        boundaries.push(assert_lane_tempo_phase(
            control_lane,
            actual_lane,
            onset,
            actual.axes,
            120.0,
            60.0,
        ));
    }
    assert_eq!(
        boundaries[0], boundaries[1],
        "both lanes share one consumed frontier"
    );
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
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
        case.decks + 1,
        "the session rack prepares one capture per deck and one for the shared send"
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
    let captured: Vec<Vec<f32>> = inputs
        .iter_mut()
        .filter_map(|input| {
            let pcm = input.drain();
            assert_eq!(input.drops(), 0, "pre-effect capture must not lose PCM");
            pcm.iter().any(|&sample| sample != 0.0).then_some(pcm)
        })
        .collect();
    assert_eq!(
        captured.len(),
        case.decks,
        "the silent shared send leaves one non-silent capture per deck"
    );
    for (deck, (expected, pcm)) in expected.iter().zip(captured).enumerate() {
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
    let (refused, grid, end, expected, start_baseline, axes, lanes, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        let tempo = fixture.axes.tempo;
        let end = fixture.axes.end;
        fixture.render_until(tempo + 64).await;
        let refused = fixture
            .configure_tempo(60.0, tempo)
            .await
            .expect_err("exact late tempo must refuse");
        fixture.render_until(end).await;
        let axes = fixture.axes;
        let lanes: Vec<_> = fixture
            .items
            .iter()
            .map(|item| {
                Capture::for_track(u64::from(*item), RATE)
                    .expect("refused session keeps each lane's source geometry")
            })
            .collect();
        let grid = fixture.host.session_grid().await;
        let expected: f64 = default_trajectory().beat_at(frame(end)).into();
        let start_baseline = fixture.start_baseline;
        (
            refused,
            grid,
            end,
            expected,
            start_baseline,
            axes,
            lanes,
            Fixture::close(fixture),
        )
    };
    let starts = closing.await;
    assert!(
        matches!(refused, PlayError::Late),
        "exact deadline stays exact: {refused:?}"
    );
    assert_beat(&grid, end, expected);
    assert_eq!(starts - start_baseline, 1);
    for (lane, capture) in lanes.iter().enumerate() {
        let onset = capture
            .first_frame()
            .map(|value| usize::try_from(value).expect("nonnegative onset"));
        let expected_onset = if lane == 0 { axes.first } else { axes.peer };
        assert_eq!(
            onset,
            Some(expected_onset),
            "lane {lane} of the refused session keeps its own onset"
        );
        let spans = law_spans(capture, axes.warm..axes.end);
        assert!(
            activation_frame(&spans).is_none(),
            "refused tempo must not change lane {lane}'s consumed source span: {spans:?}"
        );
    }
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_late_exact_start_leaves_the_peer_sounding() {
    let (answer, peer_status, peer_capture, peer, end, start_baseline, closing) = {
        let mut fixture = Fixture::new(2, 512, Readiness::Scheduled).await;
        let peer = fixture.axes.peer;
        let end = fixture.axes.end;
        let peer_item = fixture.items[1];
        fixture.warm_two_sounding().await;
        fixture.render_until(peer + 128).await;
        let _ = fixture.tap.drain();
        let answer = fixture
            .post(
                1,
                QueueCommand::Play {
                    at: When::At(frame(peer)),
                },
            )
            .await;
        fixture.render_until(end).await;
        let peer_status = fixture.decks[1].observe(|observation| {
            observation
                .tracks
                .iter()
                .find_map(|track| (track.track.item == peer_item).then_some(track.track.status))
        });
        let peer_capture =
            Capture::for_track(u64::from(peer_item), RATE).expect("peer source geometry");
        let start_baseline = fixture.start_baseline;
        (
            answer,
            peer_status,
            peer_capture,
            peer,
            end,
            start_baseline,
            Fixture::close(fixture),
        )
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
    assert_eq!(
        peer_status,
        Some(TrackStatus::Playing { since: frame(peer) }),
        "the peer stays on the start that was already sounding"
    );
    let before = law_spans(&peer_capture, peer..(peer + 128));
    let after = law_spans(&peer_capture, (peer + 128)..end);
    let revision = before.last().map(|span| span.1);
    assert!(
        revision.is_some(),
        "the peer consumed its own PCM before the refused start"
    );
    assert!(
        after.iter().all(|span| Some(span.1) == revision),
        "the refused start does not retarget the peer's source span: before={before:?} after={after:?}"
    );
    let positions = source_positions(&peer_capture, (peer + 128)..end.min(peer + 128 + 256));
    assert!(positions.len() > 1, "peer PCM continues after the refusal");
    assert!(
        positions.last() > positions.first(),
        "peer source position keeps advancing after the refusal"
    );
    assert_eq!(starts - start_baseline, 1);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn owner_delay_keeps_refill_while_a_shared_tempo_waits() {
    let control = two_sounding_take(512, None).await;
    let delayed = {
        let fixture = Fixture::open(2, 512, Readiness::SoundingSynced, true).await;
        let tempo = fixture.axes.tempo;
        let before = fixture.cursor();
        fixture.hold_owner(true);
        let (ticket, _) = fixture.post_tempo_ticket(60.0, tempo).await;
        fixture
            .wait_ticket(ticket)
            .await
            .expect("the delayed tempo is admitted before its frame");
        let root = fixture.admitted_root(60.0, tempo);
        assert!(
            fixture.log.lock().settlements(root.seq).is_empty(),
            "the candidate stays pending while the owner pass is held"
        );
        fixture.render_blocks(2, 128).await;
        let refilled = fixture.cursor();
        assert!(
            refilled > before && refilled < tempo,
            "lanes refill without the owner reaching the frontier: {before} -> {refilled}, T={tempo}"
        );
        let capture =
            Capture::for_track(u64::from(fixture.items[0]), RATE).expect("refilled lane geometry");
        let _ = source_positions(&capture, before..refilled);
        assert!(fixture.log.lock().settlements(root.seq).is_empty());
        let log = Arc::clone(&fixture.log);
        let root_seq = root.seq;
        fixture.hold_owner(false);
        let take = { fixture.capture_take(None, &[(tempo, 60.0)]).await };
        let settlements = log.lock().settlements(root_seq);
        assert!(
            settlements.iter().any(|settled| {
                matches!(
                    settled,
                    HostSettled::Settings { seq, outcome: Ok(at), .. }
                        if *seq == root_seq && *at == frame(tempo)
                )
            }),
            "resuming the owner commits the admitted tempo: {settlements:?}"
        );
        take
    };
    prefix_matches(&control, &delayed);
    assert_eq!(delayed.tap_drops, 0);
    assert_eq!(control.tap_drops, 0);
    assert_eq!(
        delayed.samples.len(),
        control.samples.len(),
        "owner delay retains the same coverage as the control"
    );
    let mut boundaries = Vec::new();
    for (lane, (control_lane, actual_lane)) in
        control.lanes.iter().zip(delayed.lanes.iter()).enumerate()
    {
        let onset = delayed.onsets[lane].expect("sounding onset");
        boundaries.push(assert_lane_tempo_phase(
            control_lane,
            actual_lane,
            onset,
            delayed.axes,
            120.0,
            60.0,
        ));
    }
    assert_eq!(
        boundaries[0], boundaries[1],
        "both lanes share one consumed frontier after the owner resumes"
    );
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_commit_racing_expiry_keeps_one_shared_outcome() {
    let (outcome, grid, start_baseline, tight, lane_rates, closing) = {
        let fixture = Fixture::new(2, 128, Readiness::SoundingSynced).await;
        let cursor = fixture.cursor();
        let tight = cursor + fixture.axes.lead;
        let warm = fixture.axes.warm;
        let (ticket, _) = fixture.post_tempo_ticket(60.0, tight).await;
        fixture.render_until(tight + 1_024).await;
        let outcome = fixture.wait_ticket(ticket).await;
        let grid = fixture.host.session_grid().await;
        let start_baseline = fixture.start_baseline;
        let lane_rates: Vec<_> = fixture
            .items
            .iter()
            .map(|item| {
                let capture = Capture::for_track(u64::from(*item), RATE).expect("lane geometry");
                (
                    mean_source_rate(&capture, warm..(warm + 512).min(tight)),
                    mean_source_rate(&capture, tight..(tight + 512)),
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
            for (before, after) in &lane_rates {
                assert!(
                    *after + RATE_TOLERANCE < *before,
                    "accepted tight commit slows both lanes together: before={before} after={after}"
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

fn settings_error(settled: &[HostSettled], seq: kithara::command::Seq) -> bool {
    settled.iter().any(|item| {
        matches!(
            item,
            HostSettled::Settings { seq: answered, outcome: Err(_), .. } if *answered == seq
        )
    })
}

fn settings_applied(settled: &[HostSettled], seq: kithara::command::Seq, at: SessionFrame) -> bool {
    settled.iter().any(|item| {
        matches!(
            item,
            HostSettled::Settings { seq: answered, outcome: Ok(frame), .. }
                if *answered == seq && *frame == at
        )
    })
}

fn settings_superseded(settled: &[HostSettled], seq: kithara::command::Seq) -> bool {
    settled.iter().any(|item| {
        matches!(
            item,
            HostSettled::Settings {
                seq: answered,
                outcome: Err(Rejection::Refused(PlayError::Superseded)),
                ..
            } if *answered == seq
        )
    })
}

fn assert_steps_within_one_ulp(
    control: &Capture,
    actual: &Capture,
    control_range: Range<usize>,
    actual_range: Range<usize>,
) {
    let control_positions = source_positions(control, control_range);
    let actual_positions = source_positions(actual, actual_range);
    assert_eq!(
        control_positions.len(),
        actual_positions.len(),
        "geometry windows cover the same frames"
    );
    for (index, (control, actual)) in control_positions
        .windows(2)
        .zip(actual_positions.windows(2))
        .enumerate()
    {
        let control_step = control[1] - control[0];
        let actual_step = actual[1] - actual[0];
        assert!(
            one_ulp(control_step, actual_step),
            "source step drifted at offset {index}: control={control_step} actual={actual_step}"
        );
    }
}

async fn same_source_control() -> Take {
    let fixture = Fixture::open(2, 512, Readiness::SoundingSynced, false).await;
    fixture.capture_take(None, &[]).await
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_second_lane_refusal_preserves_the_first_sounding_tempo() {
    let control = same_source_control().await;
    let (settled, grid, end, expected, first, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        let end = fixture.axes.end;
        let warm = fixture.axes.warm;
        let (root, _guard) = fixture.hold_second_vote_at_pending().await;
        fixture.decks[1].refuse_tempo_vote();
        fixture.render_blocks(6, fixture.block).await;
        let settled = fixture.root_settlements(root.seq);
        assert!(
            settings_error(&settled, root.seq),
            "the owner root ends in a settings error: {settled:?}"
        );
        assert!(
            settled
                .iter()
                .all(|item| !matches!(item, HostSettled::Closed { .. })),
            "closing the peer is not the refusal: {settled:?}"
        );
        fixture.render_until(end).await;
        fixture.assert_no_underrun();
        let expected: f64 = default_trajectory().beat_at(frame(end)).into();
        let first =
            Capture::for_track(u64::from(fixture.items[0]), RATE).expect("first lane geometry");
        assert!(
            activation_frame(&law_spans(&first, warm..end)).is_none(),
            "the refused tempo does not activate a new source span on the live lane"
        );
        let grid = fixture.host.session_grid().await;
        (settled, grid, end, expected, first, Fixture::close(fixture))
    };
    closing.await;
    assert_beat(&grid, end, expected);
    assert_eq!(
        first.first_frame(),
        Some(i64::from(frame(control.axes.first)))
    );
    assert_steps_within_one_ulp(
        &control.lanes[0],
        &first,
        control.axes.warm..control.axes.end,
        control.axes.warm..end,
    );
    let _ = settled;
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_producer_past_a_pending_frontier_refuses_the_tempo() {
    let control = same_source_control().await;
    let (settled, grid, end, expected, lanes, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        let pending = fixture.axes.tempo;
        let end = fixture.axes.end;
        let warm = fixture.axes.warm;
        let (root, guard) = fixture.hold_second_vote_at_pending().await;
        let state = fixture.render_until_vote_before(&guard, pending).await;
        assert_eq!(
            state,
            PublicationState::Aborted,
            "the preparing lane's frontier aborts the unpublished vote at cursor {} before T={pending}",
            fixture.cursor()
        );
        assert!(
            fixture.cursor() < pending,
            "expiry is the producer frontier, not the host cursor passing T"
        );
        assert!(
            fixture.decks[1].observe(|observation| {
                observation.held_vote.is_some() && !observation.held_votes.is_empty()
            }),
            "the held participant is still alive, so the abort came from the other lane"
        );
        fixture.render_blocks(4, fixture.block).await;
        let settled = fixture.root_settlements(root.seq);
        fixture.render_until(end).await;
        let lanes: Vec<_> = fixture
            .items
            .iter()
            .map(|item| {
                Capture::for_track(u64::from(*item), RATE).expect("lane geometry after refusal")
            })
            .collect();
        for lane in &lanes {
            assert!(
                activation_frame(&law_spans(lane, warm..end)).is_none(),
                "the refused tempo does not activate a new source span"
            );
        }
        let expected: f64 = default_trajectory().beat_at(frame(end)).into();
        let grid = fixture.host.session_grid().await;
        (settled, grid, end, expected, lanes, Fixture::close(fixture))
    };
    closing.await;
    assert!(
        settled.iter().any(|item| {
            matches!(
                item,
                HostSettled::Settings {
                    outcome: Err(Rejection::Aborted),
                    ..
                }
            )
        }),
        "the owner root records the frontier abort: {settled:?}"
    );
    assert!(
        !settled
            .iter()
            .any(|item| { matches!(item, HostSettled::Settings { outcome: Ok(_), .. }) }),
        "the overtaken tempo is not accepted: {settled:?}"
    );
    assert_beat(&grid, end, expected);
    for (control, actual) in control.lanes.iter().zip(&lanes) {
        assert_steps_within_one_ulp(
            control,
            actual,
            control_window(control, actual, end),
            warm_window(actual, end),
        );
    }
}

fn control_window(control: &Capture, actual: &Capture, end: usize) -> Range<usize> {
    let origin = usize::try_from(control.first_frame().expect("control onset")).expect("onset");
    let actual_origin = usize::try_from(actual.first_frame().expect("lane onset")).expect("onset");
    let span = end.saturating_sub(actual_origin).min(256);
    origin..origin + span
}

fn warm_window(actual: &Capture, end: usize) -> Range<usize> {
    let origin = usize::try_from(actual.first_frame().expect("lane onset")).expect("onset");
    let span = end.saturating_sub(origin).min(256);
    origin..origin + span
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_tempo_supersedes_the_old_action() {
    let (old_settled, new_settled, grid, far, before, untouched, at, expected, lanes, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        let far = fixture.axes.far_tempo;
        let warm = fixture.axes.warm;
        assert!(
            fixture.decks.iter().all(participant_ready),
            "both sounding lanes join the far tempo"
        );
        assert!(fixture.cursor() < far);
        fixture.decks[0].watch_tempo_vote();
        // The vote can publish before the owner records admission.
        fixture
            .configure_tempo(60.0, far)
            .await
            .expect("the owner admits the initial tempo");
        fixture
            .render_until_vote(0, PublicationState::Published)
            .await;
        let old = fixture.admitted_root(60.0, far);
        let published = fixture.decks[0]
            .publication_guard()
            .expect("the far tempo's publication");
        assert_eq!(published.state(), PublicationState::Published);
        fixture.render_blocks(1, fixture.block).await;
        assert!(
            fixture.cursor() < far,
            "acceptance publishes the tempo before its frame"
        );
        assert!(
            fixture.root_settlements(old.seq).is_empty(),
            "publication is not application"
        );
        fixture.decks[0].watch_tempo_vote();
        fixture
            .configure_tempo(90.0, far)
            .await
            .expect("the owner admits the replacement tempo");
        fixture
            .render_until_vote(0, PublicationState::Published)
            .await;
        let new = fixture.admitted_root(90.0, far);
        assert!(fixture.cursor() < far);
        assert_ne!(old.seq, new.seq);
        fixture.render_until(far + 512).await;
        let old_settled = fixture.root_settlements(old.seq);
        let new_settled = fixture.root_settlements(new.seq);
        let before = far.saturating_sub(1_024);
        let at = far + 512;
        let untouched: f64 = default_trajectory().beat_at(frame(before)).into();
        let expected: f64 = trajectory_with(&[(far, 90.0)]).beat_at(frame(at)).into();
        let lanes: Vec<_> = fixture
            .items
            .iter()
            .map(|item| Capture::for_track(u64::from(*item), RATE).expect("lane after replacement"))
            .collect();
        for lane in &lanes {
            let spans = law_spans(lane, warm..at);
            assert_eq!(
                activation_frame(&spans).map(|start| usize::try_from(start).expect("frame")),
                Some(far),
                "the replacement activates once at the far frame, not the superseded tempo"
            );
            assert_activation_pinned(&spans, i64::from(frame(far)));
        }
        let grid = fixture.host.session_grid().await;
        (
            old_settled,
            new_settled,
            grid,
            far,
            before,
            untouched,
            at,
            expected,
            lanes,
            Fixture::close(fixture),
        )
    };
    closing.await;
    assert!(
        settings_superseded(&old_settled, settled_root(&old_settled)),
        "the prior far tempo is superseded: {old_settled:?}"
    );
    assert!(
        !old_settled
            .iter()
            .any(|item| matches!(item, HostSettled::Settings { outcome: Ok(_), .. })),
        "the superseded tempo does not apply: {old_settled:?}"
    );
    assert!(
        settings_applied(&new_settled, settled_ok(&new_settled), frame(far)),
        "the replacement applies at the far frame: {new_settled:?}"
    );
    assert_beat(&grid, before, untouched);
    assert_beat(&grid, at, expected);
    let _ = lanes;
}

fn settled_root(settled: &[HostSettled]) -> kithara::command::Seq {
    settled
        .iter()
        .find_map(|item| match item {
            HostSettled::Settings { seq, .. } => Some(*seq),
            _ => None,
        })
        .expect("root settlement")
}

fn settled_ok(settled: &[HostSettled]) -> kithara::command::Seq {
    settled
        .iter()
        .find_map(|item| match item {
            HostSettled::Settings {
                seq,
                outcome: Ok(_),
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("applied root")
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn a_refused_tempo_replacement_keeps_the_prior_accepted_tempo() {
    let (refused, prior, grid, far, at, expected, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        let far = fixture.axes.far_tempo;
        let warm = fixture.axes.warm;
        assert!(fixture.decks.iter().all(participant_ready));
        fixture.decks[0].watch_tempo_vote();
        fixture
            .configure_tempo(60.0, far)
            .await
            .expect("the owner admits the initial tempo");
        fixture
            .render_until_vote(0, PublicationState::Published)
            .await;
        let old = fixture.admitted_root(60.0, far);
        let prior = fixture.decks[0]
            .publication_guard()
            .expect("published far tempo");
        assert_eq!(prior.state(), PublicationState::Published);
        fixture.render_until_speed(1, far).await;
        assert!(fixture.cursor() < far);
        assert!(fixture.root_settlements(old.seq).is_empty());
        fixture.decks[1].hold_tempo_vote();
        fixture
            .configure_tempo(90.0, far)
            .await
            .expect("the owner admits the replacement tempo");
        fixture
            .render_until_vote(1, PublicationState::Preparing)
            .await;
        let replacement = fixture.admitted_root(90.0, far);
        assert!(
            fixture.cursor() < far,
            "the replacement is refused while the prior tempo is still future"
        );
        assert_eq!(prior.state(), PublicationState::Published);
        let held = fixture.decks[1]
            .publication_guard()
            .expect("held replacement vote");
        assert_eq!(held.state(), PublicationState::Preparing);
        fixture.decks[1].refuse_tempo_vote();
        fixture.render_blocks(4, fixture.block).await;
        assert!(
            fixture.cursor() < far,
            "the rejection is terminal before the prior frame, cursor={}",
            fixture.cursor()
        );
        let refused = fixture.root_settlements(replacement.seq);
        assert!(
            settings_error(&refused, replacement.seq),
            "the newer root is rejected: {refused:?}"
        );
        assert_eq!(prior.state(), PublicationState::Published);
        fixture.render_until(far + 512).await;
        let prior_settled = fixture.root_settlements(old.seq);
        assert!(
            settings_applied(&prior_settled, old.seq, frame(far)),
            "the prior far tempo applies at its frame: {prior_settled:?}"
        );
        let lanes: Vec<_> = fixture
            .items
            .iter()
            .map(|item| {
                Capture::for_track(u64::from(*item), RATE).expect("lane at the prior tempo")
            })
            .collect();
        for lane in &lanes {
            let spans = law_spans(lane, warm..(far + 512));
            assert_activation_pinned(&spans, i64::from(frame(far)));
        }
        let at = far + 512;
        let expected: f64 = trajectory_with(&[(far, 60.0)]).beat_at(frame(at)).into();
        let grid = fixture.host.session_grid().await;
        (
            refused,
            prior_settled,
            grid,
            far,
            at,
            expected,
            Fixture::close(fixture),
        )
    };
    closing.await;
    assert!(
        !refused
            .iter()
            .any(|item| matches!(item, HostSettled::Settings { outcome: Ok(_), .. })),
        "the rejected replacement does not apply: {refused:?}"
    );
    assert!(
        prior.iter().any(|item| {
            matches!(
                item,
                HostSettled::Settings { outcome: Ok(applied), .. } if *applied == frame(far)
            )
        }),
        "both lanes keep the prior publication's frame: {prior:?}"
    );
    assert_beat(&grid, at, expected);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_start_does_not_resurrect_the_old_start() {
    let (onset, superseded, later, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::Scheduled).await;
        let superseded = fixture.axes.far_start;
        let later = superseded + 1_024;
        fixture.play(0, When::At(frame(fixture.axes.first))).await;
        fixture.render_until(fixture.axes.warm).await;
        fixture
            .post(
                1,
                QueueCommand::Play {
                    at: When::At(frame(superseded)),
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
        fixture.render_until(later + 512).await;
        let onset = Capture::for_track(u64::from(fixture.items[1]), RATE)
            .expect("peer consumed geometry")
            .first_frame()
            .map(|value| usize::try_from(value).expect("onset"));
        (onset, superseded, later, Fixture::close(fixture))
    };
    closing.await;
    assert_ne!(
        onset,
        Some(superseded),
        "superseded far-future start must not resurrect"
    );
    assert_eq!(onset, Some(later));
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn replacing_a_far_future_fade_keeps_independent_tempo() {
    let (samples, onset, grid, tempo, fade, warm, expected, pending, closing) = {
        let mut fixture = Fixture::new(1, 512, Readiness::Scheduled).await;
        let warm = fixture.axes.warm;
        fixture.play(0, When::At(frame(fixture.axes.first))).await;
        fixture.render_until(warm).await;
        let _ = fixture.tap.drain();
        let candidate = fixture.decks[0].control().clone();
        let asset = assets::fixed_constant_wav_cd_three_tenths_1323000();
        let source = source_config(ResourceSrc::parse(asset_source(&asset)).expect("incoming PCM"));
        let next = fixture
            .host
            .run(move || candidate.append(source))
            .await
            .expect("append fade successor");
        wait_for_loader_done(fixture.decks[0].control(), next, Duration::from_secs(30))
            .await
            .expect("fade successor prepared");
        fixture.render_blocks(4, fixture.block).await;
        let now = fixture.cursor();
        let tempo = now + fixture.block * 4 + 23;
        let fade = tempo + FAR_FADE_AFTER;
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
                    at: When::At(frame(fade)),
                },
            )
            .await
            .expect("far-future fade accepted");
        fixture.render_blocks(1, fixture.block).await;
        let pending = bars_fade_pending(&fixture.decks[0]);
        fixture
            .configure_tempo(60.0, tempo)
            .await
            .expect("independent earlier tempo stays while the fade waits");
        fixture
            .post(
                0,
                QueueCommand::Next {
                    transition: Transition::None,
                    at: When::At(frame(fade)),
                },
            )
            .await
            .expect("hard-cut replacement supersedes the far-future fade");
        fixture.render_until(fade + 1_024).await;
        let expected: f64 = trajectory_with(&[(tempo, 60.0)])
            .beat_at(frame(tempo + 256))
            .into();
        let onset = Capture::for_track(u64::from(next), RATE)
            .expect("successor geometry")
            .first_frame()
            .map(|value| usize::try_from(value).expect("onset"));
        let samples = fixture.tap.drain();
        let grid = fixture.host.session_grid().await;
        (
            samples,
            onset,
            grid,
            tempo,
            fade,
            warm,
            expected,
            pending,
            Fixture::close(fixture),
        )
    };
    closing.await;
    assert!(
        pending,
        "the Bars(2) crossfade is pending on the owner command trace before replacement"
    );
    assert_eq!(onset, Some(fade));
    assert_beat(&grid, tempo + 256, expected);
    let offset = (fade - warm) * 2;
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

fn bars_fade_pending(deck: &LinkedQueueHandle<TestPools>) -> bool {
    deck.observe(|observation| {
        observation.timeline.iter().any(|entry| {
            entry["details"]["Fade"]["settings"]
                .as_str()
                .is_some_and(|settings| settings.contains("Bars(2)"))
        }) || observation.capture.as_ref().is_some_and(|capture| {
            capture.fades.iter().any(|(_, _, _, settings, _)| {
                matches!(
                    settings.duration,
                    CrossfadeLength::Bars(bars) if bars.get() == 2
                )
            })
        })
    })
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
#[case::seek_before_frontier(-1_024, 2.0)]
#[case::seek_after_frontier(1_024, 6.0)]
async fn conflicting_seek_around_the_frontier_keeps_independent_actions(
    #[case] offset: i64,
    #[case] seek_seconds: f64,
) {
    let (positions, expected_source, covered, grid, at, expected, start_baseline, closing) = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        // The lane answers a timed SetSpeed once its prepared frontier crosses
        // the speed's frame, and that frontier leads the host cursor by the
        // deck's ring depth, engine latency, and declick. A seek at
        // `tempo - 1024` then finds the receipt already answered or still
        // outstanding, and both outcomes keep the actions independent.
        let tempo = fixture.axes.tempo;
        let warm = fixture.axes.warm;
        let seek_at = usize::try_from(i64::try_from(tempo).expect("tempo frame") + offset)
            .expect("seek frame");
        let seek_frontier = seek_at.max(warm + 512);
        let before = offset < 0;
        assert!(
            if before {
                seek_frontier < tempo
            } else {
                seek_frontier > tempo
            },
            "offset {offset} must stay on its side of the tempo"
        );
        fixture
            .configure_tempo(60.0, tempo)
            .await
            .expect("shared tempo accepted");
        if before {
            fixture.render_until(seek_frontier).await;
            assert_eq!(
                fixture.cursor(),
                seek_frontier,
                "the seek issues at its intended frame"
            );
            assert!(
                fixture.cursor() < tempo,
                "before-frontier check must precede the tempo frontier"
            );
            let control = fixture.decks[0].control().clone();
            let refused = fixture.host.run(move || control.seek(seek_seconds)).await;
            match refused {
                Err(kithara::queue::QueueError::Play(PlayError::NotReady)) => {
                    assert_eq!(fixture.cursor(), seek_frontier, "refusal does not render");
                    fixture
                        .render_until_speed_applied(0, tempo, tempo + 1_024)
                        .await;
                    let admitted_at = fixture.cursor();
                    let control = fixture.decks[0].control().clone();
                    fixture
                        .host
                        .run(move || control.seek(seek_seconds))
                        .await
                        .expect("before-frontier seek is admitted once the lane receipt settles");
                    assert_eq!(fixture.cursor(), admitted_at, "admission does not render");
                }
                Ok(()) => {
                    assert_eq!(fixture.cursor(), seek_frontier, "admission does not render");
                    assert!(
                        fixture.lane_speed_applied(0, tempo),
                        "an admitted seek implies the lane receipt is in"
                    );
                }
                Err(error) => panic!("seek around the frontier refused with {error:?}"),
            }
        } else {
            fixture
                .render_until_speed_applied(0, tempo, seek_frontier)
                .await;
            fixture.render_until(seek_frontier).await;
            assert_eq!(
                fixture.cursor(),
                seek_frontier,
                "the seek issues at its intended frame"
            );
            let control = fixture.decks[0].control().clone();
            fixture
                .host
                .run(move || control.seek(seek_seconds))
                .await
                .expect("seek is admitted at its original frontier");
            assert_eq!(fixture.cursor(), seek_frontier, "admission does not render");
        }
        let landing = fixture.cursor() + fixture.axes.lead;
        fixture.render_until(landing + 256).await;
        fixture
            .configure_tempo(90.0, landing + fixture.axes.lead + 23)
            .await
            .expect("independent later tempo stays accepted");
        let far = landing + fixture.axes.lead + 23;
        fixture.render_until(far + 512).await;
        let after =
            Capture::for_track(u64::from(fixture.items[0]), RATE).expect("post-seek geometry");
        let requested = landing..(landing + 64);
        let measured = consumed_range(&after, requested);
        let positions = source_positions(&after, measured.clone());
        let expected_source = seek_seconds * f64::from(RATE);
        let covered = after
            .covered(i64::from(frame(measured.start))..i64::from(frame(measured.end)))
            .expect("newly consumed intervals past the seek frontier");
        let at = far + 256;
        let expected: f64 = trajectory_with(&[(tempo, 60.0), (far, 90.0)])
            .beat_at(frame(at))
            .into();
        let grid = fixture.host.session_grid().await;
        let start_baseline = fixture.start_baseline;
        (
            positions,
            expected_source,
            covered,
            grid,
            at,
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
    assert_beat(&grid, at, expected);
    assert_eq!(starts - start_baseline, 1);
}

#[kithara::test(native, tokio, multi_thread)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn seek_refused_while_tempo_receipt_is_pending_can_retry_after_receipt() {
    let closing = {
        let fixture = Fixture::new(2, 512, Readiness::SoundingSynced).await;
        let tempo = fixture.axes.far_tempo;
        fixture.decks[0].watch_tempo_vote();
        fixture
            .configure_tempo(60.0, tempo)
            .await
            .expect("shared tempo accepted");
        // Admission alone leaves an unpublished proposal that a seek can withdraw.
        fixture
            .render_until_vote(0, PublicationState::Published)
            .await;
        let cursor = fixture.cursor();
        assert!(cursor < tempo, "the first seek precedes the tempo frontier");
        assert!(
            !fixture.lane_speed_applied(0, tempo),
            "without rendering past the ring depth, the lane receipt must still be outstanding"
        );
        let control = fixture.decks[0].control().clone();
        let refused = fixture.host.run(move || control.seek(2.0)).await;
        assert!(
            matches!(
                refused,
                Err(kithara::queue::QueueError::Play(PlayError::NotReady))
            ),
            "seek must be refused while the far-future tempo receipt is pending; got {refused:?}"
        );
        assert_eq!(fixture.cursor(), cursor, "refusal does not move the cursor");
        fixture
            .render_until_speed_applied(0, tempo, tempo + 1_024)
            .await;
        let control = fixture.decks[0].control().clone();
        fixture
            .host
            .run(move || control.seek(2.0))
            .await
            .expect("the refused seek is admitted after the lane receipt");
        Fixture::close(fixture)
    };
    closing.await;
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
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
