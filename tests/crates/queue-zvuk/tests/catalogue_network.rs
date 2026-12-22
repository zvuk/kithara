use std::slice;

use ::kithara::{
    host::HostConfig,
    net::HttpClient,
    platform::{
        CancelToken,
        time::{Duration, Instant, sleep},
        tokio::{runtime::Handle, task},
    },
    play::ResourcePrep,
    queue::{Queue, QueueConfig, TrackStatus},
    ui::{ids::SourceUri, text::parse_text},
};
use keyring_core::mock::Store;
use kithara_app::{catalog::Catalog, config::AppConfig, document::Config, pools, secret};
use kithara_app_library::{Context, Environment, PageStatus, Playable, Registration, Secrets};
use kithara_app_zvuk::Source;
use kithara_integration_tests::{kithara, offline::OfflineQueue};
use kithara_test_utils::{TestTempDir, wait_until};
use url::Url;

/// Wall allowance for one live source to reach audible playback.
///
/// A transient Zvuk CDN or keyserver stall can take the 30 s inactivity
/// timeout plus one retry. The allowance stays inside the 600 s
/// `timeout(Network)` budget for every track this file plays.
const AUDIBLE_DEADLINE: Duration = Duration::from_secs(60);

async fn audible(queue: &OfflineQueue<pools::AppPools>, expected: &str) {
    let deadline = Instant::now() + AUDIBLE_DEADLINE;
    loop {
        let pcm = queue.render(1024).await;
        if queue.control().current().is_some_and(|track| {
            track.url.as_deref() == Some(expected)
                && track.status == TrackStatus::Consumed
                && !track.source_changing
        }) && pcm.iter().any(|sample| sample.abs() > 0.001)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "resolved catalogue source produced no audio for {expected}: {:?}",
            queue.control().current()
        );
        sleep(Duration::from_millis(5)).await;
    }
}

async fn app_queue(config: &AppConfig) -> OfflineQueue<pools::AppPools> {
    OfflineQueue::new(
        HostConfig::offline(config.worker.pools().clone()).build(),
        Queue::new(
            QueueConfig::builder()
                .prep(
                    ResourcePrep::builder()
                        .worker(config.worker.clone())
                        .build(),
                )
                .store(config.store.clone())
                .downloader(config.downloader.clone())
                .build(),
        ),
    )
    .await
    .expect("app queue starts")
}

fn register(document: &Config, net: HttpClient, shutdown: &CancelToken) -> Registration {
    let secrets = Secrets::new(Store::new());
    let token =
        secret("KITHARA_DRM_PROD_AUTH_TOKEN").expect("network lane requires an account token");
    secrets.set("zvuk", &token).expect("store account token");
    let environment = Environment::new(Handle::current(), net, secrets);
    let entry = document.sources()["zvuk"].clone();
    (Source::FACTORY.register)(&environment, Context::new(shutdown.child(), entry))
        .expect("the real source registers")
}

#[kithara::test(native, tokio, timeout(Network), tracing("off"))]
async fn playlist_resolution_plays_drm2_and_streamhq_through_the_app_catalogue() {
    let cache = TestTempDir::new();
    let overlay = cache.path().join("app.yaml");
    std::fs::write(&overlay, "assets_store:\n  backend:\n    kind: memory\n").unwrap();
    let document = Config::load(Some(&overlay), None).expect("the app document loads");
    let shutdown = CancelToken::root();
    let pools = pools::build(&pools::PoolsSection::default()).expect("app pools");
    let net = AppConfig::client(&document, &pools, &shutdown, false);
    let registered = register(&document, net.clone(), &shutdown);
    let grant = registered.granted().expect("source key access").clone();
    let config = AppConfig::assemble()
        .document(&document)
        .pools(pools)
        .net(net)
        .grants(slice::from_ref(&grant))
        .shutdown(shutdown.clone())
        .runtime(Handle::current())
        .call()
        .expect("production app configuration");
    wait_until(Duration::from_secs(2), "account restoration", || {
        grant.token().is_some()
    })
    .await
    .expect("account publishes token");
    let words = registered.page().texts[0];
    let text = parse_text(words.text, &SourceUri(words.path.to_owned())).unwrap();
    let mut source = registered.build(&text).expect("real source mounts");
    source.select("playlist:15962619");
    wait_until(
        Duration::from_secs(15),
        "playlist stream enrichment",
        || {
            source.tick();
            source.status() == PageStatus::Ready
        },
    )
    .await
    .expect("playlist resolves");
    let tracks: Vec<_> = source
        .rows(None)
        .iter()
        .filter_map(|row| {
            row.drag()
                .map(|record| Playable::try_from(record.clone()).expect("validated drag record"))
        })
        .take(2)
        .collect();
    assert_eq!(tracks.len(), 2, "playlist supplies two playable tracks");
    let queue = app_queue(&config).await;
    let mut catalog = Catalog::default();
    for track in tracks {
        let adaptive = track
            .choices
            .iter()
            .find(|choice| choice.adaptive)
            .expect("AUTO");
        assert!(adaptive.source.path().contains("/drm2/"));
        let high = track
            .choices
            .iter()
            .position(|choice| choice.label == "MP3 High")
            .expect("streamhq choice");
        assert!(track.choices[high].source.path().contains("streamhq"));
        let automatic = adaptive.source.to_string();
        let progressive = track.choices[high].source.to_string();
        let initial = track.source.clone();
        let control = queue.control();
        let app = config.clone();
        let (next, loaded) = task::spawn_sync(move || {
            let result = catalog.load_onto_resolved(&control, &track, None, &app);
            (catalog, result)
        })
        .await
        .expect("catalogue load task");
        catalog = next;
        assert!(loaded.is_ok(), "catalogue accepts the playlist track");
        audible(&queue, &initial).await;
        let id = queue.control().current().expect("current track").id;
        for quality in [Some(high), None] {
            let expected = if quality.is_some() {
                &progressive
            } else {
                &automatic
            };
            let control = queue.control();
            let app = config.clone();
            let (next, changed) = task::spawn_sync(move || {
                let result = catalog.select_quality_resolved(&control, id, quality, None, &app);
                (catalog, result)
            })
            .await
            .expect("quality task");
            catalog = next;
            assert!(changed.is_ok(), "quality command accepted");
            audible(&queue, expected).await;
            assert_eq!(queue.control().current().unwrap().id, id);
        }
    }
    shutdown.cancel();
    queue.close().await;
}

#[kithara::test(native, tokio, timeout(Network), tracing("warn"))]
async fn shipped_zvuk_startup_tracks_decrypt_and_render() {
    let cache = TestTempDir::new();
    let overlay = cache.path().join("app.yaml");
    std::fs::write(&overlay, "assets_store:\n  backend:\n    kind: memory\n").unwrap();
    let document = Config::load(Some(&overlay), None).expect("the shipped app document loads");
    let cancel = CancelToken::root();
    let pools = pools::build(&pools::PoolsSection::default()).unwrap();
    let net = AppConfig::client(&document, &pools, &cancel, false);
    let registered = register(&document, net.clone(), &cancel);
    let grant = registered.granted().expect("source key access").clone();
    let config = AppConfig::assemble()
        .document(&document)
        .pools(pools)
        .net(net.clone())
        .grants(slice::from_ref(&grant))
        .shutdown(cancel.clone())
        .runtime(Handle::current())
        .call()
        .expect("release DRM configuration");
    assert!(
        document.disabled_providers().is_empty(),
        "release providers must be enabled"
    );
    wait_until(
        Duration::from_secs(2),
        "release account restoration",
        || grant.token().is_some(),
    )
    .await
    .expect("release account publishes token");
    let urls: Vec<_> = document
        .tracks()
        .iter()
        .filter_map(|source| {
            let url = Url::parse(source).ok()?;
            (url.host_str() == Some("cdn-hls-slicer.zvuk.com")).then_some(url)
        })
        .collect();
    assert!(!urls.is_empty(), "Startup exercises production HLS");
    for url in urls {
        let headers = config.drm.resource_headers(&url);
        let body = net.get_bytes(url.clone(), headers).await;
        assert!(body.is_ok(), "a shipped Zvuk master is unavailable");
        assert!(
            body.unwrap().starts_with(b"#EXTM3U"),
            "a shipped master must be HLS"
        );
        let source = url.to_string();
        let queue = app_queue(&config).await;
        let track = Playable::new(source.clone());
        let control = queue.control();
        let app = config.clone();
        let loaded = task::spawn_sync(move || {
            Catalog::default().load_onto_resolved(&control, &track, None, &app)
        })
        .await
        .expect("startup load task");
        assert!(loaded.is_ok(), "a shipped track must load");
        audible(&queue, &source).await;
        queue.close().await;
    }
    cancel.cancel();
}
