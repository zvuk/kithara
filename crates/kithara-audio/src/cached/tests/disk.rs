use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheWritePolicy, DiskCodec, DiskRetentionPolicy,
    TrackScope,
};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::{TestTempDir, kithara, temp_dir};

use super::{
    BYTES, Chunked, Decoder, PAGE, drain,
    fixtures::{decoder_change, identified, time, wrap},
};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, ChunkOutcome, DecoderChangeCause, ReadOutcome,
    SourceDiscontinuity, test_pools,
};

fn disk_cache(root: &TestTempDir, scope: &CancelScope) -> AudioCache<test_pools::TestPools> {
    let pools = test_pools::pools();
    let cfg = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: root.path().into(),
        })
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
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let mut play = wrap(disk_cache(&root, &scope), Decoder::default());
    drain(&mut play, 12);
    let key = play.key().clone();
    assert!(play.cache().contains_page(&key, 11) && !play.cache().contains_page(&key, 0));
    play.inner.fail_seeks = true;
    play.inner.fail_reads = true;
    play.seek(Duration::ZERO).expect("seek0");
    drain(&mut play, 1);
    let mut rev = [0.; 4];
    let n = play.read_reverse_planar(PAGE, &mut [&mut rev]);
    let n = n.expect("rev");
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
    assert!((playback.inner.calls, playback.inner.seeks) == (12, 0));
}

#[kithara::test]
#[case::known_variant(true, true, false)]
#[case::packet_only(false, false, false)]
#[case::scanner_abr(true, false, false)]
#[case::playback_abr(false, true, false)]
#[case::decoder_initial(true, false, true)]
fn playback_recovers_a_scan_across_variant_discovery(
    #[case] scanner_abr: bool,
    #[case] playback_abr: bool,
    #[case] initial: bool,
) {
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let cache = disk_cache(&root, &scope);
    let track = TrackScope::new(4);
    let source = |abr: bool| identified(abr.then_some(&scope), 0.);
    let scan_track = track.with_policy(CacheWritePolicy::BackgroundScan);
    let scan = cache.wrap_reader(source(scanner_abr), scan_track);
    let mut scan = scan.expect("scan");
    drain(&mut scan, 12);
    let key = scan.key().clone();
    drop(scan);
    let play = disk_cache(&root, &scope).wrap_reader(source(playback_abr), track);
    let mut play = play.expect("play");
    if initial {
        play.inner
            .decoder
            .bus
            .publish(decoder_change(play.spec(), DecoderChangeCause::Initial));
    }
    let known = playback_abr || initial;
    play.inner.decoder.fail_reads = known;
    play.inner.decoder.fail_seeks = true;
    drain(&mut play, 1);
    assert_eq!(play.key(), &key);
    play.inner.decoder.fail_reads = true;
    let ChunkOutcome::Chunk(chunk) = play.next_chunk().expect("warmed packet") else {
        panic!("missing scanned page");
    };
    assert!((chunk.meta.variant_index, chunk.meta.frame_offset) == (Some(7), 64));
    assert_eq!(&chunk.samples[..4], &[64., -64., 65., -65.]);
    assert!((play.inner.decoder.calls, play.inner.decoder.seeks) == (usize::from(!known), 0));
}

#[kithara::test]
#[case::private_then_scan(true)]
#[case::scan_then_private(false)]
fn disk_scan_and_private_pages_keep_verified_replay(#[case] private_first: bool) {
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let track = TrackScope::new(6);
    let scan_track = track.with_policy(CacheWritePolicy::BackgroundScan);
    if private_first {
        let mut play = disk_cache(&root, &scope)
            .wrap_reader(identified(Some(&scope), 0.), track)
            .expect("private");
        drain(&mut play, 12);
    }
    let mut scan = disk_cache(&root, &scope)
        .wrap_reader(identified(Some(&scope), 0.), scan_track)
        .expect("scan");
    drain(&mut scan, 12);
    drop(scan);
    if !private_first {
        let mut play = disk_cache(&root, &scope)
            .wrap_reader(identified(None, 0.), track)
            .expect("discover");
        drain(&mut play, 12);
    }
    let mut source = identified(Some(&scope), 0.);
    source.decoder.fail_reads = true;
    source.decoder.fail_seeks = true;
    let play = disk_cache(&root, &scope).wrap_reader(source, track);
    let mut play = play.expect("reopen");
    drain(&mut play, 1);
    let ChunkOutcome::Chunk(chunk) = play.next_chunk().expect("page1") else {
        panic!("missing scanned page");
    };
    assert!((chunk.meta.variant_index, chunk.meta.frame_offset) == (Some(7), 64));
    assert!((play.inner.decoder.calls, play.inner.decoder.seeks) == (0, 0));
}

#[kithara::test]
#[case::spill(CacheWritePolicy::Playback, 16)]
#[case::dense(CacheWritePolicy::Playback, 2)]
#[case::scan(CacheWritePolicy::BackgroundScan, 16)]
fn disk_replay_keeps_packet_boundaries_after_lane_restarts(
    #[case] policy: CacheWritePolicy,
    #[case] frames: usize,
) {
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let track = TrackScope::new(5);
    let source = Chunked {
        reported: Some(SourceDiscontinuity::new(0, Decoder::default().spec)),
        decoder: Decoder {
            end: 8_192,
            ..Decoder::default()
        },
        restart_lane: true,
        ..Chunked::default()
    };
    let reader = disk_cache(&root, &scope).wrap_reader(source, track.with_policy(policy));
    let mut reader = reader.expect("reader");
    let mut data = vec![0.; 2 * frames];
    let reads = 8_192 / frames;
    for n in 0..reads {
        reader.read(&mut data).expect("decode");
        let bytes = reader.cache().resident_bytes();
        assert!(bytes <= reader.cache().ram_bytes() && (n > 0 || bytes > BYTES));
    }
    assert!(!reader.cache().contains_page(reader.key(), 0));
    if policy == CacheWritePolicy::BackgroundScan {
        let (source, cache): (_, AudioCache<_>) = reader.into();
        reader = cache.wrap_reader(source, track).expect("play");
    }
    reader.inner.decoder.fail_reads = true;
    reader.inner.decoder.fail_seeks = true;
    let mut tail = [0.; 2];
    let n = reader.read_reverse_planar(8_192, &mut [&mut tail]);
    let n = n.expect("tail");
    assert_eq!((n, tail), (2, [8191., 8190.]));
    reader.seek(Duration::ZERO).expect("reload");
    for start in (0_u16..=64)
        .step_by(frames)
        .chain((8_160..8_192).step_by(frames))
    {
        if start == 8_160 {
            let seek = reader.seek(time(reader.spec(), usize::from(start)));
            seek.expect("late page");
        }
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
            panic!("missing packet");
        };
        assert!((chunk.meta.frame_offset, chunk.meta.lane_frame) == (u64::from(start), 0));
        assert!((chunk.frames(), chunk.samples[0]) == (frames, f32::from(start)));
        assert!(reader.cache().resident_bytes() <= reader.cache().ram_bytes());
    }
    assert!((reader.inner.decoder.calls, reader.inner.decoder.seeks) == (reads, 0));
}

#[kithara::test]
#[case::same_revision(Some(0))]
#[case::changed_revision(Some(1))]
#[case::unreported(None)]
fn packet_scan_requires_the_same_reported_revision(#[case] revision: Option<u64>) {
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let cache = disk_cache(&root, &scope);
    let track = TrackScope::new(3);
    let source = Chunked {
        reported: Some(SourceDiscontinuity::new(0, Decoder::default().spec)),
        ..Chunked::default()
    };
    let scan_track = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = cache.wrap_reader(source, scan_track).expect("packet scan");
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
        assert!((play.inner.decoder.calls, play.inner.decoder.seeks) == (13, 1));
        return;
    }
    assert!((chunk.meta.frame_offset, chunk.meta.lane_frame) == (0, 0));
    assert_eq!(chunk.frames(), PAGE);
    assert_eq!(&chunk.samples[..4], &[0., 0., 1., -1.]);
    drain(&mut play, 1);
    assert!((play.inner.decoder.calls, play.inner.decoder.seeks) == (12, 0));
}

#[cfg(unix)]
#[kithara::test]
fn disk_invalidation_failure_does_not_reuse_a_superseded_private_page() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let track = TrackScope::new(7);
    let mut seed = disk_cache(&root, &scope)
        .wrap_reader(identified(Some(&scope), 100.), track)
        .expect("spill");
    drain(&mut seed, 12);
    drop(seed);
    let mut play = disk_cache(&root, &scope)
        .wrap_reader(identified(Some(&scope), 300.), track)
        .expect("reopen");
    let mut miss = [0.; 4];
    let n = play.read_reverse_planar(PAGE, &mut [&mut miss]);
    assert_eq!(n.expect("prefetch miss"), 0);
    let pages = std::fs::read_dir(root.path().join("audio-pages-v2"))
        .expect("v2")
        .find_map(|e| {
            let dir = e.ok()?.path().join("audio-pages");
            dir.join("private-000000.raw").is_file().then_some(dir)
        })
        .expect("pages");
    std::fs::set_permissions(&pages, PermissionsExt::from_mode(0o555)).expect("lock");
    let blocked = std::fs::metadata(&pages).expect("meta").uid() != 0;
    let mut out = [0.; 2 * PAGE];
    let read = play.read(&mut out).expect("decode");
    assert!(matches!(read, ReadOutcome::Frames { count, .. } if count.get() == 2 * PAGE));
    assert!(&out[..4] == [300., -300., 301., -301.] && play.position() == time(play.spec(), PAGE));
    drain(&mut play, 11);
    assert!(!play.cache().contains_page(play.key(), 0));
    play.inner.decoder.offset = 500.;
    play.seek(Duration::ZERO).expect("seek");
    play.read(&mut out[..4]).expect("fresh");
    std::fs::set_permissions(&pages, PermissionsExt::from_mode(0o755)).expect("unlock");
    assert_ne!(out[0], 100.);
    if blocked {
        assert_eq!(&out[..4], &[500., -500., 501., -501.]);
    }
}
