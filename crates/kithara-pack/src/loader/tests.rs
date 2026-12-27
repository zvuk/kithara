use async_trait::async_trait;
use bytes::Bytes;
use futures::stream;
use http::{Request, Response};
use kithara_assets::{AssetSource, AssetStore, ResourceKey, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    cancel_token, kithara,
};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{Limits, PackLoader, PackPin, Writer};

#[cfg(target_arch = "wasm32")]
wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

struct Chunks {
    bytes: Bytes,
    key: ResourceKey,
    store: AssetStore<TestPools>,
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl HttpTransport for Chunks {
    async fn open(&self, _: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        let bytes = self.bytes.clone();
        let store = self.store.clone();
        let key = self.key.clone();
        let chunks = (0..bytes.len()).step_by(257).map(move |start| {
            if start != 0 && !store.contains_range(&key, 0..start as u64) {
                return Err(NetError::Refused("previous chunk was buffered".into()));
            }
            Ok(bytes.slice(start..bytes.len().min(start + 257)))
        });
        Ok(Response::new(Box::pin(stream::iter(chunks))))
    }
}

#[cfg_attr(target_arch = "wasm32", kithara::test(wasm))]
#[cfg_attr(not(target_arch = "wasm32"), kithara::test(tokio, flash(false)))]
async fn each_chunk_reaches_the_store_before_the_next_body_poll() {
    let limits = Limits {
        entries: 1,
        entry_bytes: 4096,
        payload_bytes: 4096,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer
        .append("asset", 4096, &[7; 4096][..])
        .expect("valid entry");
    let bytes = Bytes::from(writer.finish().expect("complete archive"));
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let url = Url::parse("https://fixture.invalid/assets.tar").expect("fixture URL");
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let loader = PackLoader::new(store.clone(), pools);
    let source = AssetSource::Remote {
        url: url.clone(),
        discriminator: None,
    };
    let key = loader.key(&source, pin).expect("pack key");
    let transport = Chunks {
        bytes,
        key,
        store,
    };
    let client = HttpClient::new_with_transport(
        NetOptions::builder().build(),
        transport,
        cancel_token(),
    );
    let config = DownloaderConfig::for_client(client);
    #[cfg(not(target_arch = "wasm32"))]
    let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
    let downloader = Downloader::new(config.build());
    let ready = loader
        .remote(&downloader, url, None, pin, limits, cancel_token())
        .await
        .expect("streaming pack");
    let mut tail = [0; 8];
    ready
        .entry("asset")
        .expect("verified payload")
        .read_at(4088, &mut tail)
        .expect("exact tail");
    assert_eq!(tail, [7; 8]);
}

#[kithara::test]
fn a_stricter_cache_limit_does_not_hide_corruption() {
    use crate::{Decoder, Error};

    let mut limits = Limits {
        entries: 1,
        entry_bytes: 512,
        payload_bytes: 512,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer.append("file", 3, &b"abc"[..]).expect("entry");
    let mut bytes = writer.finish().expect("archive");
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    limits.entry_bytes = 2;
    let scan = |bytes: &[u8]| {
        let mut decoder = Decoder::new(pin, limits)?;
        for chunk in bytes.chunks(137) {
            decoder.cached_chunk(chunk)?;
        }
        decoder.finish_cached()
    };
    assert!(matches!(scan(&bytes), Err(Error::Limit)));
    bytes[512] ^= 1;
    assert!(matches!(scan(&bytes), Err(Error::Integrity)));
}
