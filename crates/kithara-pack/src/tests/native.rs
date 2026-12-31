use std::{
    convert::Infallible,
    fs::{File, OpenOptions},
    io::Read,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Response, StatusCode, header::CONTENT_LENGTH},
    routing::get,
};
use bytes::Bytes;
use futures::{FutureExt, join, poll, stream};
use kithara_assets::{
    AcquisitionResult, AssetSource, AssetStore, ReadSide, StorageBackend, WriteSide,
};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions, RetryPolicy};
use kithara_platform::{
    sync::{Arc, Notify},
    tokio::{self, runtime::Handle},
};
use kithara_storage::snapshot::SnapshotReader;
use kithara_test_utils::{
    TestHttpServer,
    bufpool::{TestPools, pools, pools_with_budget},
    cancel_token, kithara,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use crate::{
    Decoder, Error, Limits, LoadError, PackLoader, PackPin, ReadyPack, Writer,
    loader::acquisition::{Transfer, Waiter},
    transfer::Stage,
};

const LIMITS: Limits = Limits {
    entries: 2,
    entry_bytes: 8192,
    payload_bytes: 8192,
};

fn archive(payload: &[u8]) -> (Bytes, PackPin) {
    let mut writer = Writer::new(Vec::new(), LIMITS);
    writer
        .append("asset", payload.len() as u64, payload)
        .expect("asset");
    writer.append("empty", 0, &[][..]).expect("empty entry");
    let bytes = Bytes::from(writer.finish().expect("archive"));
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    (bytes, pin)
}

fn loader(backend: StorageBackend) -> PackLoader<TestPools> {
    let pools = pools();
    let store = AssetStore::builder(pools.clone()).backend(backend).build();
    PackLoader::new(store, pools)
}

fn downloader() -> Downloader {
    let options = NetOptions::builder()
        .retry_policy(RetryPolicy::builder().max_retries(0).build())
        .build();
    let client = HttpClient::new(options, pools(), cancel_token());
    Downloader::new(
        DownloaderConfig::for_client(client)
            .runtime(Handle::current())
            .build(),
    )
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn local_versions_are_immutable_and_reads_are_exact() {
    let dir = tempdir().expect("directory");
    let path = dir.path().join("input.tar");
    let (a, first) = archive(b"first");
    let (b, second) = archive(b"other");
    let loader = loader(StorageBackend::Memory);
    std::fs::write(&path, a).expect("first version");
    let old = loader
        .local(&path, first, LIMITS, cancel_token())
        .await
        .expect("snapshot");
    std::fs::write(&path, b).expect("second version");
    let new = loader
        .local(&path, second, LIMITS, cancel_token())
        .await
        .expect("update");
    let mut bytes = [0; 5];
    let entry = old.entry("asset").expect("old entry");
    entry.read_at(0, &mut bytes).expect("old bytes");
    assert_eq!(&bytes, b"first");
    assert!(matches!(
        entry.read_at(1, &mut bytes),
        Err(LoadError::Bounds)
    ));
    assert!(matches!(
        entry.read_at(u64::MAX, &mut bytes),
        Err(LoadError::Bounds)
    ));
    assert_eq!(&bytes, b"first");
    entry.read_at(5, &mut []).expect("end");
    assert!(entry.read_at(6, &mut []).is_err());
    assert!(old.entry("empty").expect("empty").is_empty());
    assert!(old.entry("../asset").is_none());
    new.entry("asset")
        .expect("new entry")
        .read_at(0, &mut bytes)
        .expect("new bytes");
    assert_eq!(&bytes, b"other");
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn disk_snapshot_survives_reopen_without_the_source() {
    let dir = tempdir().expect("directory");
    let path = dir.path().join("input.tar");
    let (bytes, pin) = archive(b"disk");
    std::fs::write(&path, bytes).expect("input");
    let disk = || StorageBackend::Disk {
        root: dir.path().join("store"),
    };
    {
        let loader = loader(disk());
        loader
            .local(&path, pin, LIMITS, cancel_token())
            .await
            .expect("cold");
        assert!(loader.store.close().changed().await.is_err());
    }
    std::fs::remove_file(&path).expect("remove source");
    let ready = loader(disk())
        .local(&path, pin, LIMITS, cancel_token())
        .await
        .expect("warm");
    let mut bytes = [0; 4];
    ready
        .entry("asset")
        .expect("entry")
        .read_at(0, &mut bytes)
        .expect("snapshot");
    assert_eq!(&bytes, b"disk");
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn failed_budget_does_not_publish_a_snapshot() {
    let dir = tempdir().expect("directory");
    let path = dir.path().join("input.tar");
    let (bytes, pin) = archive(&[0; 8192]);
    std::fs::write(&path, bytes).expect("input");
    let pools = pools_with_budget(4096);
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let loader = PackLoader::new(store, pools.clone());
    let key = loader
        .key(&AssetSource::Local { path: path.clone() }, pin)
        .expect("key");
    let result = loader.local(&path, pin, LIMITS, cancel_token()).await;
    assert!(matches!(result, Err(LoadError::Transfer(error))
        if matches!(&*error, LoadError::Budget(_))));
    assert_eq!(loader.store.final_len(&key), None);
    assert!(pools.stats().peak_allocated_bytes <= 4096);
}

#[kithara::test(tokio, flash(false), timeout(Long))]
#[case::shared(true, false)]
#[case::last(false, false)]
#[case::disk_shared(true, true)]
#[case::disk_last(false, true)]
async fn cancellation_releases_only_the_callers_interest(#[case] shared: bool, #[case] disk: bool) {
    let (bytes, pin) = archive(b"shared");
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::default());
    let release = Arc::new(Notify::default());
    let route = get({
        let calls = calls.clone();
        let started = started.clone();
        let release = release.clone();
        move || {
            let bytes = bytes.clone();
            let release = release.clone();
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            started.notify_one();
            async move {
                if first {
                    release.notified().await;
                }
                bytes
            }
        }
    });
    let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
    let url = server.url("/pack");
    let dir = tempdir().expect("store root");
    let loader = loader(if disk {
        StorageBackend::Disk {
            root: dir.path().into(),
        }
    } else {
        StorageBackend::Memory
    });
    let downloader = downloader();
    let open = |cancel| loader.remote(&downloader, url.clone(), None, pin, LIMITS, cancel);
    let key = loader
        .key(
            &AssetSource::Remote {
                url: url.clone(),
                discriminator: None,
            },
            pin,
        )
        .expect("key");
    let cancel = cancel_token();
    let mut first = Box::pin(open(cancel.clone()));
    tokio::select! {
        () = started.notified() => {}
        _ = &mut first => panic!("open completed before the server released its body"),
    }
    let mut second = Box::pin(open(cancel_token()));
    if shared {
        assert!(poll!(&mut second).is_pending());
    }
    cancel.cancel();
    assert!(matches!(first.await, Err(LoadError::Cancelled)));
    if !shared {
        assert_eq!(loader.store.final_len(&key), None);
    }
    release.notify_one();
    let ready = second.await.expect("remaining waiter");
    let (warm, again) = join!(open(cancel_token()), open(cancel_token()));
    assert_eq!(
        warm.expect("warm").directory().pin(),
        ready.directory().pin()
    );
    assert_eq!(again.expect("again").directory().pin(), pin);
    assert_eq!(calls.load(Ordering::SeqCst), if shared { 1 } else { 2 });
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn a_corrupt_hit_is_retired_without_a_request() {
    let (bytes, pin) = archive(b"right");
    let (wrong, _) = archive(b"wrong");
    let (other_bytes, other_pin) = archive(b"other");
    let calls = Arc::new(AtomicUsize::new(0));
    let route = get({
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let bytes = bytes.clone();
            async move { bytes }
        }
    });
    let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
    let url = server.url("/pack");
    let loader = loader(StorageBackend::Memory);
    let source = AssetSource::Remote {
        url: url.clone(),
        discriminator: None,
    };
    let other_key = loader.key(&source, other_pin).expect("other key");
    let AcquisitionResult::Pending(other_writer) = loader
        .store
        .acquire_resource(&other_key, None)
        .expect("fresh other key")
    else {
        panic!("fresh other key");
    };
    other_writer.write_at(0, &other_bytes).expect("seed other");
    other_writer
        .commit(Some(other_pin.byte_length))
        .expect("commit other");
    let key = loader.key(&source, pin).expect("key");
    let AcquisitionResult::Pending(writer) =
        loader.store.acquire_resource(&key, None).expect("miss")
    else {
        panic!("fresh key");
    };
    writer.write_at(0, &wrong).expect("seed");
    writer.commit(Some(pin.byte_length)).expect("commit");
    let downloader = downloader();
    let open = || loader.remote(&downloader, url.clone(), None, pin, LIMITS, cancel_token());
    assert!(open().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let other = loader
        .remote(
            &downloader,
            url.clone(),
            None,
            other_pin,
            LIMITS,
            cancel_token(),
        )
        .await
        .expect("other version stays usable");
    let mut other_buf = [0; 5];
    other
        .entry("asset")
        .expect("other entry")
        .read_at(0, &mut other_buf)
        .expect("other bytes");
    assert_eq!(&other_buf, b"other");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    open().await.expect("explicit retry");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn rejects_changed_truncated_and_oversized_responses() {
    let (bytes, pin) = archive(b"right");
    let (wrong, _) = archive(b"wrong");
    let truncated = bytes.slice(..bytes.len() - 1);
    let oversized = Bytes::from([bytes.as_ref(), &[1]].concat());
    let downloader = downloader();
    let loader = loader(StorageBackend::Memory);
    for body in [wrong, truncated, oversized] {
        let calls = Arc::new(AtomicUsize::new(0));
        let route = get({
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { body }
            }
        });
        let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
        let url = server.url("/pack");
        let key = loader
            .key(
                &AssetSource::Remote {
                    url: url.clone(),
                    discriminator: None,
                },
                pin,
            )
            .expect("key");
        let result = loader
            .remote(&downloader, url, None, pin, LIMITS, cancel_token())
            .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(loader.store.final_len(&key), None);
    }
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn an_attachment_keeps_the_transfer_across_owner_release() {
    let loader = loader(StorageBackend::Memory);
    let source = AssetSource::Local {
        path: tempdir().expect("directory").path().join("input.tar"),
    };
    let (_, pin) = archive(b"payload");
    let key = loader.key(&source, pin).expect("key");
    let transfer = Arc::new(Transfer::new(
        async { Err(Arc::new(LoadError::Cancelled)) }.boxed(),
    ));
    let weak = Arc::downgrade(&transfer);
    let waiter = Waiter {
        store: loader.store.clone(),
        runtime: Handle::current(),
        transfer: Some(transfer.clone()),
        key: key.clone(),
    };
    let joined = loader
        .store
        .with_resource_transaction(&key, || async move {
            assert!(transfer.wait().await.is_err());
            drop(transfer);
            kithara_platform::thread::spawn(move || drop(waiter))
                .join()
                .expect("release outside the runtime");
            weak.upgrade()
                .expect("attached before owner release")
                .wait()
                .await
        })
        .await;
    assert!(matches!(joined, Err(error) if matches!(*error, LoadError::Cancelled)));
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn a_truncated_disk_hit_cannot_reload_the_local_source() {
    let dir = tempdir().expect("directory");
    let path = dir.path().join("input.tar");
    let (bytes, pin) = archive(b"intact");
    std::fs::write(&path, bytes).expect("source");
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: dir.path().join("store"),
        })
        .cache_capacity(std::num::NonZeroUsize::MIN)
        .build();
    let loader = PackLoader::new(store, pools);
    let ready = loader
        .local(&path, pin, LIMITS, cancel_token())
        .await
        .expect("snapshot");
    let snapshot = ready.reader.path().expect("disk backing").to_owned();
    drop(ready);
    let other = dir.path().join("other.tar");
    std::fs::copy(&path, &other).expect("second source");
    loader
        .local(&other, pin, LIMITS, cancel_token())
        .await
        .expect("displace first handle");
    OpenOptions::new()
        .write(true)
        .open(snapshot)
        .expect("snapshot file")
        .set_len(512)
        .expect("truncate");
    assert!(matches!(
        loader.local(&path, pin, LIMITS, cancel_token()).await,
        Err(LoadError::Format(Error::Integrity))
    ));
    loader
        .local(&path, pin, LIMITS, cancel_token())
        .await
        .expect("explicit retry");
}

#[kithara::test]
fn truncation_between_source_reads_returns_integrity_failure() {
    let dir = tempdir().expect("directory");
    let path = dir.path().join("input.tar");
    let (bytes, pin) = archive(&[42; 1024]);
    std::fs::write(&path, bytes).expect("source");
    let mut file = SnapshotReader::open(&path)
        .expect("read source")
        .expect("regular source");
    let stage = Stage::new(Decoder::new(pin, LIMITS).expect("pin"), None);
    let result = PackLoader::<TestPools>::read_chunks(
        &pools(),
        pin,
        &cancel_token(),
        stage,
        |offset, buffer| {
            if offset != 0 {
                drop(File::create(&path)?);
            }
            Ok(file.read(&mut buffer[..512])?)
        },
    );
    assert!(matches!(result, Err(LoadError::Format(Error::Integrity))));
}

#[kithara::test]
fn growth_after_open_cannot_extend_the_snapshot() {
    let dir = tempdir().expect("directory");
    let path = dir.path().join("input.tar");
    std::fs::write(&path, b"abcd").expect("source");
    let mut source = SnapshotReader::open(&path)
        .expect("open")
        .expect("regular source");
    OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("writer")
        .set_len(8)
        .expect("grow");
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).expect("bounded read");
    assert_eq!(bytes, b"abcd");
    assert!(!source.finish().expect("extent"));
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn a_truncated_snapshot_after_restart_fails_before_network_access() {
    let dir = tempdir().expect("store root");
    let disk = || StorageBackend::Disk {
        root: dir.path().into(),
    };
    let (bytes, pin) = archive(b"intact");
    let calls = Arc::new(AtomicUsize::new(0));
    let route = get({
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let bytes = bytes.clone();
            async move { bytes }
        }
    });
    let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
    let url = server.url("/pack");
    let downloader = downloader();
    let first = loader(disk());
    let ready = first
        .remote(&downloader, url.clone(), None, pin, LIMITS, cancel_token())
        .await
        .expect("cold open");
    let path = ready.reader.path().expect("disk snapshot").to_owned();
    drop(ready);
    assert!(first.store.close().changed().await.is_err());
    OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("committed snapshot")
        .set_len(512)
        .expect("damage snapshot");
    let reopened = loader(disk());
    let open = || reopened.remote(&downloader, url.clone(), None, pin, LIMITS, cancel_token());
    assert!(matches!(
        open().await,
        Err(LoadError::Format(Error::Integrity))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!path.try_exists().expect("snapshot retired"));
    open().await.expect("explicit retry");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn shared_status_errors_omit_the_signed_url_and_response_body() {
    let route = get(|| async { (StatusCode::FORBIDDEN, "private-response") });
    let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
    let (_, pin) = archive(b"content");
    let result = loader(StorageBackend::Memory)
        .remote(
            &downloader(),
            server.url("/pack?token=private-query"),
            None,
            pin,
            LIMITS,
            cancel_token(),
        )
        .await;
    let Err(error) = result else {
        panic!("HTTP failure must reject the pack");
    };
    let diagnostic = format!("{error} {error:?}");
    assert!(diagnostic.contains("403"));
    assert!(!diagnostic.contains("private-query"));
    assert!(!diagnostic.contains("private-response"));
}

#[kithara::test(tokio, flash(false))]
async fn directories_cannot_supply_a_local_snapshot() {
    let dir = tempdir().expect("directory");
    let (_, pin) = archive(b"file");
    let result = loader(StorageBackend::Memory)
        .local(dir.path(), pin, LIMITS, cancel_token())
        .await;
    assert!(matches!(
        result,
        Err(LoadError::Transfer(error)) if matches!(&*error, LoadError::Format(Error::Invalid(_)))
    ));
}

fn assert_entry_bytes(pack: &ReadyPack<TestPools>, expected: &[u8]) {
    let mut buf = vec![0; expected.len()];
    pack.entry("asset")
        .expect("entry")
        .read_at(0, &mut buf)
        .expect("bytes");
    assert_eq!(buf.as_slice(), expected);
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn http_cold_warm_concurrent_and_independent_versions() {
    let (v1_bytes, v1_pin) = archive(b"ver1");
    let (v2_bytes, v2_pin) = archive(b"ver2");
    let calls = Arc::new(AtomicUsize::new(0));
    let phase = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::default());
    let release = Arc::new(Notify::default());
    let route = get({
        let calls = calls.clone();
        let phase = phase.clone();
        let started = started.clone();
        let release = release.clone();
        move || {
            let current_call = calls.fetch_add(1, Ordering::SeqCst);
            let body = if phase.load(Ordering::SeqCst) == 0 {
                v1_bytes.clone()
            } else {
                v2_bytes.clone()
            };
            let release = release.clone();
            if current_call == 0 {
                started.notify_one();
            }
            async move {
                if current_call == 0 {
                    release.notified().await;
                }
                body
            }
        }
    });
    let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
    let url = server.url("/pack");
    let dir = tempdir().expect("store directory");
    let disk = || StorageBackend::Disk {
        root: dir.path().join("store"),
    };
    let first_loader = loader(disk());
    let downloader = downloader();
    let mut first = Box::pin(first_loader.remote(
        &downloader,
        url.clone(),
        None,
        v1_pin,
        LIMITS,
        cancel_token(),
    ));
    tokio::select! {
        () = started.notified() => {}
        _ = &mut first => panic!("open completed before the server released its body"),
    }
    let mut second =
        Box::pin(first_loader.remote(&downloader, url, None, v1_pin, LIMITS, cancel_token()));
    assert!(poll!(&mut second).is_pending());
    release.notify_one();
    let (first_result, second_result) = join!(first, second);
    let first_pack = first_result.expect("first open");
    let second_pack = second_result.expect("second open");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let first_path = first_pack.reader.path().expect("disk path").to_owned();
    assert_eq!(second_pack.reader.path(), Some(first_path.as_path()));
    assert_entry_bytes(&first_pack, b"ver1");
    assert_entry_bytes(&second_pack, b"ver1");
    let open = || {
        first_loader.remote(
            &downloader,
            server.url("/pack?sig=warm"),
            None,
            v1_pin,
            LIMITS,
            cancel_token(),
        )
    };
    let mut idle = Box::pin(open());
    let early = idle.as_mut().now_or_never();
    let warm = open().await.expect("independent warm open");
    let original = match early {
        Some(result) => result,
        None => idle.as_mut().await,
    }
    .expect("retained warm open");
    drop(idle);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_entry_bytes(&warm, b"ver1");
    assert_entry_bytes(&original, b"ver1");
    drop(original);
    drop(warm);
    drop(second_pack);
    drop(first_pack);
    assert!(first_loader.store.close().changed().await.is_err());
    let reopened = loader(disk());
    let reopened_v1 = reopened
        .remote(
            &downloader,
            server.url("/pack?sig=reopen"),
            None,
            v1_pin,
            LIMITS,
            cancel_token(),
        )
        .await
        .expect("reopened v1");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_entry_bytes(&reopened_v1, b"ver1");
    phase.store(1, Ordering::SeqCst);
    let v2 = reopened
        .remote(
            &downloader,
            server.url("/pack?sig=new"),
            None,
            v2_pin,
            LIMITS,
            cancel_token(),
        )
        .await
        .expect("v2 open");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_entry_bytes(&v2, b"ver2");
    assert_entry_bytes(&reopened_v1, b"ver1");
    let cached_v1 = reopened
        .remote(
            &downloader,
            server.url("/pack?sig=still-v1"),
            None,
            v1_pin,
            LIMITS,
            cancel_token(),
        )
        .await
        .expect("v1 stays cached");
    assert_entry_bytes(&cached_v1, b"ver1");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let tenant_v2 = reopened
        .remote(
            &downloader,
            server.url("/pack?sig=tenant"),
            Some("tenant-b".to_owned()),
            v2_pin,
            LIMITS,
            cancel_token(),
        )
        .await
        .expect("distinct security namespace");
    assert_entry_bytes(&tenant_v2, b"ver2");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

struct DeclaredTooLargeTransport {
    calls: Arc<AtomicUsize>,
    body_polled: Arc<AtomicBool>,
    declared_len: u64,
}

#[async_trait]
impl HttpTransport for DeclaredTooLargeTransport {
    async fn open(&self, _: http::Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let body_polled = self.body_polled.clone();
        let body: HttpBody = Box::pin(stream::once(async move {
            body_polled.store(true, Ordering::SeqCst);
            Ok(Bytes::from_static(b"unexpected"))
        }));
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, self.declared_len.to_string())
            .body(body)
            .expect("response"))
    }
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn chunked_responses_enforce_exact_pin_without_publishing() {
    let (bytes, pin) = archive(b"chunked-body");
    let downloader = downloader();
    let loader = loader(StorageBackend::Memory);
    let chunked_response = |payload: Bytes| {
        let chunks: Vec<Result<Bytes, Infallible>> = (0..payload.len())
            .step_by(257)
            .map(|start| Ok(payload.slice(start..payload.len().min(start + 257))))
            .collect();
        Body::from_stream(stream::iter(chunks))
    };
    let valid_calls = Arc::new(AtomicUsize::new(0));
    let valid_server = TestHttpServer::new(Router::new().route(
        "/pack",
        get({
            let valid_calls = valid_calls.clone();
            let bytes = bytes.clone();
            move || {
                valid_calls.fetch_add(1, Ordering::SeqCst);
                let body = chunked_response(bytes.clone());
                async move { body }
            }
        }),
    ))
    .await;
    let valid_ready = loader
        .remote(
            &downloader,
            valid_server.url("/pack"),
            None,
            pin,
            LIMITS,
            cancel_token(),
        )
        .await
        .expect("chunked valid pack");
    assert_entry_bytes(&valid_ready, b"chunked-body");
    assert_eq!(valid_calls.load(Ordering::SeqCst), 1);
    let truncated = bytes.slice(..bytes.len() - 1);
    let oversized = Bytes::from([bytes.as_ref(), &[1; 512]].concat());
    for (invalid, excess) in [(truncated, false), (oversized, true)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let server = TestHttpServer::new(Router::new().route(
            "/pack",
            get({
                let calls = calls.clone();
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let body = chunked_response(invalid.clone());
                    async move { body }
                }
            }),
        ))
        .await;
        let url = server.url("/pack");
        let key = loader
            .key(
                &AssetSource::Remote {
                    url: url.clone(),
                    discriminator: None,
                },
                pin,
            )
            .expect("key");
        let result = loader
            .remote(&downloader, url, None, pin, LIMITS, cancel_token())
            .await;
        let Err(LoadError::Transfer(error)) = result else {
            panic!("invalid chunked body must fail the transfer");
        };
        if excess {
            assert!(
                matches!(&*error, LoadError::Network(NetError::TooLarge { limit, .. })
                if *limit == pin.byte_length)
            );
        } else {
            assert!(matches!(&*error, LoadError::Format(Error::Integrity)));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(loader.store.final_len(&key), None);
        assert!(loader.store.available_ranges(&key).is_empty());
    }
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn declared_oversized_content_length_rejects_before_body_and_without_publishing() {
    let (_, pin) = archive(b"chunked-body");
    let declared_len = pin.byte_length + 512;
    let downloader = downloader();
    let loader = loader(StorageBackend::Memory);
    let declared_calls = Arc::new(AtomicUsize::new(0));
    let declared_server = TestHttpServer::new(Router::new().route(
        "/pack",
        get({
            let declared_calls = declared_calls.clone();
            move || {
                declared_calls.fetch_add(1, Ordering::SeqCst);
                let len = usize::try_from(declared_len).expect("bounded");
                async move {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_LENGTH, declared_len.to_string())
                        .body(Body::from(vec![0; len]))
                        .expect("response")
                }
            }
        }),
    ))
    .await;
    let declared_url = declared_server.url("/pack");
    let declared_key = loader
        .key(
            &AssetSource::Remote {
                url: declared_url.clone(),
                discriminator: None,
            },
            pin,
        )
        .expect("declared key");
    let declared_result = loader
        .remote(&downloader, declared_url, None, pin, LIMITS, cancel_token())
        .await;
    assert!(matches!(
        declared_result,
        Err(LoadError::Transfer(ref error))
            if matches!(
                error.as_ref(),
                LoadError::Network(NetError::TooLarge { bytes, limit })
                    if *bytes == declared_len && *limit == pin.byte_length
            )
    ));
    assert_eq!(declared_calls.load(Ordering::SeqCst), 1);
    assert_eq!(loader.store.final_len(&declared_key), None);
    let transport_calls = Arc::new(AtomicUsize::new(0));
    let body_polled = Arc::new(AtomicBool::new(false));
    let options = NetOptions::builder()
        .retry_policy(RetryPolicy::builder().max_retries(0).build())
        .build();
    let client = HttpClient::new_with_transport(
        options,
        DeclaredTooLargeTransport {
            calls: transport_calls.clone(),
            body_polled: body_polled.clone(),
            declared_len,
        },
        cancel_token(),
    );
    let transport_downloader = Downloader::new(
        DownloaderConfig::for_client(client)
            .runtime(Handle::current())
            .build(),
    );
    let transport_url = declared_server.url("/declared-too-large");
    let transport_key = loader
        .key(
            &AssetSource::Remote {
                url: transport_url.clone(),
                discriminator: None,
            },
            pin,
        )
        .expect("transport key");
    let transport_result = loader
        .remote(
            &transport_downloader,
            transport_url,
            None,
            pin,
            LIMITS,
            cancel_token(),
        )
        .await;
    assert!(matches!(
        transport_result,
        Err(LoadError::Transfer(ref error))
            if matches!(
                error.as_ref(),
                LoadError::Network(NetError::TooLarge { bytes, limit })
                    if *bytes == declared_len && *limit == pin.byte_length
            )
    ));
    assert_eq!(transport_calls.load(Ordering::SeqCst), 1);
    assert!(!body_polled.load(Ordering::SeqCst));
    assert_eq!(loader.store.final_len(&transport_key), None);
}

#[kithara::test(tokio, flash(false), timeout(Long))]
async fn disk_acquisition_keeps_parser_pool_retention_below_archive_size() {
    const PAYLOAD_BYTES: usize = 64 * 1024;
    const POOL_BUDGET: usize = 32 * 1024;
    let big_limits = Limits {
        entries: 1,
        entry_bytes: PAYLOAD_BYTES as u64,
        payload_bytes: PAYLOAD_BYTES as u64,
    };
    let expected = vec![9; PAYLOAD_BYTES];
    let mut writer = Writer::new(Vec::new(), big_limits);
    writer
        .append("big", PAYLOAD_BYTES as u64, expected.as_slice())
        .expect("big entry");
    let bytes = Bytes::from(writer.finish().expect("big archive"));
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let route = get(move || {
        let bytes = bytes.clone();
        async move { bytes }
    });
    let server = TestHttpServer::new(Router::new().route("/big", route)).await;
    let url = server.url("/big");
    let downloader = downloader();
    let dir = tempdir().expect("store directory");
    let disk_pools = pools_with_budget(POOL_BUDGET);
    let disk = || StorageBackend::Disk {
        root: dir.path().join("store"),
    };
    let store = AssetStore::builder(disk_pools.clone())
        .backend(disk())
        .build();
    let loader = PackLoader::new(store, disk_pools.clone());
    let cold = loader
        .remote(
            &downloader,
            url.clone(),
            None,
            pin,
            big_limits,
            cancel_token(),
        )
        .await
        .expect("cold disk pack");
    let mut actual = vec![0; PAYLOAD_BYTES];
    cold.entry("big")
        .expect("cold entry")
        .read_at(0, &mut actual)
        .expect("cold read");
    assert_eq!(actual, expected);
    let warm = loader
        .remote(
            &downloader,
            url.clone(),
            None,
            pin,
            big_limits,
            cancel_token(),
        )
        .await
        .expect("warm disk pack");
    actual.fill(0);
    warm.entry("big")
        .expect("warm entry")
        .read_at(0, &mut actual)
        .expect("warm read");
    assert_eq!(actual, expected);
    drop(warm);
    drop(cold);
    assert!(loader.store.close().changed().await.is_err());
    let reopened_store = AssetStore::builder(disk_pools.clone())
        .backend(disk())
        .build();
    let reopened = PackLoader::new(reopened_store, disk_pools.clone());
    let reopened_pack = reopened
        .remote(
            &downloader,
            url.clone(),
            None,
            pin,
            big_limits,
            cancel_token(),
        )
        .await
        .expect("reopened disk pack");
    actual.fill(0);
    reopened_pack
        .entry("big")
        .expect("reopened entry")
        .read_at(0, &mut actual)
        .expect("reopened read");
    assert_eq!(actual, expected);
    let peak = disk_pools.stats().peak_allocated_bytes;
    assert!(peak <= POOL_BUDGET);
    assert!(peak < usize::try_from(pin.byte_length).expect("bounded"));
    let mem_pools = pools_with_budget(4096);
    let mem_store = AssetStore::builder(mem_pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let mem_loader = PackLoader::new(mem_store.clone(), mem_pools.clone());
    let mem_key = mem_loader
        .key(
            &AssetSource::Remote {
                url: url.clone(),
                discriminator: None,
            },
            pin,
        )
        .expect("mem key");
    let mem_result = mem_loader
        .remote(&downloader, url, None, pin, big_limits, cancel_token())
        .await;
    assert!(mem_result.is_err());
    assert_eq!(mem_store.final_len(&mem_key), None);
    assert!(mem_pools.stats().peak_allocated_bytes <= 4096);
}
