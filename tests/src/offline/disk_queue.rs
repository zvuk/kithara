use std::{num::NonZeroUsize, path::Path};

use kithara::{
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig},
    host::HostConfig,
    net::NetOptions,
    platform::{CancelToken, time::Duration},
    play::{
        CrossfadeLength::Seconds, CrossfadeSettings, PlayWorker, PlayWorkerConfig, ResourcePrep,
    },
    queue::{Queue, QueueConfig, QueueSettings},
};

use super::{OfflineQueue, QueueTicker, RENDER_PACE, audio_clock_pace};
use crate::bufpool_ext::{Pools, TestPools, pools};

/// Opens a paced offline queue over caller-owned pools and storage.
pub async fn open_paced_queue(
    pools: Pools,
    store: AssetStore<TestPools>,
) -> OfflineQueue<TestPools> {
    let player = ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(pools.clone()).build(),
        ))
        .build();
    OfflineQueue::paced(
        HostConfig::offline(pools).build(),
        Queue::new(QueueConfig::builder().prep(player).store(store).build()),
        RENDER_PACE,
    )
    .await
    .unwrap_or_else(|error| panic!("create product offline queue: {error}"))
}

/// How the offline Host advances while the test waits on state.
#[derive(Clone, Copy, Debug, Default)]
pub enum RenderPacing {
    /// One block every [`RENDER_PACE`].
    #[default]
    Fixed,
    /// One block per block of audio clock.
    AudioClock,
    /// The playhead moves only where the test renders.
    Unpaced,
}

/// Product queue on an offline Host over a disk asset store. Holds its
/// loader downloader and a ticker acting as the app update loop.
#[non_exhaustive]
pub struct DiskQueue {
    pub queue: OfflineQueue<TestPools>,
    pub downloader: Downloader,
    pub store: AssetStore<TestPools>,
    pub ticker: QueueTicker,
}

#[bon::bon]
impl DiskQueue {
    /// Opens the queue with its cache under `cache`.
    ///
    /// # Panics
    ///
    /// Panics if the product offline Host cannot be created.
    #[builder(finish_fn = open)]
    pub async fn new(
        #[builder(start_fn)] cache: &Path,
        #[builder(default)] pacing: RenderPacing,
        crossfade_seconds: Option<f32>,
        max_concurrent_downloads: Option<usize>,
        max_concurrent_loads: Option<NonZeroUsize>,
        segment_reservation: Option<u64>,
        #[builder(default)] block_on_underrun: bool,
        #[builder(default)] net: NetOptions,
    ) -> Self {
        /// Cadence the ticker drives `QueueControl::tick` at, like the app update loop.
        const TICK_INTERVAL: Duration = Duration::from_millis(50);

        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Disk {
                root: cache.to_path_buf(),
            })
            .maybe_segment_reservation(segment_reservation)
            .build();
        let pools = pools();
        let session = HostConfig::offline(pools.clone()).build();
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(
                PlayWorkerConfig::builder(pools.clone()).build(),
            ))
            .block_on_underrun(block_on_underrun)
            .build();
        let crossfade_settings =
            crossfade_seconds.map_or_else(Default::default, |duration| CrossfadeSettings {
                duration: Seconds(duration),
                ..CrossfadeSettings::default()
            });
        let downloader = Downloader::new({
            let config = DownloaderConfig::for_client(
                crate::test_server::TestServerHelper::shared_client(net, CancelToken::never()),
            )
            .maybe_max_concurrent(max_concurrent_downloads);
            #[cfg(not(target_arch = "wasm32"))]
            let config = config.runtime(kithara::platform::tokio::runtime::Handle::current());
            config.build()
        });
        let facade = Queue::new(
            QueueConfig::builder()
                .prep(prep)
                .store(store.clone())
                .downloader(downloader.clone())
                .maybe_max_concurrent_loads(max_concurrent_loads)
                .settings(
                    QueueSettings::builder()
                        .crossfade(crossfade_settings)
                        .build(),
                )
                .build(),
        );
        let queue = match pacing {
            RenderPacing::Fixed => OfflineQueue::paced(session, facade, RENDER_PACE).await,
            RenderPacing::AudioClock => {
                let pace = audio_clock_pace(&session);
                OfflineQueue::paced(session, facade, pace).await
            }
            RenderPacing::Unpaced => OfflineQueue::new(session, facade).await,
        }
        .unwrap_or_else(|error| panic!("create product offline queue: {error}"));
        let ticker = QueueTicker::spawn(queue.control(), TICK_INTERVAL);
        Self {
            queue,
            downloader,
            store,
            ticker,
        }
    }
}
