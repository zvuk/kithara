use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheWritePolicy, DiskCodec, DiskRetentionPolicy,
    TrackScope,
};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::{TestTempDir, kithara, temp_dir};

use super::{BYTES, Chunked, Decoder, PAGE, drain};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, ChunkOutcome, SourceDiscontinuity, test_pools,
};

fn disk_cache(root: &TestTempDir, scope: &CancelScope) -> AudioCache<test_pools::TestPools> {
    let pools = test_pools::pools();
    let backend = StorageBackend::Disk {
        root: root.path().into(),
    };
    let cfg = AssetStore::builder(pools.clone())
        .backend(backend)
        .max_bytes(1_048_576)
        .max_assets(64)
        .cancel(scope.token())
        .into_config();
    let disk = AudioDisk::open(cfg, DiskRetentionPolicy::QuotaLru).expect("disk");
    let cfg = AudioCacheConfig::new(8 * BYTES, PAGE)
        .with_codec(DiskCodec::graph_f32())
        .with_disk(disk);
    AudioCache::try_new::<f32>(cfg, pools, &scope.token()).expect("cache")
}

#[kithara::test]
fn background_scan_keeps_playback_resident_and_warms_disk() {
    let root = temp_dir();
    let scope = CancelScope::new(None);
    let cache = disk_cache(&root, &scope);
    let mut play = cache
        .wrap_reader(Decoder::default(), TrackScope::new(1))
        .expect("play");
    drain(&mut play, 12);
    let key = play.key().clone();
    assert!(play.cache().contains_page(&key, 11) && !play.cache().contains_page(&key, 0));
    play.inner.fail_seeks = true;
    play.inner.fail_reads = true;
    play.seek(Duration::ZERO).expect("seek0");
    drain(&mut play, 1);
    let mut rev = [0.; 4];
    let n = play
        .read_reverse_planar(PAGE, &mut [&mut rev])
        .expect("rev");
    assert!(n == 4 && rev[0] == 63.0 && (play.inner.calls, play.inner.seeks) == (12, 0));
    let (_, cache): (_, AudioCache<_>) = play.into();
    let track = TrackScope::new(2);
    let scan = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = cache.wrap_reader(Decoder::default(), scan).expect("scan");
    drain(&mut scan, 12);
    assert!(scan.cache().contains_page(&key, 11));
    let (reader, cache): (_, AudioCache<_>) = scan.into();
    let mut playback = cache.wrap_reader(reader, track).expect("reopen");
    playback.seek(Duration::ZERO).expect("seek");
    drain(&mut playback, 1);
    assert_eq!((playback.inner.calls, playback.inner.seeks), (12, 0));
}

#[kithara::test]
fn playback_recovers_a_scan_when_the_first_packet_identifies_the_variant() {
    let root = temp_dir();
    let scope = CancelScope::new(None);
    let cache = disk_cache(&root, &scope);
    let track = TrackScope::new(4);
    let source = || Chunked {
        reported: Some(SourceDiscontinuity::new(0, Decoder::default().spec)),
        variant: Some(7),
        ..Chunked::default()
    };
    let mut scan = cache
        .wrap_reader(
            source(),
            track.with_policy(CacheWritePolicy::BackgroundScan),
        )
        .expect("scan");
    drain(&mut scan, 12);
    let key = scan.key().clone();
    let (_, cache): (_, AudioCache<_>) = scan.into();
    let mut play = cache.wrap_reader(source(), track).expect("play");
    drain(&mut play, 1);
    assert_eq!(play.key(), &key);
    play.inner.decoder.fail_reads = true;
    play.inner.decoder.fail_seeks = true;
    let ChunkOutcome::Chunk(chunk) = play.next_chunk().expect("warmed packet") else {
        panic!("missing scanned page");
    };
    assert_eq!(
        (chunk.meta.variant_index, chunk.meta.frame_offset),
        (Some(7), 64)
    );
    assert_eq!(&chunk.samples[..4], &[64., -64., 65., -65.]);
    assert_eq!((play.inner.decoder.calls, play.inner.decoder.seeks), (1, 0));
}

#[kithara::test]
#[case::same_revision(Some(0))]
#[case::changed_revision(Some(1))]
#[case::unreported(None)]
fn packet_scan_requires_the_same_reported_revision(#[case] revision: Option<u64>) {
    let root = temp_dir();
    let scope = CancelScope::new(None);
    let cache = disk_cache(&root, &scope);
    let track = TrackScope::new(3);
    let source = Chunked {
        reported: Some(SourceDiscontinuity::new(0, Decoder::default().spec)),
        ..Chunked::default()
    };
    let mut scan = cache
        .wrap_reader(source, track.with_policy(CacheWritePolicy::BackgroundScan))
        .expect("packet scan");
    drain(&mut scan, 12);
    assert!(!scan.cache().contains_page(scan.key(), 0));
    let (mut source, cache): (_, AudioCache<_>) = scan.into();
    let hit = revision == Some(0);
    source.reported = revision.map(|id| SourceDiscontinuity::new(id, source.decoder.spec));
    source.decoder.revision = revision.unwrap_or(0);
    source.decoder.fail_seeks = hit;
    source.decoder.fail_reads = hit;
    source.decoder.offset = 1_000.;
    let mut play = cache.wrap_reader(source, track).expect("packet playback");
    play.seek(Duration::ZERO).expect("disk seek");
    let ChunkOutcome::Chunk(chunk) = play.next_chunk().expect("packet") else {
        panic!("missing disk packet");
    };
    if !hit {
        assert_eq!(&chunk.samples[..4], &[1_000., -1_000., 1_001., -1_001.]);
        assert_eq!(
            (play.inner.decoder.calls, play.inner.decoder.seeks),
            (13, 1)
        );
        return;
    }
    assert_eq!(
        (
            chunk.meta.frame_offset,
            chunk.meta.lane_frame,
            chunk.frames()
        ),
        (0, 0, PAGE)
    );
    assert_eq!(&chunk.samples[..4], &[0., 0., 1., -1.]);
    drain(&mut play, 1);
    assert_eq!(
        (play.inner.decoder.calls, play.inner.decoder.seeks),
        (12, 0)
    );
}
