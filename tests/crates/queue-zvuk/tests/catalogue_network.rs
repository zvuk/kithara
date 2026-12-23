use std::slice;

use ::kithara::{
    host::HostConfig,
    net::HttpClient,
    platform::{
        CancelToken,
        time::{Duration, Instant, sleep},
        tokio::{runtime::Handle, task},
    },
    play::{ResourcePrep, SourceFailure, SourceFailureKind},
    queue::{Queue, QueueConfig, TrackStatus},
    ui::{ids::SourceUri, text::parse_text},
};
use keyring_core::mock::Store;
use kithara_app::{catalog::Catalog, config::AppConfig, document::Config, pools, secret};
use kithara_app_library::{Context, Environment, PageStatus, Playable, Registration, Secrets};
use kithara_app_zvuk::Source;
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, TestServerHelper,
    fixture_protocol::{HlsRouteKind, HttpErrorRule},
    kithara,
    offline::OfflineQueue,
    packaged_ladder_encrypted,
};
use kithara_test_utils::{TestTempDir, wait_until};
use url::Url;

/// Wall allowance for one live source to reach audible playback.
///
/// A transient Zvuk CDN or keyserver stall can take the 30 s inactivity
/// timeout plus one retry. The allowance stays inside the 600 s
/// `timeout(Network)` budget for every track this file plays.
const AUDIBLE_DEADLINE: Duration = Duration::from_secs(60);
const AUTH_FAIL_DEADLINE: Duration = Duration::from_secs(15);
const FIXTURE_SECRET: &str = "catalogue-fake-auth-secret-9911";
const ZVUK_PROD_PROVIDER: &str = "zvuk-prod";

/// Report the typed kind and verified registered-key facts when present.
fn failed_track_report(failure: &SourceFailure) -> String {
    failure.drm_auth.as_ref().map_or_else(
        || format!("catalogue track failed: {:?}", failure.kind),
        |auth| {
            format!(
                "catalogue track failed: {:?}; provider {}; HTTP {}; X-Auth-Token={}; X-SP-ZV={}",
                failure.kind, auth.provider, auth.status, auth.auth_token, auth.sp_zv
            )
        },
    )
}

fn registered_auth_report(
    kind: SourceFailureKind,
    status: u16,
    auth_token: bool,
    sp_zv: bool,
) -> String {
    format!(
        "catalogue track failed: {kind:?}; provider {ZVUK_PROD_PROVIDER}; HTTP {status}; \
         X-Auth-Token={auth_token}; X-SP-ZV={sp_zv}"
    )
}

fn assert_generic_failure_report(error: &str, kind: SourceFailureKind) {
    assert_eq!(error, format!("catalogue track failed: {kind:?}"));
    assert!(
        !error.contains("Zvuk DRM"),
        "generic report must not invent a DRM authorization failure: {error}"
    );
    assert!(
        !error.contains("provider "),
        "generic report must not invent a DRM provider: {error}"
    );
    assert!(
        !error.contains("HTTP "),
        "generic report must not invent an HTTP status: {error}"
    );
}

fn assert_registered_auth_report(
    error: &str,
    failure: &SourceFailure,
    kind: SourceFailureKind,
    status: u16,
) {
    assert_eq!(
        error,
        registered_auth_report(kind, status, true, true),
        "registered key refusal must report verified provider, status, and header presence"
    );
    let auth = failure
        .drm_auth
        .as_ref()
        .expect("registered key refusal must keep typed provenance");
    assert_eq!(auth.provider, ZVUK_PROD_PROVIDER);
    assert_eq!(auth.status, status);
    assert!(auth.auth_token, "fixture request carries X-Auth-Token");
    assert!(auth.sp_zv, "fixture request carries X-SP-ZV");
}

fn drm_overlay() -> String {
    format!(
        "\
assets_store:
  backend:
    kind: memory
drm:
  providers:
    - name: {ZVUK_PROD_PROVIDER}
      domains: [127.0.0.1]
      cipher_key: fixture-cipher
      headers:
        X-Auth-Token: {FIXTURE_SECRET}
        X-SP-ZV: {FIXTURE_SECRET}
"
    )
}

async fn audible(queue: &OfflineQueue<pools::AppPools>, expected: &str) -> Result<(), String> {
    let deadline = Instant::now() + AUDIBLE_DEADLINE;
    loop {
        let pcm = queue.render(1024).await;
        for track in queue.control().tracks() {
            if track.url.as_deref() == Some(expected)
                && let TrackStatus::Failed(failure) = &track.status
            {
                return Err(failed_track_report(failure));
            }
        }
        if let Some(track) = queue.control().current()
            && track.url.as_deref() == Some(expected)
            && track.status == TrackStatus::Consumed
            && !track.source_changing
            && pcm.iter().any(|sample| sample.abs() > 0.001)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "resolved catalogue source produced no audio for {expected}"
            ));
        }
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

fn fixture_config(overlay: &str) -> (TestTempDir, AppConfig, CancelToken) {
    let cache = TestTempDir::new();
    let path = cache.path().join("app.yaml");
    std::fs::write(&path, overlay).unwrap();
    let document = Config::load(Some(&path), None).expect("fixture app document loads");
    let cancel = CancelToken::root();
    let pools = pools::build(&pools::PoolsSection::default()).unwrap();
    let net = AppConfig::client(&document, &pools, &cancel, false);
    let config = AppConfig::assemble()
        .document(&document)
        .pools(pools)
        .net(net)
        .grants(&[])
        .shutdown(cancel.clone())
        .runtime(Handle::current())
        .call()
        .expect("fixture DRM configuration");
    (cache, config, cancel)
}

async fn load_source(queue: &OfflineQueue<pools::AppPools>, source: &str, config: &AppConfig) {
    let track = Playable::new(source.to_owned());
    let control = queue.control();
    let app = config.clone();
    let loaded = task::spawn_sync(move || {
        Catalog::default().load_onto_resolved(&control, &track, None, &app)
    })
    .await
    .expect("fixture load task");
    assert!(loaded.is_ok(), "fixture track must enter the queue");
}

fn failed_source(queue: &OfflineQueue<pools::AppPools>, source: &str) -> SourceFailure {
    let track = queue
        .control()
        .tracks()
        .into_iter()
        .find(|track| track.url.as_deref() == Some(source))
        .expect("failed source must retain the track record");
    let TrackStatus::Failed(failure) = track.status else {
        panic!("source must mark the track failed");
    };
    failure
}

fn assert_redacted(rendered: &[&str], secret: &str) {
    for text in rendered {
        assert!(
            !text.contains(secret),
            "failed track must not expose credential material: {text}"
        );
    }
}

async fn fail_source(
    queue: &OfflineQueue<pools::AppPools>,
    source: &str,
) -> (Duration, String, SourceFailure) {
    let started = Instant::now();
    let error = audible(queue, source)
        .await
        .expect_err("fixture source must fail playback");
    let elapsed = started.elapsed();
    let failure = failed_source(queue, source);
    (elapsed, error, failure)
}

#[kithara::test]
fn non_http_forbidden_does_not_invent_http_or_drm_report() {
    for failure in [
        SourceFailure::classify(&::kithara::net::NetError::Refused(
            "cleartext not permitted".to_owned(),
        )),
        SourceFailure::classify(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
    ] {
        assert_eq!(failure.kind, SourceFailureKind::Forbidden);
        assert!(failure.drm_auth.is_none());
        let report = failed_track_report(&failure);
        assert_generic_failure_report(&report, SourceFailureKind::Forbidden);
        assert!(!report.contains(&failure.detail));
    }
}

#[kithara::test]
fn auth_expired_without_http_provenance_does_not_invent_status() {
    let failure = SourceFailure::new(SourceFailureKind::AuthExpired, "credential expired");
    assert!(failure.drm_auth.is_none());
    let report = failed_track_report(&failure);
    assert_generic_failure_report(&report, SourceFailureKind::AuthExpired);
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
        audible(&queue, &initial).await.expect("catalogue playback");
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
            audible(&queue, expected).await.expect("catalogue playback");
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
        audible(&queue, &source).await.expect("catalogue playback");
        queue.close().await;
    }
    cancel.cancel();
}

#[kithara::test(native, tokio, timeout(Network), tracing("off"))]
#[case::unauthorized(401, SourceFailureKind::AuthExpired)]
#[case::forbidden(403, SourceFailureKind::Forbidden)]
async fn progressive_mp3_cdn_auth_does_not_report_drm_provider(
    #[case] status: u16,
    #[case] kind: SourceFailureKind,
) {
    let server = TestServerHelper::new().await;
    let handle = server.register_behavior(FixtureBehavior {
        content: Content::Status(status),
        delivery: Delivery::Normal,
    });
    let source = handle.child_url("track.mp3").to_string();
    let (_cache, config, cancel) = fixture_config(&drm_overlay());
    let queue = app_queue(&config).await;
    load_source(&queue, &source, &config).await;
    let (elapsed, error, failure) = fail_source(&queue, &source).await;
    assert!(
        elapsed < AUTH_FAIL_DEADLINE,
        "progressive HTTP {status} must fail before the audible deadline: {error}; current={:?}",
        queue.control().current()
    );
    assert_eq!(failure.kind, kind);
    assert!(
        failure.drm_auth.is_none(),
        "progressive CDN refusal must not invent registered-key provenance"
    );
    assert_generic_failure_report(&error, kind);
    assert_redacted(
        &[&error, &failure.to_string(), &format!("{failure:?}")],
        FIXTURE_SECRET,
    );
    cancel.cancel();
    queue.close().await;
}

#[kithara::test(native, tokio, timeout(Network), tracing("off"))]
async fn drm_key_http_403_reports_registered_provider_auth() {
    let server = TestServerHelper::new().await;
    let fixture = server
        .create_hls(packaged_ladder_encrypted().error_rules(vec![HttpErrorRule {
            kind: HlsRouteKind::Key,
            status: 403,
            body: Some(FIXTURE_SECRET.to_string()),
            ..Default::default()
        }]))
        .await
        .expect("encrypted fixture with a refused key");
    let (_cache, config, cancel) = fixture_config(&drm_overlay());
    let source = fixture.master_url().to_string();
    let queue = app_queue(&config).await;
    load_source(&queue, &source, &config).await;
    let (elapsed, error, failure) = fail_source(&queue, &source).await;
    assert!(
        elapsed < AUTH_FAIL_DEADLINE,
        "HTTP 403 must fail before the audible deadline: {error}; current={:?}",
        queue.control().current()
    );
    assert_eq!(failure.kind, SourceFailureKind::Forbidden);
    assert_registered_auth_report(&error, &failure, SourceFailureKind::Forbidden, 403);
    let display = failure.to_string();
    let debug = format!("{failure:?}");
    assert!(
        display.contains("403"),
        "failed track detail must keep the HTTP status: {display}"
    );
    assert_redacted(&[&display, &debug, &error], FIXTURE_SECRET);
    assert!(
        !error.contains("http://") && !error.contains("https://"),
        "registered auth report must not include a request URL: {error}"
    );
    cancel.cancel();
    queue.close().await;
}

#[kithara::test(native, tokio, timeout(Network), tracing("off"))]
async fn fake_key_http_401_fails_immediately_with_registered_auth_report() {
    let server = TestServerHelper::new().await;
    let fixture = server
        .create_hls(packaged_ladder_encrypted().error_rules(vec![HttpErrorRule {
            kind: HlsRouteKind::Key,
            status: 401,
            body: Some(FIXTURE_SECRET.to_string()),
            ..Default::default()
        }]))
        .await
        .expect("encrypted fixture with a refused key");
    let (_cache, config, cancel) = fixture_config(&drm_overlay());
    let source = fixture.master_url().to_string();
    let queue = app_queue(&config).await;
    load_source(&queue, &source, &config).await;
    let (elapsed, error, failure) = fail_source(&queue, &source).await;
    assert!(
        elapsed < AUTH_FAIL_DEADLINE,
        "HTTP 401 must fail before the audible deadline: {error}; current={:?}",
        queue.control().current()
    );
    assert_eq!(failure.kind, SourceFailureKind::AuthExpired);
    assert_registered_auth_report(&error, &failure, SourceFailureKind::AuthExpired, 401);
    let display = failure.to_string();
    let debug = format!("{failure:?}");
    assert!(
        display.contains("401"),
        "failed track detail must keep the HTTP status: {display}"
    );
    assert_redacted(&[&display, &debug, &error], FIXTURE_SECRET);
    assert!(
        !error.contains("http://") && !error.contains("https://"),
        "registered auth report must not include a request URL: {error}"
    );
    cancel.cancel();
    queue.close().await;
}
