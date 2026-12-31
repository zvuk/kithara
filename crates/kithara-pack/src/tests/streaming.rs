use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{channel::oneshot, poll, stream};
use http::{Request, Response};
use kithara_assets::{AssetSource, AssetStore, ResourceKey, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions, RetryPolicy};
use kithara_platform::sync::Arc;
use kithara_storage::StorageError;
use kithara_test_utils::{
    bufpool::{TestPools, pools, pools_with_budget},
    cancel_token, kithara,
};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    Decoder, Error, Limits, LoadError, PackLoader, PackPin, Writer, loader::acquisition::Transfer,
};

fn downloader_for(client: HttpClient) -> Downloader {
    let config = DownloaderConfig::for_client(client);
    #[cfg(not(target_arch = "wasm32"))]
    let config = config.runtime(kithara_platform::tokio::runtime::Handle::current());
    Downloader::new(config.build())
}

#[cfg(target_arch = "wasm32")]
fn assert_downloader_worker(caller_thread: u64) {
    assert!(kithara_platform::thread::is_worker_thread());
    assert_ne!(kithara_platform::thread::current_thread_id(), caller_thread);
}

#[cfg(not(target_arch = "wasm32"))]
fn assert_downloader_worker(_caller_thread: u64) {}

struct Chunks {
    bytes: Bytes,
    calls: Arc<AtomicUsize>,
    caller_thread: u64,
    key: ResourceKey,
    store: AssetStore<TestPools>,
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl HttpTransport for Chunks {
    async fn open(&self, _: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_downloader_worker(self.caller_thread);
        let bytes = self.bytes.clone();
        let store = self.store.clone();
        let key = self.key.clone();
        let chunks = (0..bytes.len()).step_by(257).map(move |start| {
            if start != 0 && !store.contains_range(&key, 0..start as u64) {
                return Err(NetError::Refused("previous chunk was buffered".into()));
            }
            Ok(bytes.slice(start..bytes.len().min(start + 257)))
        });
        let body: HttpBody = Box::pin(stream::iter(chunks));
        let response = Response::builder();
        #[cfg(target_arch = "wasm32")]
        let response = response
            .header("content-encoding", "gzip")
            .header("content-length", "128");
        Ok(response.body(body).expect("streaming response"))
    }
}

struct StreamTransport {
    chunks: Vec<Bytes>,
    declared: Option<u64>,
    calls: Arc<AtomicUsize>,
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl HttpTransport for StreamTransport {
    async fn open(&self, _: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let body: HttpBody = Box::pin(stream::iter(self.chunks.clone().into_iter().map(Ok)));
        let mut response = Response::builder();
        if let Some(length) = self.declared {
            response = response
                .header("content-encoding", "identity")
                .header("content-length", length);
        }
        Ok(response.body(body).expect("fixture response"))
    }
}

#[kithara::test(tokio, browser, flash(false))]
async fn a_follower_can_finish_while_the_first_waiter_is_idle_or_gone() {
    for retain in [true, false] {
        let (release, gate) = oneshot::channel();
        let transfer = Transfer::new(Box::pin(async move {
            gate.await.expect("release transfer");
            Err(Arc::new(LoadError::Cancelled))
        }));
        let mut first = Box::pin(transfer.wait());
        let mut follower = Box::pin(transfer.wait());
        assert!(poll!(&mut first).is_pending());
        assert!(poll!(&mut follower).is_pending());
        let retained = retain.then_some(first);
        release.send(()).expect("transfer still alive");
        let received = follower.await.expect_err("follower must advance the work");
        let cached = transfer.wait().await.expect_err("terminal result");
        assert!(Arc::ptr_eq(&received, &cached));
        if let Some(first) = retained {
            let original = first.await.expect_err("shared result");
            assert!(Arc::ptr_eq(&received, &original));
        }
    }
}

#[kithara::test(tokio, browser, flash(false))]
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
    let caller_thread = kithara_platform::thread::current_thread_id();
    let calls = Arc::new(AtomicUsize::new(0));
    let first_pools = pools();
    let store = AssetStore::builder(first_pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let loader = PackLoader::new(store.clone(), first_pools);
    let source = AssetSource::Remote {
        url: url.clone(),
        discriminator: None,
    };
    let key = loader.key(&source, pin).expect("pack key");
    let transport = Chunks {
        bytes: bytes.clone(),
        calls: calls.clone(),
        caller_thread,
        key,
        store,
    };
    let client =
        HttpClient::new_with_transport(NetOptions::builder().build(), transport, cancel_token());
    let downloader = downloader_for(client);
    let ready = loader
        .remote(&downloader, url.clone(), None, pin, limits, cancel_token())
        .await
        .expect("streaming pack");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let mut tail = [0; 8];
    let entry = ready.entry("asset").expect("verified payload");
    entry.read_at(4088, &mut tail).expect("exact tail");
    assert_eq!(tail, [7; 8]);
    assert!(matches!(
        entry.read_at(4090, &mut tail),
        Err(LoadError::Bounds)
    ));
    let warm = loader
        .remote(&downloader, url.clone(), None, pin, limits, cancel_token())
        .await
        .expect("warm memory pack");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    warm.entry("asset")
        .expect("warm payload")
        .read_at(4088, &mut tail)
        .expect("warm tail");
    assert_eq!(tail, [7; 8]);
    drop(warm);
    drop(ready);
    drop(downloader);
    let fresh_pools = pools();
    let fresh_store = AssetStore::builder(fresh_pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let fresh_loader = PackLoader::new(fresh_store.clone(), fresh_pools);
    let fresh_key = fresh_loader.key(&source, pin).expect("fresh pack key");
    let fresh_transport = Chunks {
        bytes,
        calls: calls.clone(),
        caller_thread,
        key: fresh_key,
        store: fresh_store,
    };
    let fresh_client = HttpClient::new_with_transport(
        NetOptions::builder().build(),
        fresh_transport,
        cancel_token(),
    );
    let fresh_downloader = downloader_for(fresh_client);
    let fresh_ready = fresh_loader
        .remote(&fresh_downloader, url, None, pin, limits, cancel_token())
        .await
        .expect("fresh store pack");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    fresh_ready
        .entry("asset")
        .expect("fresh payload")
        .read_at(4088, &mut tail)
        .expect("fresh tail");
    assert_eq!(tail, [7; 8]);
}

#[kithara::test(tokio, browser, flash(false))]
async fn remote_budget_failure_discards_the_staged_prefix() {
    const BUDGET: usize = 4096;
    let limits = Limits {
        entries: 1,
        entry_bytes: 8192,
        payload_bytes: 8192,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer.append("asset", 8192, &[7; 8192][..]).expect("entry");
    let bytes = Bytes::from(writer.finish().expect("archive"));
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let region = pools_with_budget(BUDGET);
    let store = AssetStore::builder(region.clone())
        .backend(StorageBackend::Memory)
        .build();
    let loader = PackLoader::new(store.clone(), region.clone());
    let url = Url::parse("https://fixture.invalid/budget.tar").expect("URL");
    let key = loader
        .key(
            &AssetSource::Remote {
                url: url.clone(),
                discriminator: None,
            },
            pin,
        )
        .expect("key");
    let calls = Arc::new(AtomicUsize::new(0));
    let transport = Chunks {
        bytes,
        calls: calls.clone(),
        caller_thread: kithara_platform::thread::current_thread_id(),
        key: key.clone(),
        store: store.clone(),
    };
    let client = HttpClient::new_with_transport(NetOptions::default(), transport, cancel_token());
    let downloader = downloader_for(client);
    let result = loader
        .remote(&downloader, url, None, pin, limits, cancel_token())
        .await;
    assert!(matches!(result, Err(LoadError::Transfer(error))
        if matches!(&*error, LoadError::Storage(StorageError::Failed(_)))));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!((512..=BUDGET).contains(&region.stats().peak_allocated_bytes));
    assert_eq!(store.final_len(&key), None);
    assert!(store.available_ranges(&key).is_empty());
    drop(region.get_with_len::<u8>(BUDGET).expect("staging released"));
}

#[kithara::test(tokio, browser, flash(false))]
async fn rejects_oversized_and_corrupt_streamed_packs_without_publishing() {
    let limits = Limits {
        entries: 1,
        entry_bytes: 2048,
        payload_bytes: 2048,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer
        .append("asset", 2048, &[5; 2048][..])
        .expect("valid entry");
    let bytes = Bytes::from(writer.finish().expect("complete archive"));
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let oversized = Bytes::from([bytes.as_ref(), &[1; 512]].concat());
    let mut corrupt_vec = bytes.to_vec();
    corrupt_vec[512] ^= 1;
    let corrupt = Bytes::from(corrupt_vec);
    let url = Url::parse("https://fixture.invalid/invalid.tar").expect("fixture URL");
    let declared = Some(pin.byte_length);
    let short = Some(pin.byte_length - 512);
    for (chunks, length, rejected_at) in [
        (vec![oversized.clone()], None, declared),
        (vec![oversized], declared, declared),
        (
            vec![bytes.clone(), Bytes::from_static(&[1; 512])],
            declared,
            declared,
        ),
        (vec![bytes], short, short),
        (vec![corrupt], None, None),
    ] {
        let region = pools();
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
            .expect("pack key");
        let calls = Arc::new(AtomicUsize::new(0));
        let transport = StreamTransport {
            chunks,
            declared: length,
            calls: calls.clone(),
        };
        let options = NetOptions::builder()
            .retry_policy(RetryPolicy::builder().max_retries(0).build())
            .build();
        let client = HttpClient::new_with_transport(options, transport, cancel_token());
        let downloader = downloader_for(client);
        let result = loader
            .remote(&downloader, url.clone(), None, pin, limits, cancel_token())
            .await;
        let Err(LoadError::Transfer(error)) = result else {
            panic!("invalid response must fail the transfer");
        };
        if let Some(cap) = rejected_at {
            assert!(
                matches!(&*error, LoadError::Network(NetError::TooLarge { bytes, limit })
                if *bytes == cap + 512 && *limit == cap)
            );
        } else {
            assert!(matches!(&*error, LoadError::Format(Error::Integrity)));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.final_len(&key), None);
        assert!(store.available_ranges(&key).is_empty());
    }
}

#[kithara::test]
fn a_stricter_cache_limit_does_not_hide_corruption() {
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
