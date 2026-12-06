use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Router, routing::get};
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::AudioDecoderConfig,
    bufpool::PoolRegion,
    decode::{DecoderBackend, GaplessMode},
    download::{Downloader, DownloaderConfig},
    net::{HttpClient, NetOptions},
    platform::{CancelToken, sync::Arc},
    play::{ResourceConfig, ResourceSrc},
    stream::ContainerFormat,
};
use kithara_test_fixtures::assets::{signal_aac_saw_1s, signal_mpegts_aac_saw_1s};
use kithara_test_utils::TestHttpServer;
use url::Url;

use super::encoded;
use crate::bufpool_ext::TestPools;

/// A controlled sliding AAC window whose media URLs always advance.
pub struct LiveRadio {
    pub(super) server: TestHttpServer,
    pub(super) first: Arc<AtomicUsize>,
    pub(super) served: Arc<AtomicUsize>,
    pub(super) encoded: Option<encoded::EncodedRadio>,
}

impl LiveRadio {
    pub async fn new(fixed_sequence: bool, container: ContainerFormat) -> Self {
        let ext = match container {
            ContainerFormat::Adts => "aac",
            ContainerFormat::MpegTs => "ts",
            other => panic!("unsupported live fixture container: {other:?}"),
        };
        let first = Arc::new(AtomicUsize::new(0));
        let served = Arc::new(AtomicUsize::new(0));
        let handler_first = Arc::clone(&first);
        let handler_served = Arc::clone(&served);
        let mut app = Router::new()
            .route("/master.m3u8", get(|| async {
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nradio.m3u8\n"
            }))
            .route("/radio.m3u8", get(move || {
                let first = Arc::clone(&handler_first);
                let served = Arc::clone(&handler_served);
                async move {
                    let first = first.load(Ordering::Acquire);
                    let sequence = if fixed_sequence { 0 } else { first };
                    let body = format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n#EXTINF:1.0,\ns{first}.{ext}\n#EXTINF:1.0,\ns{}.{ext}\n", first + 1);
                    served.store(first, Ordering::Release);
                    body
                }
            }));
        for index in 0..32 {
            let body = match container {
                ContainerFormat::Adts => {
                    let mut body = b"ID3\x03\0\0\0\0\0\x07\xff\xf1\x50\x80\0\x1f\xfc".to_vec();
                    body.extend_from_slice(signal_aac_saw_1s().bytes());
                    body
                }
                ContainerFormat::MpegTs => signal_mpegts_aac_saw_1s().bytes().to_vec(),
                other => panic!("unsupported live fixture container: {other:?}"),
            };
            app = app.route(
                &format!("/s{index}.{ext}"),
                get(move || {
                    let body = body.clone();
                    async move { body }
                }),
            );
        }
        Self {
            server: TestHttpServer::new(app).await,
            first,
            served,
            encoded: None,
        }
    }

    pub fn resource_config(
        &self,
        backend: DecoderBackend,
        pools: PoolRegion<TestPools>,
    ) -> ResourceConfig<TestPools> {
        let downloader = Downloader::new(
            DownloaderConfig::for_client(HttpClient::new(
                NetOptions::default(),
                pools.clone(),
                CancelToken::never(),
            ))
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
        );
        ResourceConfig::for_src(ResourceSrc::Url(self.url()))
            .store(
                AssetStore::builder(pools)
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .downloader(downloader)
            .decoder(
                AudioDecoderConfig::builder()
                    .backend(backend)
                    .gapless_mode(GaplessMode::Disabled)
                    .build(),
            )
            .build()
    }

    pub fn url(&self) -> Url {
        self.server.url("/master.m3u8")
    }

    pub fn advance(&self, first: usize) {
        self.first.store(first, Ordering::Release);
    }

    pub fn served_window(&self) -> usize {
        self.served.load(Ordering::Acquire)
    }
}
