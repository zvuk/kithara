use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use bytes::Bytes;
use futures::{StreamExt, join, stream};
use http::{Request, Response};
use kithara_assets::{AssetSource, AssetStore, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{Headers, HttpBody, HttpClient, HttpTransport, NetError, NetOptions};
use kithara_platform::time::{Duration, sleep, timeout};
use kithara_test_utils::{bufpool::pools, cancel_token, kithara};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{Limits, PackLoader, PackPin, Writer};

struct IgnoredRange {
    requests: AtomicUsize,
    wire_length: u64,
}

#[async_trait(?Send)]
impl HttpTransport for IgnoredRange {
    async fn open(&self, request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        let response = Response::builder();
        let (response, chunks) = match self.requests.fetch_add(1, Ordering::SeqCst) {
            0 => {
                assert!(!request.headers().contains_key("range"));
                (
                    response
                        .header("content-encoding", "identity")
                        .header("content-length", 6),
                    vec![
                        Ok(Bytes::from_static(b"abc")),
                        Err(NetError::Network("reset".into())),
                    ],
                )
            }
            1 => {
                assert_eq!(request.headers()["range"], "bytes=3-");
                (
                    response.header("content-length", self.wire_length),
                    vec![
                        Ok(Bytes::from_static(b"ab")),
                        Ok(Bytes::from_static(b"cdef")),
                    ],
                )
            }
            _ => panic!("duplicate resume"),
        };
        let body: HttpBody = Box::pin(stream::iter(chunks));
        Ok(response.body(body).expect("HTTP response"))
    }
}

#[kithara::test(tokio, browser, flash(false))]
async fn ignored_range_keeps_the_decoded_extent_and_skips_the_prefix_once() {
    for wire_length in [2, 12] {
        let transport = IgnoredRange {
            requests: AtomicUsize::new(0),
            wire_length,
        };
        let client =
            HttpClient::new_with_transport(NetOptions::default(), transport, cancel_token());
        let url = Url::parse("https://fixture.invalid/resource").expect("URL");
        let mut body = client.stream(url, None).await.expect("stream");
        assert_eq!(body.next().await.expect("prefix").expect("data"), "abc");
        assert_eq!(body.next().await.expect("suffix").expect("data"), "def");
        assert!(body.next().await.is_none());
    }
}

#[kithara::test(tokio, browser, flash(false), timeout(Long))]
async fn fetch_writes_a_prefix_before_release_and_reuses_the_committed_pack() {
    const PREFIX: u64 = 32 * 1024;
    const SIZE: usize = 128 * 1024;
    let limits = Limits {
        entries: 1,
        entry_bytes: SIZE as u64,
        payload_bytes: SIZE as u64,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer
        .append("asset", SIZE as u64, &vec![7; SIZE][..])
        .expect("entry");
    let bytes = writer.finish().expect("archive");
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let base = Url::parse(option_env!("TEST_SERVER_URL").unwrap_or("http://127.0.0.1:3444"))
        .expect("fixture server");
    let spec = json!({
        "content": {"kind": "bytes", "base64": BASE64_STANDARD.encode(bytes)},
        "delivery": {"kind": "gated", "after_bytes": PREFIX}
    });
    let region = pools();
    let client = HttpClient::new(NetOptions::default(), region.clone(), cancel_token());
    let mut headers = Headers::default();
    headers.insert("content-type", "application/json");
    let reply = client
        .post_bytes(
            base.join("/control/behavior").expect("register URL"),
            Bytes::from(spec.to_string()),
            Some(headers),
        )
        .await
        .expect("register gated response");
    let token: Value = serde_json::from_slice(&reply).expect("token response");
    let id = token["token"].as_str().expect("fixture token");
    let url = base.join(&format!("/behavior/{id}")).expect("pack URL");
    let control = base
        .join(&format!("/control/behavior/{id}/"))
        .expect("control URL");
    let store = AssetStore::builder(region.clone())
        .backend(StorageBackend::Memory)
        .build();
    let loader = PackLoader::new(store.clone(), region);
    let key = loader
        .key(
            &AssetSource::Remote {
                url: url.clone(),
                discriminator: None,
            },
            pin,
        )
        .expect("key");
    let downloader = Downloader::new(DownloaderConfig::for_client(client.clone()).build());
    let open = || loader.remote(&downloader, url.clone(), None, pin, limits, cancel_token());
    let release = async {
        let observed = timeout(Duration::from_secs(10), async {
            while !store.contains_range(&key, 0..512) {
                sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(store.final_len(&key), None);
        })
        .await;
        client
            .post_bytes(
                control.join("release").expect("release URL"),
                Bytes::new(),
                None,
            )
            .await
            .expect("release response");
        observed.expect("prefix must reach staging before EOF");
    };
    let (cold, ()) = join!(open(), release);
    drop(cold.expect("cold pack"));
    assert_eq!(store.final_len(&key), Some(pin.byte_length));
    let warm = open().await.expect("warm pack");
    let mut tail = [0; 8];
    warm.entry("asset")
        .expect("entry")
        .read_at(SIZE as u64 - 8, &mut tail)
        .expect("tail");
    assert_eq!(tail, [7; 8]);
    let count = client
        .get_bytes(control.join("requested").expect("count URL"), None)
        .await
        .expect("request count");
    assert_eq!(count.as_ref(), b"1");
}
