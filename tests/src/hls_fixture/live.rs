use axum::{Router, extract::Path, http::StatusCode, routing::get};
use bytes::Bytes;
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::AudioDecoderConfig,
    bufpool::PoolRegion,
    decode::{DecoderBackend, GaplessMode},
    download::{Downloader, DownloaderConfig},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
    },
    play::{ResourceConfig, ResourceSrc},
    stream::{AudioCodec, ContainerFormat},
};
use kithara_test_fixtures::assets::{
    radio_adts_lc, radio_mpegts_he, radio_mpegts_hev2, radio_mpegts_lc,
};
use kithara_test_utils::TestHttpServer;
use url::Url;

use crate::bufpool_ext::TestPools;

#[derive(Default)]
struct RadioState {
    first: usize,
    served: usize,
    session: usize,
    masters: usize,
    segments: usize,
    stale: usize,
    finished: bool,
}

/// A pre-encoded sliding window with expiring session-scoped media URLs.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct LiveRadio {
    server: TestHttpServer,
    state: Arc<Mutex<RadioState>>,
    #[field(get(name = segment_bytes))]
    body: Bytes,
}

impl LiveRadio {
    pub async fn with_codec(
        fixed_sequence: bool,
        codec: AudioCodec,
        container: ContainerFormat,
    ) -> Self {
        let body = match (codec, container) {
            (AudioCodec::AacLc, ContainerFormat::Adts) => radio_adts_lc().bytes().to_vec(),
            (AudioCodec::AacLc, ContainerFormat::MpegTs) => radio_mpegts_lc().bytes().to_vec(),
            (AudioCodec::AacHe, ContainerFormat::MpegTs) => radio_mpegts_he().bytes().to_vec(),
            (AudioCodec::AacHeV2, ContainerFormat::MpegTs) => radio_mpegts_hev2().bytes().to_vec(),
            profile => panic!("unsupported live fixture profile: {profile:?}"),
        };
        let body = Bytes::from(body);
        let ext = if container == ContainerFormat::MpegTs {
            "ts"
        } else {
            "aac"
        };
        let (codec_id, bandwidth) = match codec {
            AudioCodec::AacLc => ("mp4a.40.2", 128_000),
            AudioCodec::AacHe => ("mp4a.40.5", 64_000),
            AudioCodec::AacHeV2 => ("mp4a.40.29", 32_000),
            other => panic!("unsupported radio codec: {other:?}"),
        };
        let state = Arc::new(Mutex::new(RadioState::default()));
        let master_state = Arc::clone(&state);
        let media_state = Arc::clone(&state);
        let segment_state = Arc::clone(&state);
        let segment = body.clone();
        let app = Router::new()
            .route("/master.m3u8", get(move || {
                let state = Arc::clone(&master_state);
                async move {
                    let session = {
                        let mut state = state.lock();
                        state.masters += 1;
                        state.session
                    };
                    format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},CODECS=\"{codec_id}\"\nv/{session}/radio.m3u8\n")
                }
            }))
            .route("/v/{session}/radio.m3u8", get(move |Path(session): Path<usize>| {
                let state = Arc::clone(&media_state);
                async move {
                    let mut state = state.lock();
                    if session != state.session {
                        state.stale += 1;
                        return (StatusCode::GONE, "expired radio session".to_owned());
                    }
                    let first = state.first;
                    let finished = state.finished;
                    state.served = first;
                    drop(state);
                    let sequence = if fixed_sequence { 0 } else { first };
                    let mut body = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n#EXT-X-DISCONTINUITY-SEQUENCE:{}\n", first);
                    for index in first..first + 3 {
                        body.push_str(&format!("#EXT-X-DISCONTINUITY\n#EXTINF:1.0,\n../../seg/{index}.{ext}\n"));
                    }
                    if finished { body.push_str("#EXT-X-ENDLIST\n"); }
                    (StatusCode::OK, body)
                }
            }))
            .route("/seg/{name}", get(move |Path(name): Path<String>| {
                let state = Arc::clone(&segment_state);
                let body = segment.clone();
                async move {
                    let mut state = state.lock();
                    let index = name.split_once('.').and_then(|(index, _)| index.parse::<usize>().ok());
                    if index.is_some_and(|index| (state.first.saturating_sub(2)..state.first + 3).contains(&index)) {
                        state.segments += 1;
                        drop(state);
                        (StatusCode::OK, body)
                    } else {
                        (StatusCode::NOT_FOUND, Bytes::new())
                    }
                }
            }));
        Self {
            server: TestHttpServer::new(app).await,
            state,
            body,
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
        self.state.lock().first = first;
    }

    delegate::delegate! {
        to self.state {
            #[expr($.served)]
            #[call(lock)]
            pub fn served_window(&self) -> usize;
            #[expr($.masters)]
            #[call(lock)]
            pub fn master_requests(&self) -> usize;
            #[expr($.segments)]
            #[call(lock)]
            pub fn segment_requests(&self) -> usize;
            #[expr($.stale)]
            #[call(lock)]
            pub fn stale_requests(&self) -> usize;
        }
    }

    pub fn rotate_session(&self) {
        self.state.lock().session += 1;
    }

    pub fn finish(&self) {
        self.state.lock().finished = true;
    }
}
