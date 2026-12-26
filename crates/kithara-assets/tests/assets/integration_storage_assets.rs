#![forbid(unsafe_code)]

use std::{fs, path::Path};

use kithara_assets::{
    ReadSide, ResourceKey, WriteSide,
    index::schema::{ArchivedPinsIndexFile, PinsIndexFile},
};
use kithara_platform::thread;
use kithara_test_utils::{bufpool::pools, kithara, temp_dir};

use super::support::{LiteralLayout, asset_scope, pending, read_bytes, resource, source};

fn read_pins_file(root: &Path) -> Option<Vec<String>> {
    let path = root.join("_index").join("pins.bin");
    if !path.exists() {
        return None;
    }
    let bytes = fs::read(&path).expect("pins index file should be readable if exists");
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let archived = rkyv::access::<ArchivedPinsIndexFile, rkyv::rancor::Error>(&bytes)
        .expect("pins index must be valid rkyv if exists");

    let pins_file: PinsIndexFile =
        rkyv::deserialize::<PinsIndexFile, rkyv::rancor::Error>(archived).unwrap();

    let mut pinned = Vec::new();
    for (k, v) in &pins_file.pinned {
        if *v {
            pinned.push(k.to_string());
        }
    }
    Some(pinned)
}

#[kithara::test(native, timeout(Long), hang_timeout_secs(1))]
#[case("asset-mp3-001", "media/audio.mp3", 128 * 1024)]
#[case("asset-mp3-002", "audio/song.mp3", 64 * 1024)]
#[case("asset-mp3-003", "music/track.mp3", 256 * 1024)]
fn mp3_single_file_atomic_roundtrip_with_pins_persisted(
    #[case] asset_root: &str,
    #[case] rel_path: &str,
    #[case] size: usize,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path().to_path_buf();
    let scope = asset_scope(&temp_dir, asset_root);

    let key = scope.key(&resource(rel_path)).unwrap();
    let payload: Vec<u8> = (0..size)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect();

    let writer = pending(scope.store().acquire_resource(&key, None).unwrap());

    writer.write_at(0, &payload).unwrap();
    let res = writer.commit(Some(payload.len() as u64)).unwrap();

    let mut read_back = pools().get::<u8>();
    res.read_into(&mut read_back).unwrap();
    assert_eq!(&*read_back, &payload[..]);

    if let Some(pinned) = read_pins_file(&dir) {
        assert!(
            pinned.iter().any(|v| v == asset_root),
            "mp3 asset_root {} must be pinned while resource is open if pins file exists",
            asset_root
        );
    }

    drop(res);
}

#[kithara::test(timeout(Long), hang_timeout_secs(1))]
#[case::atomic("persist-atomic-1", "media/atomic_a.bin", b"atomic data", false)]
#[case::atomic_empty("persist-atomic-empty", "media/atomic_empty.bin", b"", false)]
#[case::stream_1("persist-stream-1", "media/stream1.bin", b"stream payload", true)]
#[case::stream_2("persist-stream-2", "media/stream2.bin", b"more stream data", true)]
fn resource_persistence(
    #[case] asset_root: &str,
    #[case] rel_path: &str,
    #[case] payload: &[u8],
    #[case] streaming: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let scope = asset_scope(&temp_dir, asset_root);
    let key = scope.key(&resource(rel_path)).unwrap();

    {
        let writer = pending(scope.store().acquire_resource(&key, None).unwrap());
        writer.write_at(0, payload).unwrap();
        let res = writer.commit(Some(payload.len() as u64)).unwrap();
        if streaming {
            res.wait_range(0..payload.len() as u64).unwrap();
        }
    }

    let res = scope.store().open_resource(&key, None).unwrap();
    let data = if streaming {
        read_bytes(&res, 0, payload.len())
    } else {
        let mut buf = pools().get::<u8>();
        res.read_into(&mut buf).unwrap();
        buf.to_vec()
    };
    assert_eq!(&data, payload);
}

#[kithara::test(timeout(Long), hang_timeout_secs(1))]
fn mixed_resource_persistence_across_reopen(temp_dir: kithara_test_utils::TestTempDir) {
    let scope = asset_scope(&temp_dir, "mixed-asset");

    let atomic_key = scope.key(&resource("meta/index.json")).unwrap();
    let streaming_key = scope.key(&resource("media/data.bin")).unwrap();

    let atomic_payload = b"{\"idx\":1}".to_vec();
    let streaming_payload = b"stream-bytes-123".to_vec();

    {
        let atomic = pending(scope.store().acquire_resource(&atomic_key, None).unwrap());
        atomic.write_at(0, &atomic_payload).unwrap();
        atomic.commit(Some(atomic_payload.len() as u64)).unwrap();

        let streaming = pending(
            scope
                .store()
                .acquire_resource(&streaming_key, None)
                .unwrap(),
        );
        streaming.write_at(0, &streaming_payload).unwrap();
        let streaming = streaming
            .commit(Some(streaming_payload.len() as u64))
            .unwrap();
        streaming
            .wait_range(0..streaming_payload.len() as u64)
            .unwrap();
    }

    let atomic = scope.store().open_resource(&atomic_key, None).unwrap();
    let mut atomic_read = pools().get::<u8>();
    atomic.read_into(&mut atomic_read).unwrap();
    assert_eq!(&*atomic_read, &atomic_payload[..]);

    let streaming = scope.store().open_resource(&streaming_key, None).unwrap();
    streaming
        .wait_range(0..streaming_payload.len() as u64)
        .unwrap();
    let streaming_read = read_bytes(&streaming, 0, streaming_payload.len());
    assert_eq!(&streaming_read, &streaming_payload[..]);
}

#[kithara::test(native, timeout(Long), hang_timeout_secs(1))]
fn streaming_resource_concurrent_write_and_read_across_handles(
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let scope = asset_scope(&temp_dir, "concurrent-asset");

    let key = scope.key(&resource("media/concurrent.bin")).unwrap();
    let payload: Vec<u8> = b"concurrent streaming data".to_vec();
    let payload_len = payload.len() as u64;
    let writer_res = pending(scope.store().acquire_resource(&key, None).unwrap());

    let scope_reader = scope.clone();
    let key_reader = key.clone();
    let payload_len_reader = payload_len;
    let reader = thread::spawn(move || {
        let res = scope_reader
            .store()
            .open_resource(&key_reader, None)
            .unwrap();
        res.wait_range(0..payload_len_reader).unwrap();
        let pools = pools();
        let mut buf = pools
            .get_with_len::<u8>(usize::try_from(payload_len_reader).unwrap_or(0))
            .expect("read buffer fits the test pool budget");
        let n = res.read_at(0, &mut buf).unwrap();
        buf[..n].to_vec()
    });

    let payload_writer = payload.clone();
    let writer = thread::spawn(move || {
        writer_res.write_at(0, &payload_writer).unwrap();
        let reader = writer_res
            .commit(Some(payload_writer.len() as u64))
            .unwrap();
        reader.wait_range(0..payload_writer.len() as u64).unwrap();
    });

    let data = reader.join().unwrap();
    writer.join().unwrap();
    assert_eq!(&data, &payload);
}

#[kithara::test(native, timeout(Long), hang_timeout_secs(1))]
#[case("asset-hls-123", 3)]
#[case("asset-hls-456", 5)]
#[case("asset-hls-789", 2)]
fn hls_multi_file_streaming_and_atomic_roundtrip_with_pins_persisted(
    #[case] asset_root: &str,
    #[case] segment_count: usize,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path().to_path_buf();
    let scope = asset_scope(&temp_dir, asset_root);

    let playlist_key = scope.key(&resource("master.m3u8")).unwrap();
    let playlist_bytes = b"#EXTM3U\n#EXT-X-VERSION:7\n".to_vec();

    let playlist = pending(scope.store().acquire_resource(&playlist_key, None).unwrap());
    playlist.write_at(0, &playlist_bytes).unwrap();
    let playlist = playlist.commit(Some(playlist_bytes.len() as u64)).unwrap();
    let mut playlist_read = pools().get::<u8>();
    playlist.read_into(&mut playlist_read).unwrap();
    assert_eq!(&*playlist_read, &playlist_bytes[..]);

    let mut segments = Vec::new();
    for i in 0..segment_count.min(2) {
        let seg_key = scope
            .key(&resource(format!("segments/{:04}.m4s", i + 1)))
            .unwrap();

        let seg = pending(scope.store().acquire_resource(&seg_key, None).unwrap());
        let seg_reader = seg.reader();
        segments.push((seg, seg_reader, i));
    }

    if let Some((seg1, seg1_reader, _)) = segments.first() {
        let a = vec![0xaau8; 4096];
        let b = vec![0xbbu8; 2048];

        seg1.write_at(0, &a).unwrap();
        seg1.write_at(8192, &b).unwrap();

        seg1_reader.wait_range(0..(a.len() as u64)).unwrap();
        seg1_reader
            .wait_range(8192..(8192 + b.len() as u64))
            .unwrap();

        assert_eq!(read_bytes(seg1_reader, 0, a.len()), a);
        assert_eq!(read_bytes(seg1_reader, 8192, b.len()), b);
    }

    if let Some((seg2, seg2_reader, _)) = segments.get(1) {
        let c = vec![0xccu8; 10 * 1024];
        seg2.write_at(0, &c).unwrap();
        seg2_reader.wait_range(0..(c.len() as u64)).unwrap();
        assert_eq!(read_bytes(seg2_reader, 0, c.len()), c);
    }

    let mut committed = Vec::new();
    for (seg, _seg_reader, _) in segments {
        committed.push(seg.commit(None).unwrap());
    }

    if let Some(pinned) = read_pins_file(&dir) {
        assert!(
            pinned.iter().any(|v| v == asset_root),
            "hls asset_root must be pinned while any resource is open if pins file exists"
        );
    }

    for seg in committed {
        drop(seg);
    }
    drop(playlist);
}

#[kithara::test(timeout(Long), hang_timeout_secs(1))]
#[case("asset-test-1", "media/file1.bin")]
#[case("asset-test-2", "deep/path/to/file2.bin")]
#[case("asset-test-3", "file3.bin")]
fn atomic_resource_roundtrip_with_different_paths(
    #[case] asset_root: &str,
    #[case] rel_path: &str,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let scope = asset_scope(&temp_dir, asset_root);

    let key = scope.key(&resource(rel_path)).unwrap();
    let payload = b"test data for atomic resource".to_vec();

    let writer = pending(scope.store().acquire_resource(&key, None).unwrap());

    writer.write_at(0, &payload).unwrap();
    let res = writer.commit(Some(payload.len() as u64)).unwrap();

    let mut read_back = pools().get::<u8>();
    res.read_into(&mut read_back).unwrap();
    assert_eq!(&*read_back, &payload[..]);
}

#[kithara::test(timeout(Long), hang_timeout_secs(1))]
#[case(0, 4096, 4096)]
#[case(8192, 2048, 2048)]
#[case(16384, 10240, 10240)]
fn streaming_resource_write_read_at_different_positions(
    #[case] offset: u64,
    #[case] size: usize,
    #[case] read_size: usize,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let scope = asset_scope(&temp_dir, "streaming-test");

    let key = scope.key(&resource("data.bin")).unwrap();
    let writer = pending(scope.store().acquire_resource(&key, None).unwrap());
    let reader = writer.reader();

    let data: Vec<u8> = (0..size)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();

    writer.write_at(offset, &data).unwrap();
    reader.wait_range(offset..(offset + size as u64)).unwrap();

    let read_back = read_bytes(&reader, offset, read_size.min(size));
    assert_eq!(read_back, &data[..read_size.min(size)]);

    writer.commit(None).unwrap();
}

#[kithara::test(timeout(Long), hang_timeout_secs(1))]
#[case(2)]
#[case(3)]
#[case(5)]
fn multiple_resources_same_asset_root_independently_accessible(
    #[case] resource_count: usize,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let asset_root = "multi-resource-asset";
    let scope = asset_scope(&temp_dir, asset_root);

    let keys: Vec<ResourceKey> = (0..resource_count)
        .map(|i| {
            let rel_path = if i % 2 == 0 {
                format!("file{}.bin", i)
            } else {
                format!("subdir/file{}.bin", i)
            };
            scope.key(&resource(rel_path)).unwrap()
        })
        .collect();

    let mut resources = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        let writer = pending(scope.store().acquire_resource(key, None).unwrap());

        let data = format!("data for file {}", i).into_bytes();
        writer.write_at(0, &data).unwrap();
        let res = writer.commit(Some(data.len() as u64)).unwrap();

        resources.push((res, data));
    }

    for (res, expected_data) in resources {
        let mut read_back = pools().get::<u8>();
        res.read_into(&mut read_back).unwrap();
        assert_eq!(&*read_back, &expected_data[..]);
    }
}

#[kithara::test(
    native,
    timeout(Long),
    hang_timeout_secs(1),
    tracing("kithara_assets=debug,kithara_storage=debug")
)]
fn delete_assets_sequentially(temp_dir: kithara_test_utils::TestTempDir) {
    let root_path = temp_dir.path();

    let asset_roots = ["seq-asset-1", "seq-asset-2", "seq-asset-3", "seq-asset-4"];
    let store = asset_scope(&temp_dir, asset_roots[0]).store().clone();

    for (i, asset_root) in asset_roots.iter().enumerate() {
        let scope = store
            .scope::<LiteralLayout>(&source(asset_root))
            .expect("scope");
        assert!(
            scope.store().is_same(&store),
            "one store owns the fixture's disk root"
        );
        let key = scope.key(&resource(format!("file{}.bin", i))).unwrap();
        let writer = pending(scope.store().acquire_resource(&key, None).unwrap());
        let content = format!("content {}", i).into_bytes();
        writer.write_at(0, &content).unwrap();
        writer.commit(Some(content.len() as u64)).unwrap();
    }

    for asset_root in &asset_roots {
        assert!(
            root_path.join(asset_root).exists(),
            "{} should exist",
            asset_root
        );
    }

    for (delete_idx, asset_to_delete) in asset_roots.iter().enumerate() {
        {
            let scope = store
                .scope::<LiteralLayout>(&source(asset_to_delete))
                .expect("scope");
            scope.delete_asset().unwrap();
        }

        assert!(
            !root_path.join(asset_to_delete).exists(),
            "{} should be deleted",
            asset_to_delete
        );

        for (i, remaining) in asset_roots.iter().enumerate() {
            if i > delete_idx {
                assert!(
                    root_path.join(remaining).exists(),
                    "{} should still exist after deleting {}",
                    remaining,
                    asset_to_delete
                );
            }
        }
    }

    for asset_root in &asset_roots {
        assert!(
            !root_path.join(asset_root).exists(),
            "{} should not exist after sequential deletion",
            asset_root
        );
    }
}

#[kithara::test(native, timeout(Long), hang_timeout_secs(1))]
fn delete_nonexistent_asset_is_idempotent(temp_dir: kithara_test_utils::TestTempDir) {
    let root_path = temp_dir.path();
    let store = asset_scope(&temp_dir, "existing-asset").store().clone();

    {
        let scope = store
            .scope::<LiteralLayout>(&source("existing-asset"))
            .expect("scope");
        let key = scope.key(&resource("data.bin")).unwrap();
        let writer = pending(scope.store().acquire_resource(&key, None).unwrap());
        let data: &[u8] = b"existing data";
        writer.write_at(0, data).unwrap();
        writer.commit(Some(data.len() as u64)).unwrap();
    }

    {
        let scope = store
            .scope::<LiteralLayout>(&source("nonexistent-asset"))
            .expect("scope");
        let result = scope.delete_asset();
        assert!(result.is_ok(), "deleting non-existent asset should succeed");
    }

    assert!(
        root_path.join("existing-asset").exists(),
        "existing-asset should still exist"
    );
    {
        let scope = store
            .scope::<LiteralLayout>(&source("existing-asset"))
            .expect("scope");
        let key = scope.key(&resource("data.bin")).unwrap();
        let res = scope.store().open_resource(&key, None).unwrap();
        let mut buf = pools().get::<u8>();
        res.read_into(&mut buf).unwrap();
        assert_eq!(&*buf, b"existing data");
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use kithara_assets::{ReadSide, WriteSide};
    use kithara_test_utils::{bufpool::pools, kithara, temp_dir};

    use crate::support::{LiteralLayout, asset_scope, pending, resource, source};

    #[kithara::test(native, timeout(Long), hang_timeout_secs(1))]
    fn delete_asset_only_removes_own_directory(temp_dir: kithara_test_utils::TestTempDir) {
        let root_path = temp_dir.path();

        let asset_roots = ["asset-alpha", "asset-beta", "asset-gamma"];
        let payloads: [&[u8]; 3] = [b"alpha data", b"beta data", b"gamma data"];
        let store = asset_scope(&temp_dir, asset_roots[0]).store().clone();

        for (i, asset_root) in asset_roots.iter().enumerate() {
            let scope = store
                .scope::<LiteralLayout>(&source(asset_root))
                .expect("scope");
            assert!(
                scope.store().is_same(&store),
                "one store owns the fixture's disk root"
            );
            let key = scope.key(&resource("data.bin")).unwrap();
            let writer = pending(scope.store().acquire_resource(&key, None).unwrap());
            writer.write_at(0, payloads[i]).unwrap();
            writer.commit(Some(payloads[i].len() as u64)).unwrap();
        }

        for asset_root in &asset_roots {
            let asset_path = root_path.join(asset_root);
            assert!(
                asset_path.exists(),
                "asset directory {} should exist before deletion",
                asset_root
            );
        }

        {
            let scope = store
                .scope::<LiteralLayout>(&source("asset-beta"))
                .expect("scope");
            scope.delete_asset().unwrap();
        }

        assert!(
            !root_path.join("asset-beta").exists(),
            "asset-beta directory should be deleted"
        );

        assert!(
            root_path.join("asset-alpha").exists(),
            "asset-alpha directory should still exist"
        );
        {
            let scope = store
                .scope::<LiteralLayout>(&source("asset-alpha"))
                .expect("scope");
            let key = scope.key(&resource("data.bin")).unwrap();
            let res = scope.store().open_resource(&key, None).unwrap();
            let mut buf = pools().get::<u8>();
            res.read_into(&mut buf).unwrap();
            assert_eq!(&*buf, payloads[0], "asset-alpha data should be intact");
        }

        assert!(
            root_path.join("asset-gamma").exists(),
            "asset-gamma directory should still exist"
        );
        {
            let scope = store
                .scope::<LiteralLayout>(&source("asset-gamma"))
                .expect("scope");
            let key = scope.key(&resource("data.bin")).unwrap();
            let res = scope.store().open_resource(&key, None).unwrap();
            let mut buf = pools().get::<u8>();
            res.read_into(&mut buf).unwrap();
            assert_eq!(&*buf, payloads[2], "asset-gamma data should be intact");
        }
    }
}

#[kithara::test(native)]
fn cached_seeks_only_probe_backend_misses(temp_dir: kithara_test_utils::TestTempDir) {
    let scope = asset_scope(&temp_dir, "seek");
    let store = scope.store();
    let key = scope.key(&resource("segment.bin")).unwrap();
    let trace = kithara_test_utils::test::usdt::scope();
    assert!(store.open_resource(&key, None).is_err());
    let writer = pending(store.acquire_resource(&key, None).unwrap());
    writer.write_at(0, b"abcd").unwrap();
    drop(writer.commit(Some(4)).unwrap());

    for offset in [3, 0, 2, 1].into_iter().cycle().take(100) {
        let reader = store.open_resource(&key, None).unwrap();
        assert_eq!(
            read_bytes(&reader, offset, 1),
            [b'a' + u8::try_from(offset).unwrap()]
        );
    }
    let events = trace.events();
    drop(trace);
    let thread = thread::current().id();
    for probe in ["acquire_resource_with_ctx", "open_resource_with_ctx"] {
        let count = events
            .iter()
            .filter(|event| {
                event.target == "kithara_assets_probe"
                    && event.thread == thread
                    && event.probe == probe
            })
            .count();
        assert_eq!(count, 1, "{probe}");
    }
}
