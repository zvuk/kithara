#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use kithara::{
    assets::{AssetStore, StorageBackend},
    beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION},
    host::{HostCommand, HostConfig, HostSettings, HostSettingsChange, HostSettingsControl},
    link::{
        GridAnswer, LinkedConfig, LinkedFactory, LinkedHost, LinkedHostCommand, LinkedHostConfig,
        SyncStatus,
    },
    platform::{
        sync::{Arc, Mutex},
        time::{self, Duration},
    },
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, PlayWorker, PlayWorkerConfig, ResourceConfig,
        ResourcePrep, ResourceSrc, Tempo, TrackStatus as PlayStatus,
    },
    queue::{Queue, QueueConfig, QueueSettings, TrackId, TrackSource, TrackStatus},
    signal::SessionFrame,
    sync::TempoTrajectory,
};
use kithara_command::When;
use kithara_integration_tests::offline::{
    OfflineHostHarness,
    linked::{
        LinkObservation, LinkOwnerInputKind, LinkedOwner, LinkedQueue, LinkedQueueHandle,
        ObservedFactory,
    },
};
use kithara_render::bridge::DeckSnapshot;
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

type PublicationHost = OfflineHostHarness<TestPools, LinkedOwner<TestPools>>;
type PublicationDeck = LinkedQueueHandle<TestPools>;

struct PublicationHarness {
    host: PublicationHost,
    players: Vec<PublicationDeck>,
    worker: PlayWorker<TestPools>,
    store: AssetStore<TestPools>,
    trajectory: TempoTrajectory,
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
        let host = OfflineHostHarness::layered(
            HostConfig::offline(region).settings(settings).build(),
            None,
            |core| LinkedHost::new(LinkedHostConfig::builder().inner(core).build()),
        )
        .await
        .expect("linked offline Host");
        let mut harness = Self {
            host,
            players: Vec::with_capacity(count),
            worker,
            store,
            trajectory,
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
        let mut blocks = 0;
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

    async fn admit_exact(&self, target: Tempo, at: u64) {
        let when = tempo_at(at);
        self.host
            .send(LinkedHostCommand::Host(HostCommand::Configure(
                HostSettingsChange::Tempo(target),
                when,
            )))
            .await
            .expect("exact tempo is admitted on the owner thread");
    }

    async fn close(self) {
        let Self {
            host,
            players,
            worker,
            store: _,
            trajectory: _,
            _store_dir,
        } = self;
        host.close().await;
        assert!(
            players.iter().all(|player| player.is_closed()),
            "host close drops every linked deck mailbox"
        );
        drop(players);
        kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join())
            .await
            .expect("join task")
            .expect("playback worker returns its tasks");
        drop(_store_dir);
    }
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
        observation.tracks.iter().any(|track| {
            matches!(track.sync, SyncStatus::On)
                && matches!(track.track.status, PlayStatus::Playing { .. })
                && !track.track.pending_lane
        })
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

fn assert_pcm_equal(actual: &[f32], expected: &[f32], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: length");
    let first = actual
        .iter()
        .zip(expected)
        .position(|(sample, control)| sample.to_bits() != control.to_bits());
    assert_eq!(first, None, "{what}: first differing sample at {first:?}");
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

fn silence() -> Asset {
    assets::signal_wav_silence_1s()
}

#[kithara::test(tokio, platform = all)]
async fn a_prepared_track_joins_without_disturbing_the_sounding_voice() {
    let alone = PublicationHarness::new(1).await;
    let _sounding = alone.play_deck(0, &sine()).await;
    alone.settle().await;
    let control = alone.measure_pcm().await;
    let continuation = alone.measure_pcm().await;
    assert_varies(&control, "alone sine");
    assert_ne!(
        control, continuation,
        "the sine moves, so a restarted voice cannot match its continuation"
    );
    alone.close().await;

    let mut running = PublicationHarness::new(1).await;
    let _sounding = running.play_deck(0, &sine()).await;
    running.settle().await;
    let before_join = running.measure_pcm().await;
    assert_pcm_equal(
        &before_join,
        &control,
        "the sounding deck matches its alone control before insertion",
    );

    running.insert_empty().await;
    let joined = running.players.len() - 1;
    let inserted = running.play_deck(joined, &silence()).await;
    let status = running.players[joined]
        .track(inserted)
        .map(|entry| entry.status);
    assert!(
        matches!(status, Some(TrackStatus::Loaded | TrackStatus::Consumed)),
        "the prepared track loaded in the running host: {status:?}"
    );

    let after_join = running.measure_pcm().await;
    assert!(
        running.players[joined].observe(|observation| {
            observation
                .tracks
                .iter()
                .any(|track| matches!(track.track.status, PlayStatus::Playing { .. }))
        }),
        "the prepared track is playing after it joins the render: {:?}",
        participant_view(&running.players[joined])
    );
    assert!(
        publishes_source(&running.players[joined]),
        "the inserted deck renders a source into the mixer"
    );
    assert!(
        publishes_source(&running.players[0]),
        "the sounding deck is still rendering"
    );
    assert_pcm_equal(
        &after_join,
        &continuation,
        "a playing silent insertion leaves the sine on its uninterrupted continuation",
    );
    running.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn an_epoch_restart_between_preparation_and_acceptance_refuses_exact_tempo() {
    let harness = PublicationHarness::new(2).await;
    let first = harness.play_deck(0, &sine()).await;
    let second = harness.play_deck(1, &sine()).await;
    harness.arm_participant(0, first).await;
    harness.arm_participant(1, second).await;
    let before = harness.host.with(|host| host.tempo()).await;
    let axis_before = harness.host.session_grid().await.axis();
    let at = harness.host.position() + EPOCH_RACE_LEAD_FRAMES;
    let target = Tempo::new(180.0).expect("exact tempo");
    let frame = SessionFrame::new(i64::try_from(at).expect("session frame fits"));
    let prepared_before = prepared_frames(&harness.players);

    harness.admit_exact(target, at).await;
    let admitted = harness.host.with(|host| host.tempo()).await;
    assert_eq!(
        admitted, before,
        "the owner ticket admits the exact tempo and does not settle it"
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
    while harness.host.position() <= at {
        assert!(
            blocks < EPOCH_RACE_LEAD_BLOCKS + 8,
            "render did not pass the prepared frame"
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
    assert_eq!(
        after, before,
        "an exact tempo prepared on the old epoch does not settle after the restart"
    );
    assert_ne!(
        after, target,
        "the refused exact request never becomes accepted"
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
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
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
        "acceptance waits on two linked participants, not an unaffected tempo write\nbefore {prepared_before:?}\nafter {after:?}"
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
        if matches!(seen, Some(TrackStatus::Failed { .. })) {
            break;
        }
    }
    assert!(
        matches!(seen, Some(TrackStatus::Failed { .. })),
        "cancel injects a real source failure: {seen:?}"
    );
    assert_eq!(
        harness.host.with(|host| host.tempo()).await,
        accepted,
        "a post-acceptance source failure does not roll back the accepted tempo"
    );
    let peer = harness.measure_pcm().await;
    assert_varies(&peer, "the surviving participant");
    assert!(
        peak(&peer) > 0.2,
        "the peer keeps sounding on the accepted plan"
    );
    harness.close().await;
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
    harness.admit_exact(target, at).await;
    let after = prepared_frames(&harness.players);
    let added = frames_added(&prepared_before, &after);
    assert_eq!(
        added,
        vec![vec![frame], vec![frame]],
        "shutdown follows a real participant preparation\nbefore {prepared_before:?}\nafter {after:?}"
    );
    assert!(
        harness.players.iter().all(|player| !player.is_closed()),
        "the decks are live until the host closes"
    );
    harness.close().await;
}
