#![cfg(not(target_arch = "wasm32"))]

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

use kithara::{
    assets::{AssetStore, StorageBackend},
    host::{
        HostCommand, HostConfig, HostOwned, HostSettings, HostSettingsChange, HostSettingsControl,
    },
    platform::{
        sync::{Arc, Mutex},
        time::{self, Duration, Instant},
    },
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, DeckMixSettingsChange, PlayError, PlayWorker,
        PlayWorkerConfig, ResourceConfig, ResourcePrep, ResourceSrc, Tempo,
    },
    queue::{Queue, QueueConfig, QueueSettings, TrackSource, TrackStatus, Transition},
    signal::SessionFrame,
};
use kithara_command::{Refused, When};
use kithara_config::Configure;
use kithara_integration_tests::offline::{OfflineHostHarness, host::ObservedDeck};
use kithara_render::bridge::DeckSnapshot;
use kithara_test_fixtures::{asset::Asset, assets, signal::peak};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{Pools, TestPools, pools},
    cancel_token,
};
use num_traits::AsPrimitive;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
const BLOCK_FRAMES_U64: u64 = 512;
const SETTLE_BLOCKS: usize = 40;
const MEASURE_BLOCKS: usize = 8;
const TOL: f32 = 2.0e-3;
const EPOCH_RACE_LEAD_BLOCKS: usize = 32;
const EPOCH_RACE_LEAD_FRAMES: u64 = BLOCK_FRAMES_U64 * 32;
const RETENTION_BUDGET_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AllocCounters {
    before: usize,
    peak: usize,
    after: usize,
    shutdown: usize,
}

impl AllocCounters {
    fn record_peak(&mut self, live: usize) {
        self.peak = self.peak.max(live);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VoiceIdentity {
    source_revision: u64,
    render_revision: u64,
    mapping_revision: Option<u64>,
}

impl VoiceIdentity {
    fn from_snapshot(snapshot: &DeckSnapshot) -> Option<Self> {
        let source = snapshot.slots.iter().find_map(|slot| slot.source)?;
        Some(Self {
            source_revision: source.source_revision,
            render_revision: source.render_revision,
            mapping_revision: source.mapping_revision.map(NonZeroU64::get),
        })
    }
}

type ObservedQueue = ObservedDeck<Queue<TestPools>>;

struct PublicationHarness {
    host: OfflineHostHarness<TestPools>,
    players: Vec<HostOwned<ObservedQueue>>,
    snapshots: Vec<Arc<Mutex<DeckSnapshot>>>,
    worker: PlayWorker<TestPools>,
    store: AssetStore<TestPools>,
    region: Pools,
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
        let host = OfflineHostHarness::new(
            HostConfig::offline(region.clone())
                .settings(HostSettings::builder().sample_rate(sample_rate).build())
                .build(),
        )
        .await
        .expect("offline Host");
        let mut harness = Self {
            host,
            players: Vec::with_capacity(count),
            snapshots: Vec::with_capacity(count),
            worker,
            store,
            region,
            _store_dir: store_dir,
        };
        for _ in 0..count {
            harness.insert_empty().await;
        }
        harness
    }

    fn queue_config(&self) -> QueueConfig<TestPools> {
        QueueConfig::builder()
            .store(self.store.clone())
            .prep(ResourcePrep::builder().worker(self.worker.clone()).build())
            .settings(
                QueueSettings::builder()
                    .crossfade(CrossfadeSettings {
                        duration: Seconds(0.0),
                        ..Default::default()
                    })
                    .build(),
            )
            .build()
    }

    async fn insert_empty(&mut self) {
        let (member, snapshot) = self
            .host
            .insert_observed(Queue::new(self.queue_config()))
            .await
            .expect("insert deck");
        self.snapshots.push(snapshot);
        self.players.push(member);
    }

    async fn insert_prepared(&mut self, asset: &Asset) {
        self.insert_empty().await;
        let deck = self.players.len() - 1;
        self.play_deck(deck, asset).await;
        self.set_muted(deck, true).await;
    }

    async fn play_deck(&self, deck: usize, asset: &Asset) {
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
                player.select(id, Transition::None).expect("select");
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
    }

    async fn play_deck_cancellable(
        &self,
        deck: usize,
        asset: &Asset,
    ) -> kithara::platform::CancelToken {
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
                player.select(id, Transition::None).expect("select");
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
        cancel
    }

    async fn set_muted(&self, deck: usize, muted: bool) {
        let player = self.players[deck].control().clone();
        self.host
            .run(move || {
                player
                    .mix(When::Next, DeckMixSettingsChange::Muted(muted))
                    .expect("mute change");
            })
            .await;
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

    fn live_bytes(&self) -> usize {
        self.region.stats().allocated_bytes
    }

    fn snapshot(&self, deck: usize) -> DeckSnapshot {
        self.snapshots[deck].lock().clone()
    }

    async fn close(self) -> usize {
        let Self {
            host,
            players,
            snapshots,
            worker,
            store: _,
            region,
            _store_dir,
        } = self;
        host.close().await;
        drop(snapshots);
        drop(players);
        kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join())
            .await
            .expect("join task")
            .expect("playback worker returns");
        drop(_store_dir);
        region.stats().allocated_bytes
    }
}

fn assert_pcm_equal(actual: &[f32], expected: &[f32], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: length");
    let first = actual
        .iter()
        .zip(expected)
        .position(|(a, e)| a.to_bits() != e.to_bits());
    assert_eq!(first, None, "{what}: first differing sample at {first:?}");
}

fn assert_near(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < TOL,
        "{what}: got {actual}, expected {expected}"
    );
}

fn tempo_at(frame: u64) -> When<SessionFrame> {
    When::At(SessionFrame::new(
        i64::try_from(frame).expect("session frame fits"),
    ))
}

#[kithara::test(tokio, platform = all)]
async fn a_prepared_track_joins_without_disturbing_the_sounding_voice() {
    let alone = PublicationHarness::new(1).await;
    alone
        .play_deck(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    alone.settle().await;
    let control = alone.measure_pcm().await;
    let control_peak = peak(&control);
    alone.close().await;

    let mut running = PublicationHarness::new(1).await;
    running
        .play_deck(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    running.settle().await;
    let before_join = running.measure_pcm().await;
    assert_pcm_equal(
        &before_join,
        &control,
        "the sounding deck matches its alone control before insertion",
    );

    running
        .insert_prepared(&assets::fixed_constant_wav_cd_three_tenths_1323000())
        .await;
    assert_eq!(running.players.len(), 2);
    let after_join = running.measure_pcm().await;
    assert_pcm_equal(
        &after_join,
        &control,
        "a muted prepared insertion leaves the sounding voice bit-identical to the alone control",
    );
    assert_near(peak(&after_join), control_peak, "unaffected peak");
    running.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn an_epoch_restart_between_preparation_and_acceptance_refuses_exact_tempo() {
    let harness = PublicationHarness::new(2).await;
    harness
        .play_deck(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    harness
        .play_deck(1, &assets::fixed_constant_wav_cd_three_tenths_1323000())
        .await;
    harness.settle().await;
    let before = harness.host.with(|host| host.tempo()).await;
    let at = harness.host.position() + EPOCH_RACE_LEAD_FRAMES;
    let target = Tempo::new(180.0).expect("exact tempo");
    let when = tempo_at(at);

    let ticket = harness
        .host
        .with(move |host| {
            host.send(HostCommand::Configure(
                HostSettingsChange::Tempo(target),
                when,
            ))
        })
        .await
        .expect("exact tempo posts into the owner mailbox before acceptance settles");

    harness
        .host
        .invalidate_audio_route("publication epoch race")
        .await
        .expect("route restart advances the session epoch before acceptance");

    let admitted = ticket
        .wait_until(Instant::now() + Duration::from_secs(2))
        .unwrap_or_else(|_| panic!("admission ticket must answer"))
        .map_err(|refused| match refused {
            Refused::Owner(error) => error,
            Refused::Unanswered => PlayError::SessionGone {
                reason: "exact tempo post went unanswered",
            },
        });
    assert!(
        admitted.is_ok(),
        "mailbox admission answers before the restart retires the pending exact request: {admitted:?}"
    );

    for _ in 0..(EPOCH_RACE_LEAD_BLOCKS + 4) {
        let _ = harness.render_block().await;
    }
    assert!(
        harness.host.position() > at,
        "render must pass the refused exact frame"
    );
    let after = harness.host.with(|host| host.tempo()).await;
    assert_eq!(
        after, before,
        "an exact tempo prepared on the old epoch does not apply after the restart"
    );
    assert_ne!(
        after, target,
        "the refused exact request never becomes accepted"
    );

    let refused = harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Tempo(target), when))
        .await;
    assert!(
        matches!(refused, Err(PlayError::Late)),
        "exact tempo on the pre-restart frame ends as an explicit Late refusal: {refused:?}"
    );

    let pcm = harness.measure_pcm().await;
    assert!(
        peak(&pcm) > 0.1,
        "both decks keep sounding after the refused exact edit"
    );
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn a_source_failure_after_acceptance_keeps_the_peer_on_the_accepted_tempo() {
    let harness = PublicationHarness::new(2).await;
    let cancel = harness
        .play_deck_cancellable(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    harness
        .play_deck(1, &assets::fixed_constant_wav_cd_three_tenths_1323000())
        .await;
    harness.settle().await;
    let accepted = Tempo::new(150.0).expect("accepted tempo");
    let at = harness.host.position() + BLOCK_FRAMES_U64 * 4;
    let when = tempo_at(at);
    harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Tempo(accepted), when))
        .await
        .expect("tempo posts");
    while harness.host.position() < at + BLOCK_FRAMES_U64 {
        let _ = harness.render_block().await;
    }
    let applied = harness.host.with(|host| host.tempo()).await;
    assert_eq!(
        applied, accepted,
        "the tempo is accepted before the source fails"
    );

    let failed_id = harness.players[0]
        .control()
        .current()
        .expect("failed deck has a current item")
        .id;
    cancel.cancel();
    for _ in 0..SETTLE_BLOCKS {
        let _ = harness.render_block().await;
        if let Some(entry) = harness.players[0].control().track(failed_id)
            && matches!(entry.status, TrackStatus::Failed(_))
        {
            break;
        }
    }
    let status = harness.players[0]
        .control()
        .track(failed_id)
        .map(|entry| entry.status);
    assert!(
        matches!(status, Some(TrackStatus::Failed(_))),
        "cancel injects a real source failure: {status:?}"
    );
    assert_eq!(
        harness.host.with(|host| host.tempo()).await,
        accepted,
        "a post-acceptance source failure does not roll back the accepted tempo"
    );
    let peer = harness.measure_pcm().await;
    assert_near(
        peak(&peer),
        0.3,
        "the peer keeps its independent contribution on the accepted plan",
    );
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn plan_replacement_counters_and_shutdown_return_resources() {
    let mut harness = PublicationHarness::new(2).await;
    harness
        .play_deck(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    harness
        .play_deck(1, &assets::fixed_constant_wav_cd_three_tenths_1323000())
        .await;
    harness.settle().await;

    let mut counters = AllocCounters {
        before: harness.live_bytes(),
        peak: harness.live_bytes(),
        ..AllocCounters::default()
    };
    let unaffected_before = VoiceIdentity::from_snapshot(&harness.snapshot(1))
        .expect("unaffected deck publishes source identity");

    harness.set_muted(0, true).await;
    harness.settle().await;
    let control_pcm = harness.measure_pcm().await;
    harness.set_muted(0, false).await;
    harness.settle().await;

    let replacement = Tempo::new(128.0).expect("replacement tempo");
    let at = harness.host.position() + BLOCK_FRAMES_U64 * 8;
    let when = tempo_at(at);
    counters.record_peak(harness.live_bytes());
    harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Tempo(replacement), when))
        .await
        .expect("replacement posts");
    counters.record_peak(harness.live_bytes());

    while harness.host.position() < at + BLOCK_FRAMES_U64 * 2 {
        let _ = harness.render_block().await;
        counters.record_peak(harness.live_bytes());
    }
    counters.after = harness.live_bytes();
    assert_eq!(
        harness.host.with(|host| host.tempo()).await,
        replacement,
        "the replacement becomes the current plan"
    );
    assert!(
        counters.after <= counters.peak,
        "post-replacement live bytes stay within the observed peak: {counters:?}"
    );

    harness.set_muted(0, true).await;
    harness.settle().await;
    let after_pcm = harness.measure_pcm().await;
    assert_pcm_equal(
        &after_pcm,
        &control_pcm,
        "plan replacement copies no samples of the unaffected voice",
    );
    let unaffected_after = VoiceIdentity::from_snapshot(&harness.snapshot(1))
        .expect("unaffected deck still publishes source identity");
    assert_eq!(
        unaffected_after.source_revision, unaffected_before.source_revision,
        "plan replacement must not reset the unaffected decoder"
    );
    assert_eq!(
        unaffected_after.render_revision, unaffected_before.render_revision,
        "unaffected render identity is stable across the replacement"
    );
    assert_eq!(
        unaffected_after.mapping_revision, unaffected_before.mapping_revision,
        "unaffected mapping identity is stable across the replacement"
    );

    assert!(
        counters.peak.saturating_sub(counters.before) < RETENTION_BUDGET_BYTES,
        "aggregate current/candidate/retired pool retention stays bounded: {counters:?}"
    );

    harness
        .insert_prepared(&assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    counters.record_peak(harness.live_bytes());
    counters.shutdown = harness.close().await;
    assert!(
        counters.shutdown <= counters.before.saturating_add(256 * 1024),
        "Host close then worker join returns held pool ownership (before={}, shutdown={})",
        counters.before,
        counters.shutdown
    );
}
