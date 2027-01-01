#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use kithara::{
    assets::{AssetStore, StorageBackend},
    beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION},
    command::{PublicationGuard, PublicationState, Rejection, When},
    host::{
        HostCommand, HostConfig, HostSettings, HostSettingsChange, HostSettingsControl, HostSettled,
    },
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        LinkedSnapshot, SyncStatus,
    },
    platform::{
        sync::{Arc, Mutex},
        time::{self, Duration},
    },
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, PlayWorker, PlayWorkerConfig, ResourceConfig,
        ResourcePrep, ResourceSrc, Tempo, TrackSnapshot, TrackStatus as PlayStatus,
    },
    queue::{Queue, QueueCommand, QueueConfig, QueueSettings, TrackId, TrackSource, TrackStatus},
    render::bridge::{DeckSnapshot, SlotMark, SlotState},
    signal::{FrameCount, SessionFrame},
    sync::TempoTrajectory,
};
use kithara_integration_tests::offline::{
    OfflineHostHarness, PublicationLog, PublicationOwner,
    linked::{
        LinkObservation, LinkOwnerInputKind, LinkSpeed, LinkedOwner, LinkedQueue,
        LinkedQueueHandle, ObservedFactory,
    },
};
use kithara_test_fixtures::{asset::Asset, assets, signal::peak};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    cancel_token,
};
use num_traits::AsPrimitive;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
const BLOCK_FRAMES_U64: u64 = 512;
const SETTLE_BLOCKS: usize = 40;
const MEASURE_BLOCKS: usize = 8;
const EPOCH_RACE_LEAD_BLOCKS: usize = 32;
const EPOCH_RACE_LEAD_FRAMES: u64 = BLOCK_FRAMES_U64 * EPOCH_RACE_LEAD_BLOCKS as u64;
const JOIN_SEAT_BLOCKS: usize = 4;
const JOIN_LEAD_FRAMES: u64 = 4_096;
const PREJOIN_PEAK: f32 = 1.0e-3;
const JOIN_PEAK: f32 = 0.05;

type PublicationHost = OfflineHostHarness<TestPools, PublicationOwner<LinkedOwner<TestPools>>>;
type PublicationDeck = LinkedQueueHandle<TestPools>;

struct PublicationHarness {
    host: PublicationHost,
    players: Vec<PublicationDeck>,
    worker: PlayWorker<TestPools>,
    store: AssetStore<TestPools>,
    trajectory: TempoTrajectory,
    log: Arc<Mutex<PublicationLog>>,
    _store_dir: TestTempDir,
}

impl PublicationHarness {
    async fn new(count: usize) -> Self {
        let region = pools();
        let store_dir = TestTempDir::new();
        let store = AssetStore::builder(region.clone())
            .backend(StorageBackend::Disk {
                root: store_dir.path().to_path_buf(),
            })
            .build();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(region.clone()).build());
        let sample_rate = NonZeroU32::new(SAMPLE_RATE).expect("fixture sample rate");
        let settings = HostSettings::builder().sample_rate(sample_rate).build();
        let trajectory = settings.trajectory();
        let log = Arc::new(Mutex::new(PublicationLog::default()));
        let owner_log = Arc::clone(&log);
        let host = OfflineHostHarness::layered(
            HostConfig::offline(region).settings(settings).build(),
            None,
            move |core| {
                PublicationOwner::new(
                    LinkedHost::new(LinkedHostConfig::builder().inner(core).build()),
                    owner_log,
                )
            },
        )
        .await
        .expect("linked offline Host");
        let mut harness = Self {
            host,
            players: Vec::with_capacity(count),
            worker,
            store,
            trajectory,
            log,
            _store_dir: store_dir,
        };
        for _ in 0..count {
            harness.insert_empty().await;
        }
        harness
    }

    fn queue(&self, observation: Arc<Mutex<LinkObservation>>) -> LinkedQueue<TestPools> {
        Queue::new(
            QueueConfig::with_factory(LinkedFactory::new(
                LinkedConfig::builder()
                    .inner(ObservedFactory::new(observation))
                    .trajectory(self.trajectory.clone())
                    .build(),
            ))
            .settings(
                QueueSettings::builder()
                    .crossfade(CrossfadeSettings {
                        duration: Seconds(0.0),
                        ..Default::default()
                    })
                    .build(),
            )
            .prep(ResourcePrep::builder().worker(self.worker.clone()).build())
            .store(self.store.clone())
            .build(),
        )
    }

    async fn insert_empty(&mut self) {
        let observation = Arc::new(Mutex::new(LinkObservation {
            mixer: Some(DeckSnapshot::default()),
            ..LinkObservation::default()
        }));
        let player = self
            .host
            .insert_linked(self.queue(observation.clone()), observation)
            .await
            .expect("insert linked deck");
        self.players.push(player);
    }

    async fn play_deck(&self, deck: usize, asset: &Asset) -> TrackId {
        let player = self.players[deck].control().clone();
        let path = asset
            .path()
            .expect("fixture path")
            .to_string_lossy()
            .into_owned();
        let source = TrackSource::Uri(path);
        let id = self
            .host
            .run(move || {
                let id = player.append(source).expect("append");
                player
                    .select(id, kithara::queue::Transition::None)
                    .expect("select");
                player.play();
                id
            })
            .await;
        kithara_integration_tests::waits::wait_for_loader_done(
            self.players[deck].control(),
            id,
            Duration::from_secs(30),
        )
        .await
        .expect("deck loads before render");
        id
    }

    async fn play_deck_cancellable(
        &self,
        deck: usize,
        asset: &Asset,
    ) -> (TrackId, kithara::platform::CancelToken) {
        let cancel = cancel_token();
        let path = asset.path().expect("fixture path").to_owned();
        let config = ResourceConfig::for_src(ResourceSrc::Path(path))
            .store(self.store.clone())
            .cancel(cancel.clone())
            .build();
        let player = self.players[deck].control().clone();
        let source = TrackSource::Config(Box::new(config));
        let id = self
            .host
            .run(move || {
                let id = player.append(source).expect("append cancellable");
                player
                    .select(id, kithara::queue::Transition::None)
                    .expect("select");
                player.play();
                id
            })
            .await;
        kithara_integration_tests::waits::wait_for_loader_done(
            self.players[deck].control(),
            id,
            Duration::from_secs(30),
        )
        .await
        .expect("cancellable deck loads before render");
        (id, cancel)
    }

    async fn arm_participant(&self, deck: usize, item: TrackId) {
        let id = self.players[deck].id();
        let mut blocks = 0;
        while !self.players[deck]
            .track_snapshot(item)
            .is_some_and(|snapshot| {
                matches!(snapshot.track.status, PlayStatus::Playing { .. })
                    && snapshot.track.consumed_epoch.is_some()
            })
        {
            assert!(blocks < SETTLE_BLOCKS, "deck {deck} has no consumed PCM");
            let _ = self.render_block().await;
            blocks += 1;
        }
        self.host
            .send(LinkedHostCommand::Grid {
                deck: id,
                answer: GridAnswer {
                    item,
                    model: Ok(publication_grid()),
                },
            })
            .await
            .expect("grid reaches the linked deck");
        self.host
            .send(LinkedHostCommand::Sync { deck: id, on: true })
            .await
            .expect("sync reaches the linked deck");
        while !participant_ready(&self.players[deck]) {
            assert!(
                blocks < SETTLE_BLOCKS,
                "deck {deck} never became a ready tempo participant: {:?}",
                participant_view(&self.players[deck])
            );
            let _ = self.render_block().await;
            blocks += 1;
        }
    }

    async fn render_block(&self) -> Vec<f32> {
        let block = self.host.render(BLOCK_FRAMES).await;
        let block_frames: f64 = BLOCK_FRAMES.as_();
        time::sleep(Duration::from_secs_f64(
            block_frames / f64::from(SAMPLE_RATE),
        ))
        .await;
        block
    }

    async fn settle(&self) {
        for _ in 0..SETTLE_BLOCKS {
            let _ = self.render_block().await;
        }
    }

    async fn measure_pcm(&self) -> Vec<f32> {
        let mut out = Vec::new();
        for _ in 0..MEASURE_BLOCKS {
            out.extend_from_slice(&self.render_block().await);
        }
        out
    }

    fn log(&self) -> PublicationLog {
        self.log.lock().clone()
    }

    async fn admit_exact(&self, target: Tempo, at: u64) -> kithara::command::Seq {
        let when = tempo_at(at);
        self.host
            .send(LinkedHostCommand::Host(HostCommand::Configure(
                HostSettingsChange::Tempo(target),
                when,
            )))
            .await
            .expect("exact tempo is admitted on the owner thread");
        let frame = SessionFrame::new(i64::try_from(at).expect("session frame fits"));
        self.log()
            .admitted
            .iter()
            .rev()
            .find(|item| item.tempo == target && item.at == frame)
            .map(|item| item.seq)
            .expect("exact When::At admission retains its seq")
    }

    async fn append_deck(&self, deck: usize, asset: &Asset) -> TrackId {
        let player = self.players[deck].control().clone();
        let path = asset
            .path()
            .expect("fixture path")
            .to_string_lossy()
            .into_owned();
        let source = TrackSource::Uri(path);
        let id = self
            .host
            .run(move || player.append(source).expect("append"))
            .await;
        kithara_integration_tests::waits::wait_for_loader_done(
            self.players[deck].control(),
            id,
            Duration::from_secs(30),
        )
        .await
        .expect("deck loads before its scheduled start");
        id
    }

    async fn schedule_play(&self, deck: usize, at: SessionFrame) {
        let player = self.players[deck].control().clone();
        self.host
            .run(move || {
                let mut ticket = player
                    .post(QueueCommand::Play { at: When::At(at) })
                    .expect("the join is posted at its frame");
                loop {
                    match ticket.wait_until(time::Instant::now() + Duration::from_secs(2)) {
                        Ok(Ok(())) => break,
                        Ok(Err(error)) => panic!("the future join frame was refused: {error:?}"),
                        Err(pending) => ticket = pending,
                    }
                }
            })
            .await;
    }

    async fn render_blocks(&self, count: usize) {
        for _ in 0..count {
            let _ = self.render_block().await;
        }
    }

    async fn render_until(&self, frame: u64) -> Vec<f32> {
        let mut out = Vec::new();
        let mut blocks = 0;
        let limit = EPOCH_RACE_LEAD_BLOCKS + MEASURE_BLOCKS + 8;
        while self.host.position() < frame {
            assert!(blocks < limit, "render did not reach frame {frame}");
            out.extend_from_slice(&self.render_block().await);
            blocks += 1;
        }
        out
    }

    async fn close(self, pending: Option<&PublicationGuard>) -> PublicationLog {
        let Self {
            host,
            players,
            worker,
            store: _,
            trajectory: _,
            log,
            _store_dir,
        } = self;
        let held_votes = pending.map(|guard| {
            let held = held_vote_counts(&players);
            assert!(
                !held.is_empty() && held.iter().all(|count| *count > 0),
                "host close starts while every held vote is still alive: {held:?}"
            );
            assert!(
                fixture_observers_remain(&players),
                "host close starts while every fixture observer still holds the publication"
            );
            assert_eq!(
                guard.state(),
                PublicationState::Preparing,
                "the publication is still preparing when host close begins: {guard:?}"
            );
            (guard, held)
        });
        host.close().await;
        assert!(
            players.iter().all(|player| player.is_closed()),
            "host close drops every linked deck mailbox"
        );
        if let Some((guard, held)) = held_votes {
            let still = held_vote_counts(&players);
            assert_eq!(
                still, held,
                "host close leaves the held votes alive: before {held:?}, after {still:?}"
            );
            assert!(
                fixture_observers_remain(&players),
                "host close leaves the fixture observers holding the publication"
            );
            assert_eq!(
                guard.state(),
                PublicationState::Aborted,
                "dropping the host aborts the unaccepted publication: {guard:?}"
            );
        }
        drop(players);
        kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join())
            .await
            .expect("join task")
            .expect("playback worker returns its tasks");
        drop(_store_dir);
        log.lock().clone()
    }
}

fn held_vote_counts(players: &[PublicationDeck]) -> Vec<usize> {
    players
        .iter()
        .map(|player| player.observe(|observation| observation.held_votes.len()))
        .collect()
}

fn fixture_observers_remain(players: &[PublicationDeck]) -> bool {
    !players.is_empty()
        && players
            .iter()
            .all(|player| player.observe(|observation| observation.publication.is_some()))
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

fn participant_ready(deck: &PublicationDeck) -> bool {
    deck.observe(|observation| {
        observation
            .tracks
            .iter()
            .any(|track| participant_track_ready(track, &observation.speeds))
    })
}

/// A lane receipt starts alignment; consumed lane frames must clear both ramps.
fn participant_track_ready(track: &LinkedSnapshot<TrackSnapshot>, speeds: &[LinkSpeed]) -> bool {
    let Some(mark) = track.track.mark else {
        return false;
    };
    matches!(track.sync, SyncStatus::On)
        && matches!(track.track.status, PlayStatus::Playing { .. })
        && !track.track.pending_lane
        && speeds
            .iter()
            .filter(|speed| speed.item == track.track.item && speed.landing.is_some())
            .all(|speed| {
                let (Some((_, landing)), Some(before)) = (speed.landing, speed.before.mark) else {
                    return false;
                };
                before.lane.segment != mark.lane.segment
                    || before
                        .lane_at(landing + speed.before.declick)
                        .is_some_and(|end| mark.lane.frame >= end.frame)
            })
}

fn participant_view(deck: &PublicationDeck) -> Vec<(SyncStatus, PlayStatus, bool)> {
    deck.observe(|observation| {
        observation
            .tracks
            .iter()
            .map(|track| (track.sync, track.track.status, track.track.pending_lane))
            .collect()
    })
}

fn retime_frames(deck: &PublicationDeck) -> Vec<SessionFrame> {
    deck.observe(|observation| {
        observation
            .owner_inputs
            .iter()
            .filter(|input| matches!(input.kind, LinkOwnerInputKind::Retime))
            .filter_map(|input| input.at)
            .collect()
    })
}

fn prepared_frames(players: &[PublicationDeck]) -> Vec<Vec<SessionFrame>> {
    players.iter().map(retime_frames).collect()
}

fn frames_added(
    before: &[Vec<SessionFrame>],
    after: &[Vec<SessionFrame>],
) -> Vec<Vec<SessionFrame>> {
    before
        .iter()
        .zip(after)
        .map(|(earlier, later)| later.iter().skip(earlier.len()).copied().collect())
        .collect()
}

fn publishes_source(deck: &PublicationDeck) -> bool {
    deck.observe(|observation| {
        observation
            .mixer
            .as_ref()
            .is_some_and(|mixer| mixer.slots.iter().any(|slot| slot.source.is_some()))
    })
}

fn assert_varies(pcm: &[f32], what: &str) {
    let first = pcm.first().copied().expect("pcm window");
    assert!(
        pcm.iter().any(|sample| sample.to_bits() != first.to_bits()),
        "{what}: a constant window cannot show a discontinuity"
    );
}

fn tempo_at(frame: u64) -> When<SessionFrame> {
    When::At(SessionFrame::new(
        i64::try_from(frame).expect("session frame fits"),
    ))
}

fn sine() -> Asset {
    assets::signal_wav_sine440_60s()
}

fn slot_playing(deck: &PublicationDeck) -> bool {
    deck.observe(|observation| {
        observation.mixer.as_ref().is_some_and(|mixer| {
            mixer.slots.iter().any(|slot| {
                slot.state == SlotState::Playing
                    && slot.source.is_some_and(|source| source.frames > 0)
            })
        })
    })
}

fn peer_lane(deck: &PublicationDeck) -> Vec<(SyncStatus, PlayStatus, f32)> {
    deck.observe(|observation| {
        observation
            .tracks
            .iter()
            .map(|track| (track.sync, track.track.status, track.track.speed))
            .collect()
    })
}

fn mix_peak_delta(actual: &[f32], alone: &[f32]) -> f32 {
    actual
        .iter()
        .zip(alone)
        .map(|(sample, control)| (sample - control).abs())
        .fold(0.0, f32::max)
}

fn tempo_refusal(settled: &HostSettled, target: Tempo) -> bool {
    matches!(
        settled,
        HostSettled::Settings {
            change: HostSettingsChange::Tempo(tempo),
            outcome: Err(Rejection::Stale | Rejection::Aborted),
            ..
        } if *tempo == target
    )
}

fn tempo_accepted(settled: &HostSettled) -> bool {
    matches!(settled, HostSettled::Settings { outcome: Ok(_), .. })
}

#[kithara::test(tokio, platform = all, timeout(Long))]
async fn a_prepared_track_joins_without_disturbing_the_sounding_voice() {
    let alone = PublicationHarness::new(1).await;
    let _sounding = alone.play_deck(0, &sine()).await;
    alone.settle().await;
    alone.render_blocks(JOIN_SEAT_BLOCKS).await;
    let origin = alone.host.position();
    let join_at = origin + JOIN_LEAD_FRAMES;
    let before = alone.render_until(join_at).await;
    assert_eq!(
        alone.host.position(),
        join_at,
        "the sounding window ends on the join frame"
    );
    let boundary = alone.measure_pcm().await;
    assert_varies(&before, "alone sine");
    assert_ne!(
        before, boundary,
        "the sine moves, so a restarted voice cannot match its continuation"
    );
    alone.close(None).await;

    let mut running = PublicationHarness::new(1).await;
    let _sounding = running.play_deck(0, &sine()).await;
    running.settle().await;
    running.insert_empty().await;
    let joined = running.players.len() - 1;
    let inserted = running.append_deck(joined, &sine()).await;
    let status = running.players[joined]
        .track(inserted)
        .map(|entry| entry.status);
    assert!(
        matches!(status, Some(TrackStatus::Loaded | TrackStatus::Consumed)),
        "the prepared track loaded in the running host: {status:?}"
    );
    running.render_blocks(JOIN_SEAT_BLOCKS).await;
    assert_eq!(
        running.host.position(),
        origin,
        "seating the incoming deck does not move the sounding cursor differently"
    );
    let frame = SessionFrame::new(i64::try_from(join_at).expect("session frame fits"));
    running.schedule_play(joined, frame).await;
    let before_join = running.render_until(join_at).await;
    assert_eq!(
        running.host.position(),
        join_at,
        "the joined window ends on the join frame"
    );
    assert_eq!(
        before_join.len(),
        before.len(),
        "the pre-join windows cover the same frames"
    );
    let before_peak = mix_peak_delta(&before_join, &before);
    let at_boundary = running.measure_pcm().await;
    assert_eq!(
        at_boundary.len(),
        boundary.len(),
        "the boundary windows cover the same frames"
    );
    let boundary_peak = mix_peak_delta(&at_boundary, &boundary);
    let plays = running.players[joined].observe(|observation| {
        observation
            .play_requests
            .iter()
            .map(|(_, at)| *at)
            .collect::<Vec<_>>()
    });
    assert!(
        plays.contains(&When::At(frame)),
        "the joiner starts at the exact future frame: {plays:?}"
    );
    assert!(
        before_peak < PREJOIN_PEAK,
        "the mix before the join frame matches the sounding voice: peak {before_peak}"
    );
    assert!(
        boundary_peak > JOIN_PEAK && boundary_peak > before_peak,
        "the incoming deck contributes at its frame: peak {boundary_peak}, before {before_peak}"
    );
    assert!(
        slot_playing(&running.players[joined]),
        "the incoming deck contributes source audio at the join frame"
    );
    assert!(
        publishes_source(&running.players[0]),
        "the sounding deck is still rendering"
    );
    assert!(
        running.players[0].observe(|observation| {
            observation
                .tracks
                .iter()
                .any(|track| matches!(track.track.status, PlayStatus::Playing { .. }))
        }),
        "the sounding voice keeps playing through the join: {:?}",
        participant_view(&running.players[0])
    );
    running.close(None).await;
}

#[kithara::test(tokio, platform = all)]
async fn an_epoch_restart_between_preparation_and_acceptance_refuses_exact_tempo() {
    let harness = PublicationHarness::new(2).await;
    let first = harness.play_deck(0, &sine()).await;
    let second = harness.play_deck(1, &sine()).await;
    harness.arm_participant(0, first).await;
    harness.arm_participant(1, second).await;
    let axis_before = harness.host.session_grid().await.axis();
    let at = harness.host.position() + EPOCH_RACE_LEAD_FRAMES;
    let target = Tempo::new(180.0).expect("exact tempo");
    let frame = SessionFrame::new(i64::try_from(at).expect("session frame fits"));
    let prepared_before = prepared_frames(&harness.players);
    for player in &harness.players {
        player.hold_tempo_vote();
    }

    let seq = harness.admit_exact(target, at).await;
    let guard = harness.players[0]
        .publication_guard()
        .expect("a linked participant retained the publication");
    assert_eq!(
        guard.state(),
        PublicationState::Preparing,
        "the publication is still preparing before the route restart"
    );
    let premature = harness.log().settlements(seq);
    assert!(
        premature.is_empty(),
        "the exact tempo has no terminal settlement before the route restart: {premature:?}"
    );
    let added = frames_added(&prepared_before, &prepared_frames(&harness.players));
    assert_eq!(
        added,
        vec![vec![frame], vec![frame]],
        "both linked participants prepared this exact frame before acceptance"
    );
    let axis_at_admission = harness.host.session_grid().await.axis();
    assert_eq!(
        axis_at_admission, axis_before,
        "admission itself leaves the session axis in place"
    );

    harness
        .host
        .invalidate_audio_route("publication epoch race")
        .await
        .expect("route restart");
    let mut blocks = 0;
    loop {
        let settled = harness.log().settlements(seq);
        let refused = settled.iter().any(|item| tempo_refusal(item, target));
        if refused {
            assert!(
                harness.host.position() < at,
                "the exact frame passed before its publication was refused: {settled:?}"
            );
            break;
        }
        assert!(
            blocks < 24,
            "route restart did not refuse the exact tempo before its frame: {settled:?}"
        );
        assert!(
            harness.host.position() < at,
            "the exact frame passed with no publication refusal: {settled:?}"
        );
        let _ = harness.render_block().await;
        blocks += 1;
    }
    let settled = harness.log().settlements(seq);
    assert!(
        settled.iter().any(|item| tempo_refusal(item, target)),
        "the route restart refuses the exact When::At tempo with Stale or Aborted: {settled:?}"
    );
    assert!(
        settled.iter().all(|item| !tempo_accepted(item)),
        "the refused exact tempo is not accepted: {settled:?}"
    );
    assert_eq!(
        guard.state(),
        PublicationState::Aborted,
        "the unaccepted publication aborts when its preparation leaves the old axis: {guard:?}"
    );
    let mut blocks = 0;
    while harness.host.session_grid().await.axis() == axis_before {
        assert!(
            blocks < EPOCH_RACE_LEAD_BLOCKS + 16,
            "the route restart did not advance the session axis"
        );
        let _ = harness.render_block().await;
        blocks += 1;
    }
    let axis_after = harness.host.session_grid().await.axis();
    assert_eq!(
        axis_before.sample_rate(),
        axis_after.sample_rate(),
        "the restart keeps the output rate"
    );
    assert_ne!(
        axis_after, axis_before,
        "the route restart advances the session epoch"
    );
    let after = harness.host.with(|host| host.tempo()).await;
    assert_ne!(
        after, target,
        "the refused exact request never becomes the running tempo"
    );
    let pcm = harness.measure_pcm().await;
    assert_varies(
        &pcm,
        "both decks keep sounding after the refused exact edit",
    );
    assert!(
        peak(&pcm) > 0.2,
        "the refused edit does not silence the participants"
    );
    harness.close(None).await;
}

#[kithara::test(tokio, platform = all, timeout(Long))]
async fn participant_readiness_waits_for_consumed_alignment_ramps() {
    let harness = PublicationHarness::new(1).await;
    let item = harness.play_deck(0, &sine()).await;
    harness.settle().await;
    harness.arm_participant(0, item).await;
    harness.players[0].observe(|observation| {
        let mut track = observation.tracks[0].clone();
        let alignment = observation
            .speeds
            .iter()
            .rev()
            .find(|speed| speed.item == item && speed.landing.is_some())
            .expect("a sounding track aligns when sync turns on");
        let (_, landing) = alignment.landing.expect("alignment landing");
        let before = alignment.before.mark.expect("alignment has a playing mark");
        let end = landing + alignment.before.declick;
        assert!(
            !track.track.pending_lane,
            "the alignment receipt has arrived"
        );
        for at in [
            landing - alignment.before.declick,
            landing,
            end - FrameCount::new(1),
        ] {
            track.track.mark = Some(SlotMark {
                session: at,
                lane: before.lane_at(at).expect("same segment"),
                ..before
            });
            assert!(
                !participant_track_ready(&track, &observation.speeds),
                "the applied alignment still owns a ramp at {at:?}"
            );
        }
        track.track.mark = Some(SlotMark {
            session: end,
            lane: before.lane_at(landing).expect("stalled lane"),
            ..before
        });
        assert!(
            !participant_track_ready(&track, &observation.speeds),
            "session time alone does not clear an unconsumed ramp"
        );
        track.track.mark = Some(SlotMark {
            session: end,
            lane: before.lane_at(end).expect("same segment"),
            ..before
        });
        assert!(participant_track_ready(&track, &observation.speeds));
        track.track.mark = None;
        assert!(!participant_track_ready(&track, &observation.speeds));
    });
    harness.close(None).await;
}

#[kithara::test(tokio, platform = all, timeout(Long))]
async fn a_source_failure_after_acceptance_keeps_the_peer_on_the_accepted_tempo() {
    let harness = PublicationHarness::new(2).await;
    let (failed_id, cancel) = harness.play_deck_cancellable(0, &sine()).await;
    let peer = harness.play_deck(1, &sine()).await;
    harness.arm_participant(0, failed_id).await;
    harness.arm_participant(1, peer).await;
    let accepted = Tempo::new(150.0).expect("accepted tempo");
    let at = harness.host.position() + EPOCH_RACE_LEAD_FRAMES;
    let frame = SessionFrame::new(i64::try_from(at).expect("session frame fits"));
    let prepared_before = prepared_frames(&harness.players);
    harness.admit_exact(accepted, at).await;
    let after = prepared_frames(&harness.players);
    let added = frames_added(&prepared_before, &after);
    assert_eq!(
        added,
        vec![vec![frame], vec![frame]],
        "preparation waits on two linked participants, not an unaffected tempo write\nbefore {prepared_before:?}\nafter {after:?}"
    );
    let mut blocks = 0;
    while harness.host.position() < at + BLOCK_FRAMES_U64 {
        assert!(
            blocks < EPOCH_RACE_LEAD_BLOCKS + 16,
            "the accepted frame was not rendered"
        );
        let _ = harness.render_block().await;
        blocks += 1;
    }
    let applied = harness.host.with(|host| host.tempo()).await;
    assert_eq!(
        applied, accepted,
        "the participant publication settles before the source fails"
    );

    cancel.cancel();
    let mut seen = None;
    for _ in 0..SETTLE_BLOCKS {
        let _ = harness.render_block().await;
        seen = harness.players[0]
            .track(failed_id)
            .map(|entry| entry.status);
        if matches!(seen, Some(TrackStatus::Failed(_))) {
            break;
        }
    }
    assert!(
        matches!(seen, Some(TrackStatus::Failed(_))),
        "cancel injects a real source failure: {seen:?}"
    );
    assert_eq!(
        harness.host.with(|host| host.tempo()).await,
        accepted,
        "a post-acceptance source failure does not roll back the accepted tempo"
    );
    let survivor = &harness.players[1];
    let lane = peer_lane(survivor);
    let ratio = accepted.beats_per_minute() / 120.0;
    assert!(
        lane.iter().any(|(sync, status, speed)| {
            matches!(sync, SyncStatus::On)
                && matches!(status, PlayStatus::Playing { .. })
                && (f64::from(*speed) - ratio).abs() < 0.05
        }),
        "the surviving lane stays synced and playing at the accepted 150 BPM: {lane:?}"
    );
    let peer = harness.measure_pcm().await;
    assert_varies(&peer, "the surviving participant");
    assert!(
        peak(&peer) > 0.2,
        "the peer keeps sounding on the accepted plan"
    );
    harness.close(None).await;
}

#[kithara::test(tokio, platform = all)]
async fn shutdown_releases_the_publication_session() {
    let harness = PublicationHarness::new(2).await;
    let first = harness.play_deck(0, &sine()).await;
    let second = harness.play_deck(1, &sine()).await;
    harness.arm_participant(0, first).await;
    harness.arm_participant(1, second).await;
    let at = harness.host.position() + EPOCH_RACE_LEAD_FRAMES;
    let frame = SessionFrame::new(i64::try_from(at).expect("session frame fits"));
    let target = Tempo::new(128.0).expect("admitted tempo");
    let prepared_before = prepared_frames(&harness.players);
    for player in &harness.players {
        player.hold_tempo_vote();
    }
    let seq = harness.admit_exact(target, at).await;
    let guard = harness.players[0]
        .publication_guard()
        .expect("shutdown follows a held publication");
    assert_eq!(
        guard.state(),
        PublicationState::Preparing,
        "shutdown starts while the publication is still preparing"
    );
    let after = prepared_frames(&harness.players);
    let added = frames_added(&prepared_before, &after);
    assert_eq!(
        added,
        vec![vec![frame], vec![frame]],
        "shutdown follows a real participant preparation\nbefore {prepared_before:?}\nafter {after:?}"
    );
    assert!(
        harness.log().settlements(seq).is_empty(),
        "the exact tempo is still unpublished when shutdown begins"
    );
    assert_eq!(
        guard.state(),
        PublicationState::Preparing,
        "the decks are still holding an unaccepted publication"
    );
    let log = harness.close(Some(&guard)).await;
    let settled = log.settlements(seq);
    assert!(
        log.admitted
            .iter()
            .any(|item| item.seq == seq && item.tempo == target && item.at == frame),
        "the aborted seq is the exact When::At admission"
    );
    assert!(
        settled.is_empty(),
        "closing the host records no final pass for the unpublished tempo: {settled:?}"
    );
}
