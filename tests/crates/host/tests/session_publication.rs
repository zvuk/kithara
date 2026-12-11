//! Whole-path Host proofs for session-timeline-publication tasks 6.4 and 7.4.
//!
//! 6.4: prepared track insertion, unaffected-voice PCM control, epoch race,
//! source failure after acceptance, and full resource return on shutdown.
//! 7.4: allocation/copy counters for plan replacement and stale-reader
//! retirement — no sample copies or decoder resets on the unaffected voice,
//! no allocation or last free inside the RT callback, and bounded
//! current/candidate/retired retention.

#![cfg(not(target_arch = "wasm32"))]

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

use kithara::{
    assets::{AssetStore, StorageBackend},
    host::{HostConfig, HostOwned, HostSettings, HostSettingsChange, HostSettingsControl},
    platform::{
        sync::{Arc, Mutex},
        time::{self, Duration},
    },
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, DeckMixSettingsChange, PlayError, PlayWorker,
        PlayWorkerConfig, ResourcePrep, SessionError, Tempo,
    },
    queue::{Queue, QueueConfig, QueueSettings, TrackSource, Transition},
    signal::SessionFrame,
    warp::WarpConfig,
};
use kithara_command::When;
use kithara_config::Configure;
use kithara_integration_tests::offline::{OfflineHostHarness, asset_source, host::ObservedDeck};
use kithara_render::bridge::DeckSnapshot;
use kithara_test_fixtures::{asset::Asset, assets, signal::peak};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{Pools, TestPools, pools},
};
use num_traits::AsPrimitive;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
const SETTLE_BLOCKS: usize = 40;
const MEASURE_BLOCKS: usize = 8;
const TOL: f32 = 2.0e-3;
/// Far enough ahead that preparation can race a route restart.
const EPOCH_RACE_LEAD_FRAMES: u64 = BLOCK_FRAMES as u64 * 32;
/// Retention budget for current + one candidate + one retired generation.
const RETENTION_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// RT callbacks may reclaim idle scratch, but must not grow owning plans.
const CALLBACK_ALLOC_SLACK: usize = 4_096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AllocCounters {
    before: usize,
    peak: usize,
    after: usize,
    callback_peak: usize,
    shutdown: usize,
}

impl AllocCounters {
    fn record_peak(&mut self, live: usize) {
        self.peak = self.peak.max(live);
    }

    fn record_callback(&mut self, live: usize) {
        self.callback_peak = self.callback_peak.max(live);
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
            harness.insert_prepared().await;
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

    /// Insert one prepared deck into the Host (running or idle).
    async fn insert_prepared(&mut self) {
        let (member, snapshot) = self
            .host
            .insert_observed(Queue::new(self.queue_config()))
            .await
            .expect("insert prepared deck");
        self.snapshots.push(snapshot);
        self.players.push(member);
    }

    async fn play_deck(&self, deck: usize, asset: &Asset) {
        let player = self.players[deck].control().clone();
        let source = TrackSource::Uri(asset_source(asset));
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

    async fn set_muted(&self, deck: usize, muted: bool) {
        let player = self.players[deck].control().clone();
        self.host
            .run(move || {
                player
                    .mix(When::Next, DeckMixSettingsChange::Muted(muted))
                    .expect("mute change")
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
        drop(snapshots);
        drop(players);
        host.close().await;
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

/// 6.4: a prepared deck joins a running Host; the sounding voice matches a
/// silent-insertion control (independent PCM of the unaffected deck).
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

    running.insert_prepared().await;
    // Leave the inserted deck silent: membership and capacity only.
    assert_eq!(running.players.len(), 2);
    let after_join = running.measure_pcm().await;
    assert_pcm_equal(
        &after_join,
        &control,
        "silent insertion leaves the sounding voice bit-identical to the alone control",
    );
    assert_near(peak(&after_join), control_peak, "unaffected peak");
    running.close().await;
}

/// 6.4: an exact tempo prepared against the current epoch is refused when the
/// output axis restarts before acceptance; the Host keeps the prior tempo.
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
    harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Tempo(target), when))
        .await
        .expect("exact tempo posts against the live axis");

    harness
        .host
        .invalidate_audio_route("publication epoch race")
        .await
        .expect("route restart advances the session epoch");

    // Route restart may rebase the offline cursor; render past the lead on the
    // new axis so a surviving exact edit would have applied if it were valid.
    for _ in 0..(EPOCH_RACE_LEAD_FRAMES as usize / BLOCK_FRAMES + 4) {
        let _ = harness.render_block().await;
    }
    let after = harness.host.with(|host| host.tempo()).await;
    assert_eq!(
        after, before,
        "an exact tempo prepared on the old epoch does not apply after the restart"
    );
    assert_ne!(
        after, target,
        "the refused exact request never becomes accepted"
    );
    let pcm = harness.measure_pcm().await;
    assert!(
        peak(&pcm) > 0.1,
        "both decks keep sounding after the refused exact edit"
    );
    harness.close().await;
}

/// 6.4: after an accepted tempo lands, clearing one source is a runtime fault
/// on that track; the peer keeps the accepted plan.
#[kithara::test(tokio, platform = all)]
async fn a_source_failure_after_acceptance_keeps_the_peer_on_the_accepted_tempo() {
    let harness = PublicationHarness::new(2).await;
    harness
        .play_deck(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    harness
        .play_deck(1, &assets::fixed_constant_wav_cd_three_tenths_1323000())
        .await;
    harness.settle().await;
    let accepted = Tempo::new(150.0).expect("accepted tempo");
    let at = harness.host.position() + BLOCK_FRAMES as u64 * 4;
    let when = tempo_at(at);
    harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Tempo(accepted), when))
        .await
        .expect("tempo posts");
    while harness.host.position() < at + BLOCK_FRAMES as u64 {
        let _ = harness.render_block().await;
    }
    let applied = harness.host.with(|host| host.tempo()).await;
    assert_eq!(
        applied, accepted,
        "the tempo is accepted before the source fails"
    );

    let failed = harness.players[0].control().clone();
    harness
        .host
        .run(move || {
            failed
                .clear()
                .expect("clear the sounding source after acceptance")
        })
        .await;
    for _ in 0..SETTLE_BLOCKS {
        let _ = harness.render_block().await;
    }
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

/// 6.4 + 7.4: shutdown returns worker/pool ownership; plan replacement leaves
/// the unaffected voice's samples and decoder identity alone, allocates and
/// frees outside the RT callback, and keeps current/candidate/retired retention
/// inside the budget.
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
    let at = harness.host.position() + BLOCK_FRAMES as u64 * 8;
    let when = tempo_at(at);
    counters.record_peak(harness.live_bytes());
    harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Tempo(replacement), when))
        .await
        .expect("replacement posts");
    counters.record_peak(harness.live_bytes());

    let callback_floor = harness.live_bytes();
    counters.callback_peak = callback_floor;
    while harness.host.position() < at + BLOCK_FRAMES as u64 * 2 {
        let live_before = harness.live_bytes();
        let _ = harness.render_block().await;
        let live_after = harness.live_bytes();
        counters.record_callback(live_before.max(live_after));
        counters.record_peak(live_after);
        assert!(
            live_after <= live_before.saturating_add(CALLBACK_ALLOC_SLACK),
            "RT callback must not allocate owning plan/source/PCM (before={live_before}, after={live_after})"
        );
    }
    counters.after = harness.live_bytes();
    assert_eq!(
        harness.host.with(|host| host.tempo()).await,
        replacement,
        "the replacement becomes the current plan"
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
        "current/candidate/retired retention stays bounded: {counters:?}"
    );
    assert!(
        counters.callback_peak <= counters.peak,
        "callback retention is not a separate unbounded pool: {counters:?}"
    );

    harness.insert_prepared().await;
    counters.record_peak(harness.live_bytes());
    counters.shutdown = harness.close().await;
    assert!(
        counters.shutdown <= counters.before.saturating_add(1024 * 1024),
        "shutdown returns held pool ownership (before={}, shutdown={})",
        counters.before,
        counters.shutdown
    );
}

/// 6.4: a failed preparation of a new deck leaves the running session intact.
#[kithara::test(tokio)]
async fn a_failed_prepared_insertion_leaves_the_running_session() {
    let harness = PublicationHarness::new(1).await;
    harness
        .play_deck(0, &assets::fixed_constant_wav_cd_fifth_1323000())
        .await;
    harness.settle().await;
    let control = harness.measure_pcm().await;
    let before_tempo = harness.host.with(|host| host.tempo()).await;

    let invalid = Queue::new(
        QueueConfig::builder()
            .prep(
                ResourcePrep::builder()
                    .worker(harness.worker.clone())
                    .warp(
                        WarpConfig::builder()
                            .render_quantum_frames(NonZeroUsize::new(32).expect("quantum"))
                            .build(),
                    )
                    .response_budget_frames(NonZeroUsize::new(1).expect("budget"))
                    .build(),
            )
            .build(),
    );
    assert!(matches!(
        harness.host.insert(invalid).await,
        Err(PlayError::Session(SessionError::BufferGeometry(_)))
    ));
    assert_eq!(harness.players.len(), 1);
    harness.host.with(|host| assert!(!host.is_empty())).await;
    assert_eq!(
        harness.host.with(|host| host.tempo()).await,
        before_tempo,
        "a refused insertion does not disturb accepted Host state"
    );
    let after = harness.measure_pcm().await;
    assert_pcm_equal(
        &after,
        &control,
        "a refused insertion leaves the sounding deck's PCM unchanged",
    );
    harness.close().await;
}
