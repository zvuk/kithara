#![cfg(all(target_arch = "wasm32", feature = "runtime"))]

use async_trait::async_trait;
use bytes::Bytes;
use futures::{join, stream};
use http::{Request, Response};
use kithara_assets::{AssetStore, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions};
use kithara_pack::{Limits, PackLoader, PackPin, Writer};
use kithara_platform::thread;
use kithara_test_utils::{bufpool::pools, cancel_token};
use sha2::{Digest, Sha256};
use url::Url;
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

wasm_bindgen_test_configure!(run_in_browser);

struct Decoded {
    bytes: Bytes,
    encoded: u64,
}

#[async_trait(?Send)]
impl HttpTransport for Decoded {
    async fn open(&self, _: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        assert!(thread::is_worker_thread());
        let chunks = [Ok(self.bytes.slice(..512)), Ok(self.bytes.slice(512..))];
        let body: HttpBody = Box::pin(stream::iter(chunks));
        Ok(Response::builder()
            .header("content-length", self.encoded)
            .body(body)
            .expect("decoded response"))
    }
}

#[wasm_bindgen_test]
async fn hidden_content_coding_cannot_size_a_decoded_pack() {
    assert!(thread::is_main_thread());
    thread::set_wasm_shim_name("wasm-bindgen-test");
    let limits = Limits {
        entries: 1,
        entry_bytes: 512,
        payload_bytes: 512,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer.append("file", 3, &b"abc"[..]).expect("entry");
    let bytes = Bytes::from(writer.finish().expect("archive"));
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let url = Url::parse("https://cdn.invalid/decoded.tar").expect("fixture URL");
    for encoded in [pin.byte_length / 2, pin.byte_length + 1] {
        let region = pools();
        let store = AssetStore::builder(region.clone())
            .backend(StorageBackend::Memory)
            .build();
        let loader = PackLoader::new(store, region);
        let transport = Decoded {
            bytes: bytes.clone(),
            encoded,
        };
        let client = HttpClient::new_with_transport(
            NetOptions::builder().build(),
            transport,
            cancel_token(),
        );
        let downloader = Downloader::new(DownloaderConfig::for_client(client).build());
        let open = || loader.remote(&downloader, url.clone(), None, pin, limits, cancel_token());
        let (first, second) = join!(open(), open());
        let ready = first.expect("decoded archive matches its pin");
        drop(second.expect("concurrent reader"));
        let mut payload = [0; 3];
        ready
            .entry("file")
            .expect("file")
            .read_at(0, &mut payload)
            .expect("payload");
        assert_eq!(&payload, b"abc");
        drop(ready);
        drop(open().await.expect("warm open after main-thread teardown"));
    }
}
