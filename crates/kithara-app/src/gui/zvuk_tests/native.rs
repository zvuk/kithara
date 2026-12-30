use std::{convert::Infallible, slice};

use ::kithara::{
    decode::DecoderBackend,
    host::HostConfig,
    platform::{
        CancelToken, thread,
        time::{Duration, WallInstant},
        tokio::runtime::Builder,
    },
    queue::TrackStatus,
    ui::render::{ControlAction, WriteValue},
};
use keyring_core::mock::Store;
use kithara_app_library::{Context, Environment, PageStatus, Secrets};
use kithara_app_zvuk::Source;
use kithara_test_utils::{TestTempDir, kithara, off_thread::OffThread};

use super::pipeline::rows;
use crate::{config::AppConfig, document::Config, gui::rig::Rig, pools, secret};

fn until(rig: &mut Rig, what: &str, mut done: impl FnMut(&mut Rig) -> bool) {
    let deadline = WallInstant::now() + Duration::from_secs(15);
    loop {
        rig.apply();
        rig.engine.tick();
        rig.engine.publish();
        rig.frame();
        if done(rig) {
            return;
        }
        assert!(WallInstant::now() < deadline, "native Zvuk: {what}");
        thread::paced_backoff(Duration::from_millis(5));
    }
}

#[kithara::test(
    native,
    tokio,
    flash(false),
    timeout(Network),
    platform = apple,
    tracing("off")
)]
#[case::apple(DecoderBackend::default())]
#[case::software(DecoderBackend::Symphonia)]
#[ignore = "run: just test run --flash=off -p kithara-app --lib --features zvuk,keystore --run-ignored=only -E 'test(~baked_configuration_and_coreaudio_play_playlist_rows)'"]
async fn baked_configuration_and_coreaudio_play_playlist_rows(#[case] backend: DecoderBackend) {
    for name in ["KITHARA_DRM_PROD_KEY", "KITHARA_DRM_PROD_SP_ZV_TOKEN"] {
        assert!(
            std::env::var_os(name).is_none(),
            "native probe must use baked DRM parameters"
        );
    }
    let rig = OffThread::spawn("zvuk-coreaudio", move || {
        let runtime = Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let cache = TestTempDir::new();
        let overlay = cache.path().join("app.yaml");
        std::fs::write(&overlay, format!("assets_store:\n  backend:\n    kind: memory\naudio:\n  decoder:\n    backend: {backend}\n")).unwrap();
        let settings = cache.path().join("zvuk.json");
        std::fs::write(&settings, "true").unwrap();
        let document = Config::load(Some(&overlay), None).unwrap();
        assert!(document.disabled_providers().is_empty(), "all baked DRM providers must be enabled");
        let cancel = CancelToken::root();
        let pools = pools::build(&document.pools()).unwrap();
        let net = AppConfig::client(&document, &pools, &cancel, false);
        let token = secret("KITHARA_DRM_PROD_AUTH_TOKEN").expect("supply the Zvuk account token");
        let secrets = Secrets::new(Store::new());
        secrets.set("zvuk", &token).expect("the session store accepts the token");
        let environment = Environment::new(runtime.handle().clone(), net.clone(), secrets);
        let registered = (Source::FACTORY.register)(&environment,
            Context::new(cancel.child(), document.sources()["zvuk"].clone())
                .with_settings_path(Some(settings))).unwrap();
        let grant = registered.granted().unwrap().clone();
        let config = AppConfig::assemble().document(&document).pools(pools).net(net).grants(slice::from_ref(&grant))
            .shutdown(cancel).runtime(runtime.handle().clone()).call().unwrap();
        let host = pools::host(HostConfig::builder(config.worker.pools().clone()).build()).unwrap();
        Ok::<_, Infallible>((Rig::configured(runtime, &config, vec![registered], host), cache, grant))
    }).await.unwrap();
    rig.call(|(rig, _cache, grant)| {
        until(rig, "supplied account restoration", |_| {
            grant.token().is_some()
        });
        let zvuk = rig
            .ui
            .library
            .tree()
            .iter()
            .position(|row| row.label == "Zvuk")
            .unwrap();
        assert_eq!(rig.ui.library.tree()[zvuk].expanded, Some(true));
        let playlists = rig
            .ui
            .library
            .tree()
            .iter()
            .position(|row| row.label == "Playlists")
            .unwrap();
        rig.ui.library.toggle(playlists);
        until(rig, "account-backed playlist listing", |rig| {
            rig.ui
                .library
                .source(rig.ui.library.index_of("zvuk").unwrap())
                .unwrap()
                .branch()
                .children
                .iter()
                .find(|node| node.key == "playlists")
                .is_some_and(|node| !node.children.is_empty())
        });
        let title = rig
            .ui
            .library
            .source(rig.ui.library.index_of("zvuk").unwrap())
            .unwrap()
            .branch()
            .children
            .iter()
            .find(|node| node.key == "playlists")
            .unwrap()
            .children
            .iter()
            .find(|node| node.key == "playlist:15962619")
            .unwrap()
            .label
            .clone();
        let playlist = rig
            .ui
            .library
            .tree()
            .iter()
            .position(|row| row.label == title)
            .unwrap();
        rig.ui.library.select(playlist);
        until(rig, "playlist stream enrichment", |rig| {
            rig.ui
                .library
                .source(rig.ui.library.index_of("zvuk").unwrap())
                .unwrap()
                .status()
                == PageStatus::Ready
        });
        let tracks = rows(rig);
        assert!(tracks.len() >= 2);
        for (index, letter) in [(0, "a"), (1, "b")] {
            rig.send(
                &format!("deck-{letter}/drop"),
                ControlAction::Record(tracks[index].clone()),
            );
            until(rig, "CoreAudio consumes dropped playlist track", |rig| {
                rig.queues[index]
                    .current()
                    .is_some_and(|track| track.status == TrackStatus::Consumed)
                    && rig.queues[index]
                        .position_seconds()
                        .is_some_and(|position| position > 0.1)
            });
        }
        for row in ["variant-0", "auto"] {
            rig.send("deck-a/stream/cell", ControlAction::Activate);
            rig.send(
                &format!("deck-a/stream/{row}/pick"),
                ControlAction::Activate,
            );
            until(rig, "CoreAudio quality handover", |rig| {
                rig.queues[0]
                    .current()
                    .is_some_and(|track| !track.source_changing && !track.source_failed)
                    && rig.flag(&format!(
                        "deck.stream.variant_active@deck=a,variant={}",
                        row.strip_prefix("variant-").unwrap_or(row)
                    ))
            });
        }
        rig.ui
            .library
            .write("zvuk", "adaptive_streaming", &WriteValue::Trigger);
        until(rig, "progressive preference persisted", |rig| {
            rows(rig)
                .first()
                .is_some_and(|row| row["source"].contains("streamhq"))
        });
        rig.ui
            .library
            .write("zvuk", "adaptive_streaming", &WriteValue::Trigger);
        until(rig, "adaptive preference persisted", |rig| {
            rows(rig)
                .first()
                .is_some_and(|row| row["source"].contains("/drm2/"))
        });
        rig.shutdown.cancel();
    })
    .await;
    rig.close().await;
}
