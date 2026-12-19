//! What the shipped document promises the application, end to end.

use std::{fs, num::NonZeroU32, path::PathBuf};

use kithara::{platform::tokio::runtime::Handle, play::ResourcePrep};
use kithara_app::{config::AppConfig, document::Config, pools};
use kithara_config::Config as _;
use tempfile::TempDir;

/// Every test here overlays the DRM section with a provider whose cipher key
/// is an inline literal. The shipped providers reference `$KITHARA_...` names
/// that only a build holding credentials resolves, and a test that passes or
/// fails on what the machine happens to export is not a test. The shipped
/// providers' own validity and salt shapes are pinned in `document::policy`,
/// which reads the baked document without expanding it.
const NEUTRAL_DRM: &str = concat!(
    "sources:\n  zvuk: null\n",
    "drm:\n  providers:\n    - name: test\n",
    "      domains: [keys.test]\n      cipher_key: not-a-secret\n",
);

fn tempdir() -> TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

fn write(dir: &TempDir, contents: &str) -> PathBuf {
    let path = dir.path().join("overlay.yaml");
    fs::write(&path, contents).expect("write the test document");
    path
}

#[kithara::test(native)]
fn the_shipped_document_configures_the_application() {
    let dir = tempdir();
    let path = write(&dir, NEUTRAL_DRM);

    let config =
        Config::load(Some(&path), None).expect("the baked document, overlaid with a neutral DRM");

    #[cfg(feature = "zvuk")]
    assert!(
        !config.tracks().is_empty(),
        "the shipped playlist reaches the application"
    );
    #[cfg(not(feature = "zvuk"))]
    assert!(
        config.tracks().is_empty(),
        "the public document ships an empty playlist"
    );
    assert_eq!(
        config.net().is_insecure,
        Some(false),
        "the shipped document verifies TLS certificates by default"
    );
    config
        .drm_policy(&[])
        .expect("the shipped providers are valid");
}

#[kithara::test(native)]
fn a_file_changes_the_playlist_without_touching_the_rest() {
    let dir = tempdir();
    let path = write(
        &dir,
        &format!("{NEUTRAL_DRM}playlist:\n  tracks: [https://example.test/one.mp3]\n"),
    );

    let config = Config::load(Some(&path), None).expect("the overlay loads");

    assert_eq!(config.tracks(), ["https://example.test/one.mp3"]);
    assert_eq!(
        config.net().is_insecure,
        Some(false),
        "a field the overlay never names keeps its baked value"
    );
}

#[kithara::test(native)]
fn the_app_section_reaches_the_config_patch() {
    let dir = tempdir();
    let path = write(
        &dir,
        &format!("{NEUTRAL_DRM}app:\n  eq_bands: 4\n  waveform_fold: 4\n"),
    );

    let config = Config::load(Some(&path), None).expect("the overlay loads");

    let app = config.app();
    assert_eq!(app.eq_bands, Some(4));
    assert_eq!(app.waveform_fold, NonZeroU32::new(4));
    assert_eq!(
        app.analysis_chunk_seconds, None,
        "a knob the document never names stays unset, so the built value stands"
    );
}

/// The stretch backends' preparation geometry is the deepest nesting a
/// document reaches: `warp:` carries a
/// `backends:` section, which carries the preparation geometry for each engine.
#[kithara::test(tokio, native)]
async fn the_document_reaches_the_stretch_backend_geometry() {
    const WARP_BACKENDS: &str = concat!(
        "warp:\n  backends:\n",
        "    signalsmith:\n      block_frames: 512\n      interval_frames: 16\n",
        "    bungee:\n      log2_synthesis_hop_adjust: -2\n",
    );

    let dir = tempdir();
    let path = write(&dir, &format!("{NEUTRAL_DRM}{WARP_BACKENDS}"));

    let config = Config::load(Some(&path), None).expect("the overlay loads");

    let cancel = kithara_test_utils::cancel_token();
    let document_pools = pools::build(&config.pools()).expect("document pools");
    let net = AppConfig::client(&config, &document_pools, &cancel, false);
    let app = AppConfig::assemble()
        .document(&config)
        .pools(document_pools.clone())
        .net(net)
        .grants(&[])
        .shutdown(cancel.clone())
        .runtime(Handle::current())
        .call()
        .expect("assemble document settings");
    assert_eq!(
        app.waveform_fold,
        NonZeroU32::MIN,
        "the default keeps native windows"
    );
    let prep = ResourcePrep::builder()
        .worker(app.worker.clone())
        .warp(app.warp.clone())
        .build();
    let engine = kithara::stretch::ElasticConfig::builder()
        .backends(prep.warp.backends())
        .pools(document_pools)
        .sample_rate(44_100)
        .channels(2)
        .max_source_frames(prep.warp.source_block_frames().get())
        .max_output_frames(512)
        .build()
        .expect("document stretch preparation geometry");
    let backends = engine.values().backends;
    assert_eq!(
        backends.signalsmith.block_frames,
        std::num::NonZeroUsize::new(512)
    );
    assert_eq!(
        backends.signalsmith.interval_frames,
        std::num::NonZeroUsize::new(16)
    );
    assert_eq!(backends.bungee.log2_synthesis_hop_adjust, -2);
    cancel.cancel();
}

#[kithara::test(native)]
fn an_unknown_app_knob_is_refused() {
    let dir = tempdir();
    let path = write(&dir, &format!("{NEUTRAL_DRM}app:\n  eq_band: 5\n"));

    let error = Config::load(Some(&path), None).expect_err("a typo must not pass silently");

    assert!(error.to_string().contains("eq_band"), "{error}");
}

#[kithara::test(native)]
fn a_zero_waveform_fold_is_rejected() {
    let dir = tempdir();
    let path = write(&dir, &format!("{NEUTRAL_DRM}app:\n  waveform_fold: 0\n"));
    assert!(Config::load(Some(&path), None).is_err());
}

#[kithara::test(native)]
fn invalid_eq_band_counts_are_rejected() {
    for count in [0_usize, 2, 5, usize::MAX] {
        let dir = tempdir();
        let path = write(&dir, &format!("{NEUTRAL_DRM}app:\n  eq_bands: {count}\n"));
        let preferences = dir.path().join("preferences.yaml");
        assert!(
            Config::load_at(Some(&path), None, &preferences).is_err(),
            "{count}"
        );
    }
}

#[kithara::test(native)]
fn explicit_preferences_path_loads_above_the_overlay() {
    let dir = tempdir();
    let overlay = write(&dir, &format!("{NEUTRAL_DRM}app:\n  eq_bands: 3\n"));
    let preferences = dir.path().join("custom-preferences.yaml");
    fs::write(&preferences, "app:\n  eq_bands: 4\n").expect("write explicit preferences");

    let config = Config::load_at(Some(&overlay), None, &preferences)
        .expect("explicit preferences path loads");

    assert_eq!(config.app().eq_bands, Some(4));
    assert_eq!(config.preferences_path(), Some(preferences.as_path()));
}

#[kithara::test(tokio, native, timeout(Quick))]
async fn explicit_overlay_and_cli_flag_can_enable_insecure_tls() {
    let dir = tempdir();
    let path = write(&dir, "net:\n  is_insecure: true\n");
    let overlay = Config::load(Some(&path), None).expect("the overlay loads");
    assert_eq!(
        overlay.net().is_insecure,
        Some(true),
        "an overlay can enable insecure TLS"
    );

    let dir = tempdir();
    let path = write(&dir, NEUTRAL_DRM);
    let config = Config::load(Some(&path), None).expect("the baked document loads");
    assert_eq!(
        config.net().is_insecure,
        Some(false),
        "the shipped document verifies TLS certificates by default"
    );
    let cancel = kithara_test_utils::cancel_token();
    let pools = pools::build(&config.pools()).expect("document pools");
    let _net = AppConfig::client(&config, &pools, &cancel, true);
    cancel.cancel();
}

#[cfg(not(feature = "zvuk"))]
mod public_cold_start {
    use std::fs;

    use async_trait::async_trait;
    use axum::http::{Request, Response};
    use bytes::Bytes;
    use keyring_core::mock::Store;
    use kithara::{
        net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions},
        platform::{
            sync::{Arc, Mutex},
            tokio::{runtime::Handle, task},
        },
    };
    use kithara_app::{config::AppConfig, document::Config, plugins, pools};
    use kithara_app_library::{Environment, Secrets};

    use super::tempdir;

    #[derive(Clone, Default)]
    struct RecordingTransport {
        requests: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl HttpTransport for RecordingTransport {
        async fn open(&self, request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
            let uri = request.uri().to_string();
            self.requests.lock().push(uri.clone());
            Err(NetError::Network(format!(
                "unexpected outbound request during offline startup: {uri}"
            )))
        }
    }

    #[kithara::test(tokio, native, timeout(Quick))]
    async fn public_offline_cold_start_completes_without_network_requests() {
        let dir = tempdir();
        let empty_prefs = dir.path().join("preferences.yaml");
        fs::write(&empty_prefs, "{}\n").expect("write empty preferences");

        let config = Config::load_at(None, None, &empty_prefs)
            .expect("the real public app.yaml profile loads without an overlay");

        assert_eq!(config.net().is_insecure, Some(false));
        assert!(config.tracks().is_empty());
        assert!(config.disabled_providers().is_empty());
        assert!(config.sources().is_empty());

        let dump = config.dump();
        for marker in ["silvercomet.top", "zvq.me", "zvuk.com", "$KITHARA_"] {
            assert!(
                !dump.contains(marker),
                "public config dump must not contain {marker}"
            );
        }

        let cancel = kithara_test_utils::cancel_token();
        let document_pools = pools::build(&config.pools()).expect("document pools");
        let transport = RecordingTransport::default();
        let requests = transport.requests.clone();
        let net = HttpClient::new_with_transport(NetOptions::default(), transport, cancel.child());
        let environment =
            Environment::new(Handle::current(), net.clone(), Secrets::new(Store::new()));
        let registered =
            plugins::mount(&config, &environment, &cancel).expect("public plugins mount");
        assert!(
            registered.is_empty(),
            "public build mounts no proprietary library sources"
        );
        let grants = plugins::grants(&registered);
        assert!(grants.is_empty());

        let app = AppConfig::assemble()
            .document(&config)
            .pools(document_pools)
            .net(net)
            .grants(&grants)
            .shutdown(cancel.clone())
            .runtime(Handle::current())
            .call()
            .expect("assemble the public profile");
        assert!(
            app.tracks.is_empty(),
            "the public profile assembles with no initial tracks"
        );

        task::yield_now().await;
        let observed = requests.lock().clone();
        assert!(
            observed.is_empty(),
            "cold startup must issue zero outbound network requests, got: {observed:?}",
        );
        cancel.cancel();
    }
}
