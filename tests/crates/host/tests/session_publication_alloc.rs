#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara::{
    assets::{AssetStore, StorageBackend},
    host::{HostConfig, HostSettings, HostSettingsChange, HostSettingsControl},
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, PlayWorker, PlayWorkerConfig, ResourcePrep,
        Tempo,
    },
    queue::{Queue, QueueConfig, QueueSettings, TrackSource, Transition},
    signal::SessionFrame,
};
use kithara_command::When;
use kithara_config::Configure;
use kithara_integration_tests::offline::{OfflineHostHarness, asset_source};
use kithara_test_fixtures::assets;
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
const BLOCK_FRAMES_U64: u64 = 512;
const SETTLE_BLOCKS: usize = 24;

fn tempo_at(frame: u64) -> When<SessionFrame> {
    When::At(SessionFrame::new(
        i64::try_from(frame).expect("session frame fits"),
    ))
}

fn queue_config(
    store: AssetStore<TestPools>,
    worker: PlayWorker<TestPools>,
) -> QueueConfig<TestPools> {
    QueueConfig::builder()
        .store(store)
        .prep(ResourcePrep::builder().worker(worker).build())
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

#[kithara::test(tokio)]
async fn plan_replacement_render_callback_never_allocates_or_frees() {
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
        HostConfig::offline(region)
            .settings(HostSettings::builder().sample_rate(sample_rate).build())
            .build(),
    )
    .await
    .expect("offline Host");

    let (first, _) = host
        .insert_observed(Queue::new(queue_config(store.clone(), worker.clone())))
        .await
        .expect("first deck");
    let (second, _) = host
        .insert_observed(Queue::new(queue_config(store, worker.clone())))
        .await
        .expect("second deck");

    for (member, asset) in [
        (&first, &assets::fixed_constant_wav_cd_fifth_1323000()),
        (
            &second,
            &assets::fixed_constant_wav_cd_three_tenths_1323000(),
        ),
    ] {
        let player = member.control().clone();
        let source = TrackSource::Uri(asset_source(asset));
        let id = host
            .run(move || {
                let id = player.append(source).expect("append");
                player.select(id, Transition::None).expect("select");
                player.play();
                id
            })
            .await;
        kithara_integration_tests::waits::wait_for_loader_done(
            member.control(),
            id,
            kithara::platform::time::Duration::from_secs(30),
        )
        .await
        .expect("deck loads");
    }

    for _ in 0..SETTLE_BLOCKS {
        let _ = host.render(BLOCK_FRAMES).await;
    }

    let replacement = Tempo::new(128.0).expect("replacement tempo");
    let at = host.position() + BLOCK_FRAMES_U64 * 8;
    let when = tempo_at(at);
    host.with(move |host| host.configure(HostSettingsChange::Tempo(replacement), when))
        .await
        .expect("replacement posts");

    while host.position() < at + BLOCK_FRAMES_U64 * 2 {
        host.on_owner(|mut render| {
            let mut out = vec![0.0; BLOCK_FRAMES * 2];
            assert_no_alloc(|| {
                let _ = render.render_into(BLOCK_FRAMES, &mut out);
            });
        })
        .await;
    }

    assert_eq!(
        host.with(|host| host.tempo()).await,
        replacement,
        "replacement applies under assert_no_alloc render"
    );

    drop(first);
    drop(second);
    host.close().await;
    kithara::platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join())
        .await
        .expect("join task")
        .expect("playback worker returns");
}
