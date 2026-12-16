#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    response::Response,
    routing::get,
};
use kithara_abr::AbrMode;
use kithara_assets::{
    AssetLayoutRegistry, AssetResource, AssetResourceState, AssetSource, AssetStore, FlushHub,
    FlushPolicy, StorageBackend,
};
use kithara_audio::{AudioReader, ChunkOutcome};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_events::EventBus;
use kithara_file::File;
use kithara_hls::Hls;
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::{
    CancelScope,
    time::{Duration, WallInstant, sleep, timeout},
    tokio::runtime::Handle,
};
use kithara_play::{
    OfflineDownloadManager, OfflineDownloadStatus, OfflinePinKey, OfflinePinRequest, Resource,
    ResourceConfig, ResourceSrc,
    policy::{QueryIdentityLayout, QueryIdentityRule},
};
use kithara_test_fixtures::assets;
use kithara_test_utils::{
    TestHttpServer,
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_worker::Wake;
use url::Url;

struct Gate {
    hits: std::sync::Mutex<Vec<(String, u64)>>,
    block_tail: AtomicBool,
    fail_suffix: std::sync::Mutex<String>,
    short_suffix: std::sync::Mutex<String>,
    refuse: AtomicBool,
    delay: AtomicBool,
}

fn downloader() -> Downloader {
    let cancel = CancelScope::new(None).token();
    let config =
        DownloaderConfig::for_client(HttpClient::new(NetOptions::default(), pools(), cancel));
    let config = config.runtime(Handle::current());
    Downloader::new(config.build())
}

fn manager(store: AssetStore<TestPools>) -> OfflineDownloadManager<TestPools> {
    OfflineDownloadManager::new(
        store,
        downloader(),
        EventBus::new(32),
        &CancelScope::new(None).token(),
    )
}

fn disk_store(root: &std::path::Path, layouts: AssetLayoutRegistry) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk {
            root: root.to_path_buf(),
        })
        .layouts(layouts)
        .build()
}

fn slow_disk_store(root: &std::path::Path, layouts: AssetLayoutRegistry) -> AssetStore<TestPools> {
    let hub = FlushHub::new(
        CancelScope::new(None).token(),
        FlushPolicy {
            debounce: Duration::from_secs(3_600),
            force_every_n_ops: NonZeroUsize::MAX,
        },
    );
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk {
            root: root.to_path_buf(),
        })
        .layouts(layouts)
        .flush_hub(hub)
        .build()
}

fn files_router(files: HashMap<String, Vec<u8>>, gate: Arc<Gate>) -> Router {
    let files = Arc::new(files);
    Router::new().route(
        "/{*path}",
        get(move |request: Request| {
            let files = Arc::clone(&files);
            let gate = Arc::clone(&gate);
            async move { respond(request, files, gate).await }
        }),
    )
}

async fn respond(
    request: Request,
    files: Arc<HashMap<String, Vec<u8>>>,
    gate: Arc<Gate>,
) -> Response {
    if gate.refuse.load(Ordering::Relaxed) {
        gate.hits
            .lock()
            .expect("hit log")
            .push((request.uri().path().to_string(), 0));
        return StatusCode::SERVICE_UNAVAILABLE.into_response_empty();
    }
    let path = request.uri().path().to_string();
    let header = request
        .headers()
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let Some(bytes) = files.get(&path).cloned() else {
        return StatusCode::NOT_FOUND.into_response_empty();
    };
    let (start, end) = byte_range(header.as_deref(), bytes.len());
    gate.hits
        .lock()
        .expect("hit log")
        .push((path.clone(), start as u64));
    let fail_suffix = gate.fail_suffix.lock().expect("fail suffix").clone();
    if !fail_suffix.is_empty() && path.ends_with(&fail_suffix) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response_empty();
    }
    let short_suffix = gate.short_suffix.lock().expect("short suffix").clone();
    if !short_suffix.is_empty() && path.ends_with(&short_suffix) {
        return short_partial(&bytes);
    }
    if gate.block_tail.load(Ordering::Relaxed) && start > 0 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response_empty();
    }
    if gate.delay.load(Ordering::Relaxed) {
        sleep(Duration::from_secs(30)).await;
    }
    let body = bytes[start..=end].to_vec();
    let len = bytes.len();
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header("content-range", format!("bytes {start}-{end}/{len}"))
        .header("content-length", body.len())
        .body(Body::from(body))
        .expect("range response")
}

fn short_partial(bytes: &[u8]) -> Response {
    let end = 127.min(bytes.len().saturating_sub(1));
    let body = bytes[..=end].to_vec();
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header("content-range", format!("bytes 0-{end}/{}", bytes.len()))
        .header("content-length", body.len())
        .body(Body::from(body))
        .expect("short range response")
}

fn byte_range(header: Option<&str>, len: usize) -> (usize, usize) {
    let last = len.saturating_sub(1);
    let Some(header) = header else {
        return (0, last);
    };
    let spec = header.trim().trim_start_matches("bytes=");
    let Some((start, end)) = spec.split_once('-') else {
        return (0, last);
    };
    let start = start.parse().unwrap_or(0).min(last);
    let end = if end.is_empty() {
        last
    } else {
        end.parse().unwrap_or(last).min(last)
    };
    (start, end.max(start))
}

trait EmptyResponse {
    fn into_response_empty(self) -> Response;
}

impl EmptyResponse for StatusCode {
    fn into_response_empty(self) -> Response {
        Response::builder()
            .status(self)
            .body(Body::empty())
            .expect("empty response")
    }
}

fn starts_at(gate: &Gate, path: &str, start: u64) -> usize {
    gate.hits
        .lock()
        .expect("hit log")
        .iter()
        .filter(|(hit, at)| hit == path && *at == start)
        .count()
}

async fn until_status(
    manager: &OfflineDownloadManager<TestPools>,
    key: &OfflinePinKey,
    mut pred: impl FnMut(&OfflineDownloadStatus) -> bool,
) -> OfflineDownloadStatus {
    let deadline = WallInstant::now() + Duration::from_secs(20);
    loop {
        let status = manager.status(key);
        if pred(&status) {
            return status;
        }
        assert!(
            WallInstant::now() < deadline,
            "offline status stalled at {status:?}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

fn request(source: Url) -> OfflinePinRequest {
    OfflinePinRequest {
        source,
        variant: None,
    }
}

#[kithara::test(tokio, native, timeout(Long))]
async fn pin_then_unpin_does_not_restore_the_row() {
    let wav = assets::fixed_constant_wav_cd_half_4096().bytes().to_vec();
    let gate = Arc::new(Gate {
        hits: std::sync::Mutex::new(Vec::new()),
        block_tail: AtomicBool::new(false),
        fail_suffix: std::sync::Mutex::new(String::new()),
        short_suffix: std::sync::Mutex::new(String::new()),
        refuse: AtomicBool::new(false),
        delay: AtomicBool::new(true),
    });
    let mut files = HashMap::new();
    files.insert("/slow.wav".to_string(), wav);
    let server = TestHttpServer::new(files_router(files, Arc::clone(&gate))).await;
    let dir = kithara_test_utils::TestTempDir::new();
    let store = disk_store(dir.path(), AssetLayoutRegistry::default());
    let manager = manager(store);
    let key = manager
        .pin(request(server.url("/slow.wav")))
        .expect("pin admits the row");
    assert!(matches!(
        manager.status(&key),
        OfflineDownloadStatus::Downloading { .. }
    ));
    timeout(Duration::from_secs(3), async {
        while gate.hits.lock().expect("hit log").is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the network transfer starts before cancellation");

    let cloned = manager.clone();
    timeout(Duration::from_secs(3), cloned.unpin(&key))
        .await
        .expect("unpin returns before the delayed body")
        .expect("unpin");
    assert!(matches!(
        manager.status(&key),
        OfflineDownloadStatus::NotPinned
    ));
    assert!(manager.list().is_empty(), "worker reinserted the pin");
    assert!(matches!(
        manager.status(&key),
        OfflineDownloadStatus::NotPinned
    ));
}

#[kithara::test(tokio, native, timeout(Heavy))]
async fn progressive_resume_fetches_only_the_missing_range() {
    let wav = assets::fixed_constant_wav_cd_half_4096().bytes().to_vec();
    let gate = Arc::new(Gate {
        hits: std::sync::Mutex::new(Vec::new()),
        block_tail: AtomicBool::new(true),
        fail_suffix: std::sync::Mutex::new(String::new()),
        short_suffix: std::sync::Mutex::new(String::new()),
        refuse: AtomicBool::new(false),
        delay: AtomicBool::new(false),
    });
    let mut files = HashMap::new();
    files.insert("/audio.wav".to_string(), wav);
    let server = TestHttpServer::new(files_router(files, Arc::clone(&gate))).await;
    let dir = kithara_test_utils::TestTempDir::new();
    let store = disk_store(dir.path(), AssetLayoutRegistry::default());
    let manager = manager(store);
    let source = server.url("/audio.wav");
    let key = manager.pin(request(source.clone())).expect("pin");
    until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::Failed { .. })
    })
    .await;
    assert_eq!(starts_at(&gate, "/audio.wav", 0), 1);
    gate.block_tail.store(false, Ordering::Relaxed);
    manager.pin(request(source)).expect("resume");
    until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::AvailableOffline)
    })
    .await;
    assert_eq!(starts_at(&gate, "/audio.wav", 0), 1);
}

#[kithara::test(tokio, native, timeout(Heavy))]
async fn hls_resume_skips_a_committed_segment() {
    let wav = assets::fixed_constant_wav_cd_half_1024().bytes().to_vec();
    let middle = 44 + (wav.len() - 44) / 2;
    let gate = Arc::new(Gate {
        hits: std::sync::Mutex::new(Vec::new()),
        block_tail: AtomicBool::new(false),
        fail_suffix: std::sync::Mutex::new("seg1.wav".to_string()),
        short_suffix: std::sync::Mutex::new(String::new()),
        refuse: AtomicBool::new(false),
        delay: AtomicBool::new(false),
    });
    let mut files = HashMap::new();
    files.insert(
        "/master.m3u8".to_string(),
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n".to_vec(),
    );
    files.insert(
        "/media.m3u8".to_string(),
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.wav\"\n#EXTINF:0.012,\nseg0.wav\n#EXTINF:0.012,\nseg1.wav\n#EXT-X-ENDLIST\n".to_vec(),
    );
    files.insert("/init.wav".to_string(), wav[..44].to_vec());
    files.insert("/seg0.wav".to_string(), wav[44..middle].to_vec());
    files.insert("/seg1.wav".to_string(), wav[middle..].to_vec());
    let server = TestHttpServer::new(files_router(files, Arc::clone(&gate))).await;
    let dir = kithara_test_utils::TestTempDir::new();
    let layouts = AssetLayoutRegistry::default().with::<Hls<TestPools>>(Arc::new(
        QueryIdentityLayout::new([QueryIdentityRule::new(["*"], ["track_id"])]),
    ));
    let store = disk_store(dir.path(), layouts.clone());
    let manager = manager(store);
    let source = server.url("/master.m3u8");
    let key = manager.pin(request(source.clone())).expect("pin");
    until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::Failed { .. })
    })
    .await;
    assert_eq!(starts_at(&gate, "/seg0.wav", 0), 1);
    manager.shutdown().await;
    drop(manager);
    let manager = self::manager(disk_store(dir.path(), layouts.clone()));
    *gate.fail_suffix.lock().expect("fail suffix") = String::new();
    manager.pin(request(source.clone())).expect("resume");
    until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::AvailableOffline)
    })
    .await;
    assert_eq!(starts_at(&gate, "/seg0.wav", 0), 1);
    let hits = gate.hits.lock().expect("hit log").len();
    gate.refuse.store(true, Ordering::Relaxed);
    manager.shutdown().await;
    drop(manager);
    assert_eq!(
        pull_frames(
            source,
            disk_store(dir.path(), layouts),
            downloader(),
            AbrMode::default(),
        )
        .await,
        1_024,
    );
    assert_eq!(gate.hits.lock().expect("hit log").len(), hits);
}

#[kithara::test(tokio, native, timeout(Heavy))]
#[case::reopen(false)]
#[case::remove_and_repin(true)]
async fn hls_pin_caches_every_variant_playlist_but_only_selected_media(#[case] remove: bool) {
    let wav = assets::fixed_constant_wav_cd_half_1024().bytes().to_vec();
    let middle = 44 + (wav.len() - 44) / 2;
    let gate = Arc::new(Gate {
        hits: std::sync::Mutex::new(Vec::new()),
        block_tail: AtomicBool::new(false),
        fail_suffix: std::sync::Mutex::new(String::new()),
        short_suffix: std::sync::Mutex::new(String::new()),
        refuse: AtomicBool::new(false),
        delay: AtomicBool::new(false),
    });
    let mut files = HashMap::new();
    files.insert(
        "/master.m3u8".to_string(),
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=64000\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nhigh.m3u8\n".to_vec(),
    );
    for rendition in ["low", "high"] {
        files.insert(
            format!("/{rendition}.m3u8"),
            format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"{rendition}-init.wav\"\n#EXTINF:0.012,\n{rendition}-seg0.wav\n#EXTINF:0.012,\n{rendition}-seg1.wav\n#EXT-X-ENDLIST\n").into_bytes(),
        );
        files.insert(format!("/{rendition}-init.wav"), wav[..44].to_vec());
        files.insert(format!("/{rendition}-seg0.wav"), wav[44..middle].to_vec());
        files.insert(format!("/{rendition}-seg1.wav"), wav[middle..].to_vec());
    }
    let server = TestHttpServer::new(files_router(files, Arc::clone(&gate))).await;
    let dir = kithara_test_utils::TestTempDir::new();
    let layouts = AssetLayoutRegistry::default();
    let store = disk_store(dir.path(), layouts.clone());
    let manager = manager(store.clone());
    let source = server.url("/master.m3u8");
    let key = manager
        .pin(OfflinePinRequest {
            source: source.clone(),
            variant: Some("high.m3u8".to_string()),
        })
        .expect("pin");
    until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::AvailableOffline)
    })
    .await;
    assert_eq!(
        starts_at(&gate, "/low.m3u8", 0),
        1,
        "the unselected media playlist is cached"
    );
    for path in ["/high-init.wav", "/high-seg0.wav", "/high-seg1.wav"] {
        assert_eq!(starts_at(&gate, path, 0), 1, "{path} was not downloaded");
    }
    assert!(
        gate.hits
            .lock()
            .expect("hit log")
            .iter()
            .all(|(path, _)| !path.starts_with("/low-")),
        "the unselected rendition's media was requested"
    );
    if remove {
        let scope = store
            .scope::<Hls<TestPools>>(&AssetSource::Remote {
                url: source.clone(),
                discriminator: None,
            })
            .expect("HLS scope");
        let missing = scope
            .key(&AssetResource::Url(server.url("/high-seg0.wav")))
            .expect("segment key");
        store
            .remove_resource(&missing)
            .expect("remove required segment");
        assert!(matches!(
            manager.status(&key),
            OfflineDownloadStatus::Failed { .. }
        ));
        assert!(!matches!(
            store.resource_state(&missing).unwrap(),
            AssetResourceState::Committed { .. }
        ));
        assert_eq!(
            manager
                .pin(OfflinePinRequest {
                    source: source.clone(),
                    variant: Some("high.m3u8".to_owned()),
                })
                .expect("repin"),
            key
        );
        until_status(&manager, &key, |status| {
            matches!(status, OfflineDownloadStatus::AvailableOffline)
        })
        .await;
        assert_eq!(starts_at(&gate, "/high-seg0.wav", 0), 2);
        assert_eq!(starts_at(&gate, "/high-seg1.wav", 0), 1);
        assert_eq!(starts_at(&gate, "/high-init.wav", 0), 1);
        drop(scope);
    }
    let hits = gate.hits.lock().expect("hit log").len();
    gate.refuse.store(true, Ordering::Relaxed);
    manager.shutdown().await;
    drop(manager);
    drop(store);
    let frames = pull_frames(
        source,
        disk_store(dir.path(), layouts),
        downloader(),
        AbrMode::manual(1),
    )
    .await;
    assert_eq!(frames, 1_024);
    assert_eq!(
        gate.hits.lock().expect("hit log").len(),
        hits,
        "offline playback issued a network request"
    );
}

#[kithara::test(tokio, native, timeout(Long))]
async fn refreshed_query_token_decodes_offline_with_the_network_refusing() {
    let wav = assets::fixed_constant_wav_cd_half_4096().bytes().to_vec();
    let gate = Arc::new(Gate {
        hits: std::sync::Mutex::new(Vec::new()),
        block_tail: AtomicBool::new(false),
        fail_suffix: std::sync::Mutex::new(String::new()),
        short_suffix: std::sync::Mutex::new(String::new()),
        refuse: AtomicBool::new(false),
        delay: AtomicBool::new(false),
    });
    let mut files = HashMap::new();
    files.insert("/track.wav".to_string(), wav);
    let server = TestHttpServer::new(files_router(files, Arc::clone(&gate))).await;
    let layout = QueryIdentityLayout::new([QueryIdentityRule::new(["*"], ["track_id"])]);
    let layouts = AssetLayoutRegistry::default().with::<File<TestPools>>(Arc::new(layout));
    let dir = kithara_test_utils::TestTempDir::new();
    let root = dir.path().to_path_buf();
    let store = slow_disk_store(&root, layouts.clone());
    let manager = manager(store.clone());
    let pinned = server.url("/track.wav?track_id=song&token=one");
    let key = manager.pin(request(pinned)).expect("pin");
    until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::AvailableOffline)
    })
    .await;
    let snapshot = kithara_test_utils::TestTempDir::new();
    copy_store_snapshot(&root, snapshot.path());
    let refreshed = server.url("/track.wav?track_id=song&token=two");
    let hits = gate.hits.lock().expect("hit log").len();
    let again = manager.pin(request(refreshed.clone())).expect("same pin");
    assert_eq!(again, key);
    assert_eq!(gate.hits.lock().expect("hit log").len(), hits);
    gate.refuse.store(true, Ordering::Relaxed);
    manager.shutdown().await;
    drop(manager);
    drop(store);
    let reopened = disk_store(snapshot.path(), layouts);
    let frames = pull_frames(refreshed, reopened, downloader(), AbrMode::default()).await;
    assert_eq!(frames, 4_096);
    assert_eq!(
        gate.hits.lock().expect("hit log").len(),
        hits,
        "offline playback issued a network request"
    );
}

/// Capture only what completion has published, before shutdown or Drop can flush.
fn copy_store_snapshot(root: &std::path::Path, snapshot: &std::path::Path) {
    std::fs::create_dir_all(snapshot).expect("snapshot directory");
    for entry in std::fs::read_dir(root).expect("store directory") {
        let entry = entry.expect("store entry");
        let target = snapshot.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_store_snapshot(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("persisted snapshot file");
        }
    }
}

#[kithara::test(tokio, native, timeout(Long))]
async fn hls_short_partial_fails_without_committing_the_segment() {
    let wav = assets::fixed_constant_wav_cd_half_1024().bytes().to_vec();
    let middle = 44 + (wav.len() - 44) / 2;
    let segment = wav[44..middle].to_vec();
    assert!(
        segment.len() > 128,
        "the fixture segment must be longer than the short interval"
    );
    let gate = Arc::new(Gate {
        hits: std::sync::Mutex::new(Vec::new()),
        block_tail: AtomicBool::new(false),
        fail_suffix: std::sync::Mutex::new(String::new()),
        short_suffix: std::sync::Mutex::new("seg0.wav".to_string()),
        refuse: AtomicBool::new(false),
        delay: AtomicBool::new(false),
    });
    let mut files = HashMap::new();
    files.insert(
        "/master.m3u8".to_string(),
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n".to_vec(),
    );
    files.insert(
        "/media.m3u8".to_string(),
        b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.wav\"\n#EXTINF:0.012,\nseg0.wav\n#EXTINF:0.012,\nseg1.wav\n#EXT-X-ENDLIST\n".to_vec(),
    );
    files.insert("/init.wav".to_string(), wav[..44].to_vec());
    files.insert("/seg0.wav".to_string(), segment);
    files.insert("/seg1.wav".to_string(), wav[middle..].to_vec());
    let server = TestHttpServer::new(files_router(files, Arc::clone(&gate))).await;
    let dir = kithara_test_utils::TestTempDir::new();
    let store = disk_store(dir.path(), AssetLayoutRegistry::default());
    let manager = manager(store.clone());
    let source = server.url("/master.m3u8");
    let key = manager.pin(request(source.clone())).expect("pin");
    let status = until_status(&manager, &key, |status| {
        matches!(status, OfflineDownloadStatus::Failed { .. })
    })
    .await;
    assert!(matches!(status, OfflineDownloadStatus::Failed { .. }));
    assert!(matches!(
        hls_state(&store, &source, &source),
        AssetResourceState::Committed { .. }
    ));
    assert!(!matches!(
        hls_state(&store, &source, &server.url("/seg0.wav")),
        AssetResourceState::Committed { .. }
    ));
}

fn hls_state(store: &AssetStore<TestPools>, master: &Url, object: &Url) -> AssetResourceState {
    let source = AssetSource::Remote {
        url: master.clone(),
        discriminator: None,
    };
    let scope = store.scope::<Hls<TestPools>>(&source).expect("hls scope");
    let key = scope
        .key(&AssetResource::Url(object.clone()))
        .expect("object key");
    store.resource_state(&key).expect("object state")
}

async fn pull_frames(
    url: Url,
    store: AssetStore<TestPools>,
    downloader: Downloader,
    mode: AbrMode,
) -> usize {
    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(ResourceSrc::Url(url))
        .initial_abr_mode(mode)
        .store(store)
        .downloader(downloader)
        .events(EventBus::new(16))
        .build();
    let wake = Wake::default();
    let resource = {
        let _io = kithara_platform::flash::real_io();
        Resource::open(config, wake.clone(), pools())
            .await
            .expect("offline reader opens")
    };
    let mut reader: Box<dyn AudioReader> = resource.into();
    let mut frames = 0;
    loop {
        match reader.next_chunk().expect("decoded chunk") {
            ChunkOutcome::Chunk(chunk) => {
                assert!(
                    chunk
                        .as_ref()
                        .samples
                        .iter()
                        .all(|sample| (*sample - 0.5).abs() < 1.0e-3)
                );
                frames += chunk.frames();
            }
            ChunkOutcome::Pending { .. } => {
                let _io = kithara_platform::flash::real_io();
                let wake = wake.clone();
                drop(
                    kithara_platform::tokio::task::spawn_blocking(move || {
                        kithara_worker::mock::wait_wake(&wake, Duration::from_secs(2))
                    })
                    .await,
                );
            }
            ChunkOutcome::Eof { .. } => return frames,
        }
    }
}
