#![cfg(not(target_arch = "wasm32"))]

use std::io::Read;

use ::kithara::{
    assets::{AssetSource, AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig},
    hls::{Hls, HlsConfig},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::{self, Duration},
        tokio::{runtime::Handle, task::spawn_sync},
    },
    stream::{AudioCodec, ContainerFormat, Stream},
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    hls_fixture::{assets::cached_files, live::LiveRadio},
};
use kithara_test_utils::{TestTempDir, kithara};

#[kithara::test(tokio, multi_thread)]
#[case::adts(AudioCodec::AacLc, ContainerFormat::Adts, false, false)]
#[case::ts_lc(AudioCodec::AacLc, ContainerFormat::MpegTs, false, false)]
#[case::ts_he(AudioCodec::AacHe, ContainerFormat::MpegTs, false, false)]
#[case::ts_hev2(AudioCodec::AacHeV2, ContainerFormat::MpegTs, false, false)]
#[case::vod(AudioCodec::AacLc, ContainerFormat::Adts, true, false)]
#[case::live_endlist(AudioCodec::AacLc, ContainerFormat::Adts, false, true)]
async fn radio_disk_policy(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
    #[case] finite: bool,
    #[case] finish_live: bool,
) {
    let radio = LiveRadio::with_codec(false, codec, container).await;
    if finite {
        radio.finish();
    }
    let dir = TestTempDir::new();
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .build();
    let scope = store
        .scope::<Hls<TestPools>>(&AssetSource::Remote {
            url: radio.url(),
            discriminator: None,
        })
        .expect("disk scope");
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::default(),
            pools.clone(),
            CancelToken::never(),
        ))
        .runtime(Handle::current())
        .build(),
    );
    let config = HlsConfig::for_url(radio.url())
        .store(store.clone())
        .downloader(downloader)
        .pools(pools)
        .build();
    let expected = radio.segment_bytes().to_vec();
    let mut stream = Stream::<Hls<TestPools>>::new(config.clone())
        .await
        .expect("first session");
    if !finite {
        assert!(
            cached_files(&scope, dir.path())
                .expect("cache file inventory")
                .is_empty(),
            "live playlists were persisted: {:?}",
            cached_files(&scope, dir.path()).expect("cache file inventory")
        );
    }
    for first in 0..4 {
        if finite && first > 0 {
            break;
        }
        radio.advance(first);
        while radio.served_window() < first {
            time::sleep(Duration::from_millis(1)).await;
        }
        let expected = expected.clone();
        stream = spawn_sync(move || {
            let mut actual = vec![0; expected.len()];
            stream
                .read_exact(&mut actual)
                .unwrap_or_else(|error| panic!("live segment at window {first}: {error}"));
            assert_eq!(actual, expected);
            stream
        })
        .await
        .expect("read worker");
        if !finite {
            assert!(
                cached_files(&scope, dir.path())
                    .expect("cache file inventory")
                    .is_empty(),
                "live segment files: {:?}",
                cached_files(&scope, dir.path()).expect("cache file inventory")
            );
        }
    }
    if finish_live {
        radio.finish();
        let tail = spawn_sync(move || {
            let mut tail = Vec::new();
            stream
                .read_to_end(&mut tail)
                .expect("ENDLIST closes the live source");
            tail
        })
        .await
        .expect("finished reader");
        assert_eq!(tail, [expected.as_slice(), expected.as_slice()].concat());
        store.checkpoint().expect("finished live checkpoint");
        let files = cached_files(&scope, dir.path()).expect("finished live cache inventory");
        assert!(
            files.is_empty(),
            "a finished live source left files: {files:?}"
        );
        return;
    }
    drop(stream);
    radio.rotate_session();
    let reopened = Stream::<Hls<TestPools>>::new(config)
        .await
        .expect("reopened session");
    assert_eq!(radio.master_requests(), if finite { 1 } else { 2 });
    assert_eq!(radio.stale_requests(), 0);
    drop(reopened);
    store.checkpoint().expect("checkpoint");
    assert_eq!(
        cached_files(&scope, dir.path())
            .expect("cache file inventory")
            .is_empty(),
        !finite,
        "VOD persists; live leaves no playlist or segment files: {:?}",
        cached_files(&scope, dir.path()).expect("cache file inventory")
    );
}
