use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheWritePolicy, DiskCodec, DiskRetentionPolicy,
    TrackScope,
};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::{TestTempDir, kithara, temp_dir};

use super::{
    BYTES, Chunked, Decoder, PAGE, chunk, drain,
    fixtures::{decoder_change, identified, time, wrap},
};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, AudioReader, CachedAudioReader, DecoderChangeCause,
    ReadOutcome, SourceDiscontinuity, test_pools,
};

fn disk_cache(root: &TestTempDir, scope: &CancelScope) -> AudioCache<test_pools::TestPools> {
    let pools = test_pools::pools();
    let root = root.path().into();
    let b = AssetStore::builder(pools.clone()).backend(StorageBackend::Disk { root });
    let cfg = b
        .max_bytes(1_048_576)
        .max_assets(64)
        .cancel(scope.token())
        .into_config();
    let disk = AudioDisk::open(cfg, DiskRetentionPolicy::QuotaLru).unwrap();
    let cfg = AudioCacheConfig::new(8 * BYTES, PAGE)
        .with_codec(DiskCodec::graph_f32())
        .with_disk(disk);
    AudioCache::try_new::<f32>(cfg, pools, &scope.token()).unwrap()
}
fn open<R: AudioReader>(
    root: &TestTempDir,
    scope: &CancelScope,
    source: R,
    track: TrackScope,
) -> CachedAudioReader<R, test_pools::TestPools> {
    disk_cache(root, scope).wrap_reader(source, track).unwrap()
}
#[kithara::test]
fn background_scan_keeps_playback_resident_and_warms_disk() {
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let mut play = wrap(disk_cache(&root, &scope), Decoder::default());
    drain(&mut play, 12);
    let key = play.key().clone();
    assert!(play.cache().contains_page(&key, 11) && !play.cache().contains_page(&key, 0));
    (play.inner.fail_seeks, play.inner.fail_reads) = (true, true);
    play.seek(Duration::ZERO).unwrap();
    drain(&mut play, 1);
    let mut rev = [0.; 4];
    let n = play.read_reverse_planar(PAGE, &mut [&mut rev]).unwrap();
    assert!(n == 4 && rev[0] == 63.0 && (play.inner.calls, play.inner.seeks) == (12, 0));
    let (_, cache): (_, AudioCache<_>) = play.into();
    let track = TrackScope::new(2);
    let scan_at = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = cache.wrap_reader(Decoder::default(), scan_at).unwrap();
    drain(&mut scan, 12);
    assert!(scan.cache().contains_page(&key, 11));
    let (reader, cache): (_, AudioCache<_>) = scan.into();
    let mut playback = cache.wrap_reader(reader, track).unwrap();
    playback.seek(Duration::ZERO).unwrap();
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
    let track = TrackScope::new(4);
    let source = |abr: bool| identified(abr.then_some(&scope), 0.);
    let scan_track = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = open(&root, &scope, source(scanner_abr), scan_track);
    drain(&mut scan, 12);
    let key = scan.key().clone();
    drop(scan);
    let mut play = open(&root, &scope, source(playback_abr), track);
    if initial {
        let ev = decoder_change(play.spec(), DecoderChangeCause::Initial);
        play.inner.decoder.bus.publish(ev);
    }
    let known = playback_abr || initial;
    (play.inner.decoder.fail_reads, play.inner.decoder.fail_seeks) = (known, true);
    drain(&mut play, 1);
    assert_eq!(play.key(), &key);
    play.inner.decoder.fail_reads = true;
    let c = chunk(&mut play);
    assert!((c.meta.variant_index, c.meta.frame_offset) == (Some(7), 64));
    assert_eq!(&c.samples[..4], &[64., -64., 65., -65.]);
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
        drain(
            &mut open(&root, &scope, identified(Some(&scope), 0.), track),
            12,
        );
    }
    let mut scan = open(&root, &scope, identified(Some(&scope), 0.), scan_track);
    drain(&mut scan, 12);
    drop(scan);
    if !private_first {
        drain(&mut open(&root, &scope, identified(None, 0.), track), 12);
    }
    let mut source = identified(Some(&scope), 0.);
    (source.decoder.fail_reads, source.decoder.fail_seeks) = (true, true);
    let mut play = open(&root, &scope, source, track);
    drain(&mut play, 1);
    let c = chunk(&mut play);
    assert!((c.meta.variant_index, c.meta.frame_offset) == (Some(7), 64));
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
    let decoder = Decoder {
        end: 8_192,
        ..Decoder::default()
    };
    let reported = Some(SourceDiscontinuity::new(0, decoder.spec));
    let src = Chunked {
        reported,
        decoder,
        restart_lane: true,
        ..Chunked::default()
    };
    let mut r = open(&root, &scope, src, track.with_policy(policy));
    let (mut data, reads) = (vec![0.; 2 * frames], 8_192 / frames);
    for n in 0..reads {
        r.read(&mut data).unwrap();
        let bytes = r.cache().resident_bytes();
        assert!(bytes <= r.cache().ram_bytes() && (n > 0 || bytes > BYTES));
    }
    assert!(!r.cache().contains_page(r.key(), 0));
    if policy == CacheWritePolicy::BackgroundScan {
        let (src, cache): (_, AudioCache<_>) = r.into();
        r = cache.wrap_reader(src, track).unwrap();
    }
    (r.inner.decoder.fail_reads, r.inner.decoder.fail_seeks) = (true, true);
    let mut tail = [0.; 2];
    let n = r.read_reverse_planar(8_192, &mut [&mut tail]).unwrap();
    assert_eq!((n, tail), (2, [8191., 8190.]));
    r.seek(Duration::ZERO).unwrap();
    for start in (0_u16..=64)
        .step_by(frames)
        .chain((8_160..8_192).step_by(frames))
    {
        if start == 8_160 {
            r.seek(time(r.spec(), usize::from(start))).unwrap();
        }
        let c = chunk(&mut r);
        assert!((c.meta.frame_offset, c.meta.lane_frame) == (u64::from(start), 0));
        assert!((c.frames(), c.samples[0]) == (frames, f32::from(start)));
        assert!(r.cache().resident_bytes() <= r.cache().ram_bytes());
    }
    assert!((r.inner.decoder.calls, r.inner.decoder.seeks) == (reads, 0));
}
#[kithara::test]
#[case::same_revision(Some(0))]
#[case::changed_revision(Some(1))]
#[case::unreported(None)]
fn packet_scan_requires_the_same_reported_revision(#[case] revision: Option<u64>) {
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let (track, spec) = (TrackScope::new(3), Decoder::default().spec);
    let reported = Some(SourceDiscontinuity::new(0, spec));
    let src = Chunked {
        reported,
        ..Chunked::default()
    };
    let scan_at = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = open(&root, &scope, src, scan_at);
    drain(&mut scan, 12);
    assert!(!scan.cache().contains_page(scan.key(), 0));
    let (mut src, cache): (_, AudioCache<_>) = scan.into();
    let hit = revision == Some(0);
    src.reported = revision.map(|id| SourceDiscontinuity::new(id, spec));
    (src.decoder.revision, src.decoder.offset) = (revision.unwrap_or(0), 1_000.);
    (src.decoder.fail_seeks, src.decoder.fail_reads) = (hit, hit);
    let mut play = cache.wrap_reader(src, track).unwrap();
    play.seek(Duration::ZERO).unwrap();
    let c = chunk(&mut play);
    if !hit {
        assert_eq!(&c.samples[..4], &[1_000., -1_000., 1_001., -1_001.]);
        assert!((play.inner.decoder.calls, play.inner.decoder.seeks) == (13, 1));
        return;
    }
    assert!((c.meta.frame_offset, c.meta.lane_frame, c.frames()) == (0, 0, PAGE));
    assert_eq!(&c.samples[..4], &[0., 0., 1., -1.]);
    drain(&mut play, 1);
    assert!((play.inner.decoder.calls, play.inner.decoder.seeks) == (12, 0));
}
#[cfg(unix)]
#[kithara::test]
fn disk_invalidation_failure_does_not_reuse_a_superseded_private_page() {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};
    let (root, scope) = (temp_dir(), CancelScope::new(None));
    let chmod = |p: &Path, m| fs::set_permissions(p, PermissionsExt::from_mode(m));
    let find = |file: &str| {
        fs::read_dir(root.path().join("audio-pages-v2"))
            .unwrap()
            .filter_map(|e| Some(e.ok()?.path().join("audio-pages")))
            .find(|dir| dir.join(file).is_file())
            .expect("pages")
    };
    let track = TrackScope::new(7);
    let mut seed = open(&root, &scope, identified(Some(&scope), 100.), track);
    drain(&mut seed, 12);
    drop(seed);
    let mut play = open(&root, &scope, identified(Some(&scope), 300.), track);
    assert_eq!(
        play.read_reverse_planar(PAGE, &mut [&mut [0.; 4]]).unwrap(),
        0
    );
    let pages = find("private-000000.raw");
    chmod(&pages, 0o555).unwrap();
    let mut out = [0.; 2 * PAGE];
    assert!(
        matches!(play.read(&mut out), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2 * PAGE)
    );
    assert!(&out[..4] == [300., -300., 301., -301.] && play.position() == time(play.spec(), PAGE));
    drain(&mut play, 11);
    assert!(!play.cache().contains_page(play.key(), 0));
    play.inner.decoder.offset = 500.;
    play.seek(Duration::ZERO).unwrap();
    play.read(&mut out[..4]).unwrap();
    chmod(&pages, 0o755).unwrap();
    assert_eq!(out[..4], [500., -500., 501., -501.]);
    drop(play);
    let t8 = TrackScope::new(8);
    let dec = |end, offset| Decoder {
        end,
        offset,
        ..Decoder::default()
    };
    let mut scan = open(
        &root,
        &scope,
        dec(3, 100.),
        t8.with_policy(CacheWritePolicy::BackgroundScan),
    );
    assert!(matches!(
        scan.read(&mut out),
        Ok(ReadOutcome::Frames { .. })
    ));
    assert!(matches!(scan.read(&mut out), Ok(ReadOutcome::Eof { .. })));
    drop(scan);
    let (v1, idx) = (
        find("v1-000000.raw"),
        root.path().join("audio-pages-v2/_index"),
    );
    let (file, q) = (v1.join("v1-000000.raw"), idx.join("quarantine.v1"));
    chmod(&file, 0o000).unwrap();
    chmod(&v1, 0o555).unwrap();
    chmod(&q, 0o444).unwrap();
    chmod(&idx, 0o555).unwrap();
    let mut repl = open(&root, &scope, dec(1027, 300.), t8);
    repl.seek(Duration::ZERO).unwrap();
    chmod(&file, 0o444).unwrap();
    drain(&mut repl, 1);
    drop(repl);
    chmod(&v1, 0o755).unwrap();
    chmod(&idx, 0o755).unwrap();
    let _ = (chmod(&file, 0o644), chmod(&q, 0o644));
    let mut after = open(&root, &scope, dec(1027, 600.), t8);
    drain(&mut after, 1);
    let left0 = after.open_rt_reader().page(0).unwrap().channel(0).unwrap()[0];
    assert_eq!((after.inner.calls, left0), (1, 600.));
}
