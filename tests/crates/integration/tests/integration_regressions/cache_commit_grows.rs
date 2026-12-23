#![cfg(not(target_arch = "wasm32"))]

use std::path::Path;

use kithara::{
    assets::{AssetEvent, AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig, DownloaderEvent},
    events::{EventReceiver, EventSet},
    host::HostConfig,
    net::NetOptions,
    platform::{CancelToken, sync::Arc, time::Duration},
    play::{ResourceConfig, ResourceSrc},
    queue::{Queue, QueueConfig, QueueControl, TrackSource, Transition},
};
use kithara_integration_tests::{
    BehaviorHandle, Content, Delivery, FixtureBehavior, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    kithara,
    offline::{OfflineQueue, RENDER_PACE},
};
use kithara_test_fixtures::fixtures::tone_mp3;
use kithara_test_utils::{TestTempDir, temp_dir};

#[derive(Clone, Debug, EventSet)]
enum TransferEvent {
    Asset(AssetEvent),
    Downloader(DownloaderEvent),
}

#[derive(Default)]
struct Transfer {
    committed_len: Option<u64>,
    completed_bytes: u64,
    saw_first_byte: bool,
}

async fn observe_transfer(rx: &mut EventReceiver<TransferEvent>, deadline: Duration) -> Transfer {
    let mut transfer = Transfer::default();
    let _ = kithara::platform::time::timeout(deadline, async {
        loop {
            let envelope = rx
                .recv()
                .await
                .expect("cache transfer topics stay open and do not lag");
            match envelope.event {
                TransferEvent::Downloader(DownloaderEvent::FirstByte { status: 200, .. }) => {
                    transfer.saw_first_byte = true;
                }
                TransferEvent::Downloader(DownloaderEvent::RequestCompleted {
                    bytes_transferred,
                    ..
                }) => {
                    transfer.completed_bytes = transfer.completed_bytes.max(bytes_transferred);
                }
                TransferEvent::Asset(AssetEvent::Committed {
                    final_len: Some(final_len),
                    ..
                }) if final_len > 0 => {
                    transfer.committed_len = Some(final_len);
                }
                _ => {}
            }
            if transfer.saw_first_byte
                && transfer.completed_bytes > 0
                && transfer.committed_len.is_some()
            {
                return;
            }
        }
    })
    .await;
    transfer
}

fn resource_config(
    handle: &BehaviorHandle,
    downloader: &Downloader,
    store: &AssetStore<TestPools>,
    name: &str,
) -> ResourceConfig<TestPools> {
    let url = handle.child_url(name);
    ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid fixture URL"))
        .downloader(downloader.clone())
        .store(store.clone())
        .build()
}

fn dir_size_bytes(root: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        } else {
            total = total.saturating_add(metadata.len());
        }
    }
    total
}

async fn load_and_observe(
    queue: &OfflineQueue<TestPools>,
    rx: &mut EventReceiver<TransferEvent>,
    handle: &BehaviorHandle,
    downloader: &Downloader,
    store: &AssetStore<TestPools>,
    name: &str,
) -> Transfer {
    let source = TrackSource::Config(Box::new(resource_config(handle, downloader, store, name)));
    let id = queue
        .run(move |q| q.append(source))
        .await
        .expect("queue is open while loading the fixture");
    queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .unwrap_or_else(|error| panic!("select {name}: {error}"));
    observe_transfer(rx, Duration::from_secs(20)).await
}

#[kithara::test(tokio, multi_thread, timeout(Heavy))]
async fn played_tracks_land_in_the_disk_cache(tone_mp3: &'static [u8], temp_dir: TestTempDir) {
    let helper = TestServerHelper::new().await;
    let handles: Vec<_> = (0..2)
        .map(|_| {
            helper.register_behavior(FixtureBehavior {
                content: Content::StaticBytes {
                    bytes: Arc::new(tone_mp3.to_vec()),
                    content_type: Some("audio/mpeg"),
                },
                delivery: Delivery::Throttle {
                    chunk: 32 * 1024,
                    delay_ms: 10,
                },
            })
        })
        .collect();
    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );
    let player = kithara::play::ResourcePrep::builder()
        .worker(kithara::play::PlayWorker::new(
            kithara::play::PlayWorkerConfig::builder(pools.clone()).build(),
        ))
        .build();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp_dir.path().to_path_buf(),
        })
        .event_bus(player.bus.clone())
        .build();
    let queue = OfflineQueue::paced(
        HostConfig::offline(pools).build(),
        Queue::new(
            QueueConfig::builder()
                .prep(player)
                .store(store.clone())
                .build(),
        ),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");
    let mut rx = queue.subscribe();

    let before = dir_size_bytes(temp_dir.path());
    let first = load_and_observe(
        &queue,
        &mut rx,
        &handles[0],
        &downloader,
        &store,
        "first.mp3",
    )
    .await;
    assert!(
        handles[0].request_count() > 0 && first.saw_first_byte && first.completed_bytes > 0,
        "precondition: first throttled transfer did not complete with bytes \
         (requests={}, first_byte={}, bytes={})",
        handles[0].request_count(),
        first.saw_first_byte,
        first.completed_bytes
    );
    let first_commit = first.committed_len.unwrap_or_else(|| {
        panic!(
            "first transfer completed {} bytes but no AssetEvent::Committed arrived",
            first.completed_bytes
        )
    });
    let after_first = dir_size_bytes(temp_dir.path());
    assert!(
        after_first > before,
        "first asset committed {first_commit} bytes but cache root did not grow \
         ({before} -> {after_first} bytes)"
    );

    let second = load_and_observe(
        &queue,
        &mut rx,
        &handles[1],
        &downloader,
        &store,
        "second.mp3",
    )
    .await;
    assert!(
        handles[1].request_count() > 0 && second.saw_first_byte && second.completed_bytes > 0,
        "precondition: second throttled transfer did not complete with bytes \
         (requests={}, first_byte={}, bytes={})",
        handles[1].request_count(),
        second.saw_first_byte,
        second.completed_bytes
    );
    let second_commit = second.committed_len.unwrap_or_else(|| {
        panic!(
            "second transfer completed {} bytes but no AssetEvent::Committed arrived",
            second.completed_bytes
        )
    });
    let after_second = dir_size_bytes(temp_dir.path());
    assert!(
        after_second > after_first,
        "second asset committed {second_commit} bytes but cache did not grow \
         ({after_first} -> {after_second} bytes)"
    );

    queue
        .run(QueueControl::clear)
        .await
        .expect("the queue clears");
    queue.close().await;
}

#[kithara::test(tokio)]
async fn transfer_observation_ignores_unrelated_topic_overflow() {
    use std::num::NonZeroU64;

    use kithara::{
        download::RequestId,
        events::{BusEvent, EventBus},
        platform::tokio::sync::broadcast::error::TryRecvError,
    };

    let bus = EventBus::new(4);
    let mut rx = bus.subscribe();
    let mut noisy = bus.subscribe::<BusEvent>();
    for dropped in 0..5 {
        bus.publish(BusEvent::Overflow { scope: 0, dropped });
    }
    assert!(matches!(noisy.try_recv(), Err(TryRecvError::Lagged(1))));
    let request_id = RequestId::new(NonZeroU64::MIN);
    bus.publish(DownloaderEvent::FirstByte {
        request_id,
        ttfb: Duration::ZERO,
        status: 200,
        partial: false,
    });
    bus.publish(DownloaderEvent::RequestCompleted {
        request_id,
        bytes_transferred: 32,
        duration: Duration::from_millis(1),
        bandwidth_bps: 256_000,
    });
    bus.publish(AssetEvent::Committed {
        asset_root: "cache".to_owned(),
        rel_path: "track.mp3".to_owned(),
        final_len: Some(32),
    });

    let transfer = observe_transfer(&mut rx, Duration::from_secs(1)).await;
    assert!(transfer.saw_first_byte);
    assert_eq!(transfer.completed_bytes, 32);
    assert_eq!(transfer.committed_len, Some(32));
}
