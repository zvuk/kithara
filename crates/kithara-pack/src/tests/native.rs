use std::{
    fs::File,
    io::Read,
    sync::atomic::{AtomicUsize, Ordering},
};

use axum::{Router, http::StatusCode, routing::get};
use bytes::Bytes;
use futures::{FutureExt, join, poll};
use kithara_assets::{
    AcquisitionResult, AssetSource, AssetStore, ReadSide, StorageBackend, WriteSide,
};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpClient, NetOptions, RetryPolicy};
use kithara_platform::{
    sync::{Arc, Notify},
    tokio::runtime::Handle,
};
use kithara_test_utils::{
    TestHttpServer,
    bufpool::{TestPools, pools, pools_with_budget},
    cancel_token, kithara,
};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use crate::{
    Decoder, Error, Limits, LoadError, PackLoader, PackPin, Writer,
    loader::{Completion, Waiter},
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
    assert!(
        loader
            .local(&path, pin, LIMITS, cancel_token())
            .await
            .is_err()
    );
    assert_eq!(loader.store.final_len(&key), None);
    assert!(pools.stats().peak_allocated_bytes <= 4096);
}

#[kithara::test(tokio, flash(false), timeout(Long))]
#[case::shared(true)]
#[case::last(false)]
async fn cancellation_releases_only_the_callers_interest(#[case] shared: bool) {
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
    let loader = loader(StorageBackend::Memory);
    let downloader = downloader();
    let open = |cancel| loader.remote(&downloader, url.clone(), None, pin, LIMITS, cancel);
    let cancel = cancel_token();
    let mut first = Box::pin(open(cancel.clone()));
    assert!(poll!(&mut first).is_pending());
    started.notified().await;
    let mut second = Box::pin(open(cancel_token()));
    if shared {
        assert!(poll!(&mut second).is_pending());
    }
    cancel.cancel();
    assert!(matches!(first.await, Err(LoadError::Cancelled)));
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
        let route = get(move || {
            let body = body.clone();
            async move { body }
        });
        let server = TestHttpServer::new(Router::new().route("/pack", route)).await;
        let result = loader
            .remote(
                &downloader,
                server.url("/pack"),
                None,
                pin,
                LIMITS,
                cancel_token(),
            )
            .await;
        assert!(result.is_err());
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
    let completion: Completion = async { Err(Arc::new(LoadError::Cancelled)) }.boxed();
    let transfer = completion.shared();
    let weak = transfer.downgrade().expect("active");
    let waiter = Waiter {
        store: loader.store.clone(),
        runtime: Handle::current(),
        transfer: Some(transfer.clone()),
        key: key.clone(),
    };
    let joined = loader
        .store
        .with_resource_transaction(&key, || async move {
            assert!(transfer.await.is_err());
            kithara_platform::thread::spawn(move || drop(waiter))
                .join()
                .expect("release outside the runtime");
            weak.upgrade().expect("attached before owner release").await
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
    std::fs::OpenOptions::new()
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
    let mut file = File::open(&path).expect("read source");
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
    std::fs::OpenOptions::new()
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
