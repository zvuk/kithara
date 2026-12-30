use std::{
    fs,
    path::{Path, PathBuf},
};

use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheWritePolicy, DiskCodec, DiskRetentionPolicy,
    TrackScope,
};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::{TestTempDir, kithara, temp_dir};

use super::{
    fixtures::{BYTES, Chunked, Decoder, PAGE, decoder_change, drain, identified, time, wrap},
    replay::{chunk, frames, seek_events},
};
use crate::{
    AudioCacheExt, AudioControl, AudioEvent, AudioRead, AudioReader, AudioSession,
    CachedAudioReader, DecoderChangeCause, ReadOutcome, SourceDiscontinuity, test_pools,
};

type DiskReader<R> = CachedAudioReader<R, test_pools::TestPools>;
const BG: CacheWritePolicy = CacheWritePolicy::BackgroundScan;

fn disk_cache(root: &TestTempDir, scope: &CancelScope) -> AudioCache<test_pools::TestPools> {
    let (pools, root) = (test_pools::pools(), root.path().into());
    let b = AssetStore::builder(pools.clone()).backend(StorageBackend::Disk { root });
    let b = b.max_bytes(1_048_576).max_assets(64);
    let cfg = b.cancel(scope.token()).into_config();
    let disk = AudioDisk::open(cfg, DiskRetentionPolicy::QuotaLru).unwrap();
    let cfg = AudioCacheConfig::new(8 * BYTES, PAGE);
    let cfg = cfg.with_codec(DiskCodec::graph_f32()).with_disk(disk);
    AudioCache::try_new::<f32>(cfg, pools, &scope.token()).unwrap()
}
fn open<R: AudioReader>(r: &TestTempDir, s: &CancelScope, src: R, t: TrackScope) -> DiskReader<R> {
    disk_cache(r, s).wrap_reader(src, t).unwrap()
}
fn dec(end: usize, offset: f32) -> Decoder {
    Decoder::with(end, 0, offset, None)
}
fn find_page(root: &TestTempDir, file: &str) -> PathBuf {
    fs::read_dir(root.path().join("audio-pages-v2"))
        .unwrap()
        .filter_map(|e| Some(e.ok()?.path().join("audio-pages").join(file)))
        .find(|p| Path::is_file(p))
        .expect("page")
}
fn pin_file(p: &Path) -> Vec<u8> {
    let bytes = fs::read(p).unwrap();
    fs::remove_file(p).unwrap();
    fs::create_dir_all(p.join("pin")).unwrap();
    bytes
}
fn unpin_file(p: &Path, bytes: &[u8]) {
    fs::remove_dir_all(p).unwrap();
    fs::write(p, bytes).unwrap();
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
    let mut scan = cache
        .wrap_reader(Decoder::default(), track.with_policy(BG))
        .unwrap();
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
    #[case] s: bool,
    #[case] p: bool,
    #[case] i: bool,
) {
    let (root, scope, track) = (temp_dir(), CancelScope::new(None), TrackScope::new(4));
    let source = |abr: bool| identified(abr.then_some(&scope), 0.);
    let mut scan = open(&root, &scope, source(s), track.with_policy(BG));
    drain(&mut scan, 12);
    let key = scan.key().clone();
    drop(scan);
    let mut play = open(&root, &scope, source(p), track);
    if i {
        let ev = decoder_change(play.spec(), DecoderChangeCause::Initial);
        play.inner.decoder.bus.publish(ev);
    }
    let known = p || i;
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
    let (root, scope, track) = (temp_dir(), CancelScope::new(None), TrackScope::new(6));
    if private_first {
        let src = identified(Some(&scope), 0.);
        drain(&mut open(&root, &scope, src, track), 12);
    }
    let s0 = identified(Some(&scope), 0.);
    let mut scan = open(&root, &scope, s0, track.with_policy(BG));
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
    #[case] pol: CacheWritePolicy,
    #[case] f: usize,
) {
    let (root, scope, track) = (temp_dir(), CancelScope::new(None), TrackScope::new(5));
    let d = dec(8_192, 0.);
    let rep = Some(SourceDiscontinuity::new(0, d.spec));
    let mut src = Chunked::from_decoder(d, rep, None);
    src.restart_lane = true;
    let mut r = open(&root, &scope, src, track.with_policy(pol));
    let (mut data, reads) = (vec![0.; 2 * f], 8_192 / f);
    for n in 0..reads {
        r.read(&mut data).unwrap();
        let bytes = r.cache().resident_bytes();
        assert!(bytes <= r.cache().ram_bytes() && (n > 0 || bytes > BYTES));
    }
    assert!(!r.cache().contains_page(r.key(), 0));
    if pol == BG {
        let (src, cache): (_, AudioCache<_>) = r.into();
        r = cache.wrap_reader(src, track).unwrap();
    }
    (r.inner.decoder.fail_reads, r.inner.decoder.fail_seeks) = (true, true);
    let mut tail = [0.; 2];
    let n = r.read_reverse_planar(8_192, &mut [&mut tail]).unwrap();
    assert_eq!((n, tail), (2, [8191., 8190.]));
    r.seek(Duration::ZERO).unwrap();
    let head = (0_u16..=64).step_by(f);
    for start in head.chain((8_160..8_192).step_by(f)) {
        if start == 8_160 {
            r.seek(time(r.spec(), usize::from(start))).unwrap();
        }
        let c = chunk(&mut r);
        assert!((c.meta.frame_offset, c.meta.lane_frame) == (u64::from(start), 0));
        assert!((c.frames(), c.samples[0]) == (f, f32::from(start)));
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
    let rep = Some(SourceDiscontinuity::new(0, spec));
    let src = Chunked::from_decoder(Decoder::default(), rep, None);
    let mut scan = open(&root, &scope, src, track.with_policy(BG));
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
#[kithara::test(cfg(unix))]
fn disk_invalidation_failure_does_not_reuse_a_superseded_private_page() {
    let (root, scope, track) = (temp_dir(), CancelScope::new(None), TrackScope::new(7));
    let seed = identified(Some(&scope), 100.);
    drain(&mut open(&root, &scope, seed, track), 12);
    let mut play = open(&root, &scope, identified(Some(&scope), 300.), track);
    let mut rev = [0.; 4];
    assert_eq!(play.read_reverse_planar(PAGE, &mut [&mut rev]).unwrap(), 0);
    let priv0 = find_page(&root, "private-000000.raw");
    let saved_priv = pin_file(&priv0);
    let mut out = [0.; 2 * PAGE];
    frames(play.read(&mut out), 2 * PAGE);
    assert!(&out[..4] == [300., -300., 301., -301.] && play.position() == time(play.spec(), PAGE));
    drain(&mut play, 11);
    assert!(!play.cache().contains_page(play.key(), 0));
    unpin_file(&priv0, &saved_priv);
    play.inner.decoder.offset = 500.;
    play.seek(Duration::ZERO).unwrap();
    play.read(&mut out[..4]).unwrap();
    assert_eq!(out[..4], [500., -500., 501., -501.]);
    drop(play);
    let t8 = TrackScope::new(8);
    let mut scan = open(&root, &scope, dec(3, 100.), t8.with_policy(BG));
    frames(scan.read(&mut out), 6);
    assert!(matches!(scan.read(&mut out), Ok(ReadOutcome::Eof { .. })));
    drop(scan);
    let file = find_page(&root, "v1-000000.raw");
    let tmp = root.path().join("audio-pages-v2/_index/quarantine.tmp");
    fs::create_dir_all(tmp.join("pin")).unwrap();
    let mut repl = open(&root, &scope, dec(1027, 300.), t8);
    let saved_v1 = pin_file(&file);
    repl.seek(Duration::ZERO).unwrap();
    drain(&mut repl, 1);
    drop(repl);
    fs::remove_dir_all(tmp).unwrap();
    unpin_file(&file, &saved_v1);
    let mut after = open(&root, &scope, dec(1027, 600.), t8);
    drain(&mut after, 1);
    let left0 = after.open_rt_reader().page(0).unwrap().channel(0).unwrap()[0];
    assert_eq!((after.inner.calls, left0), (1, 600.));
}
fn check_refusal<R: AudioReader, F: FnOnce() -> Vec<u8>>(
    r: &mut DiskReader<R>,
    ch: bool,
    lock: F,
) -> Vec<u8> {
    let saved = lock();
    let mut ev = r.event_bus().subscribe::<AudioEvent>();
    r.seek(Duration::ZERO).unwrap();
    assert_eq!(seek_events(&mut ev), (0, Vec::new()));
    let mut out = [0.; 2 * PAGE];
    if ch {
        for i in 0..22_u16 {
            let (c, want) = (chunk(r), (u64::from(i * 3), 300. + f32::from(i * 3)));
            assert_eq!((c.meta.frame_offset, c.samples[0]), want);
        }
        assert_eq!(r.position(), time(r.spec(), 66));
    } else {
        frames(r.read(&mut out), 2 * PAGE);
        assert!(&out[..4] == [300., -300., 301., -301.] && r.position() == time(r.spec(), PAGE));
    }
    assert_eq!(seek_events(&mut ev), (1, vec![Duration::ZERO]));
    assert!(!r.cache().contains_page(r.key(), 0) && r.cache().packet_at(0).is_none());
    assert!(r.open_rt_reader().page(0).is_err());
    if ch {
        let next = chunk(r);
        assert_eq!((next.meta.frame_offset, next.samples[0]), (66, 366.));
    } else {
        frames(r.read(&mut out), 2 * PAGE);
        assert_eq!(&out[..4], &[364., -364., 365., -365.]);
        assert_eq!(r.position(), time(r.spec(), 2 * PAGE));
    }
    assert_eq!(seek_events(&mut ev), (0, Vec::new()));
    saved
}
#[kithara::test]
#[case::buffer(false)]
#[case::chunk(true)]
fn clean_degraded_refusal_preserves_decoded_output_cursor_and_seek(#[case] chunks: bool) {
    let (root, scope, track) = (temp_dir(), CancelScope::new(None), TrackScope::new(9));
    let v2 = root.path().join("audio-pages-v2");
    let idx = v2.join("_index");
    if chunks {
        let s = identified(Some(&scope), 100.);
        drain(&mut open(&root, &scope, s, track), 12);
    } else {
        drain(&mut open(&root, &scope, dec(1027, 100.), track), 12);
    }
    let name = ["v1-000000.raw", "private-000000.raw"][usize::from(chunks)];
    let page0 = find_page(&root, name);
    fs::write(idx.join("availability.bin"), b"broken").unwrap();
    let q_raw = fs::read_to_string(idx.join("quarantine.v1")).unwrap();
    assert!(q_raw.starts_with("CLEAN\n"));
    let lock = || {
        for n in ["quarantine.tmp", "quarantine.v1"] {
            let p = idx.join(n);
            let _ = fs::remove_file(&p);
            fs::create_dir_all(p.join("pin")).unwrap();
        }
        fs::create_dir_all(v2.join(".quarantine/pin")).unwrap();
        pin_file(&page0)
    };
    if chunks {
        let mut r = open(&root, &scope, identified(Some(&scope), 300.), track);
        let saved = check_refusal(&mut r, true, lock);
        unpin_file(&page0, &saved);
        r.inner.decoder.offset = 500.;
        r.seek(Duration::ZERO).unwrap();
        assert_eq!(chunk(&mut r).samples[0], 500.);
    } else {
        let mut r = open(&root, &scope, dec(1027, 300.), track);
        let saved = check_refusal(&mut r, false, lock);
        unpin_file(&page0, &saved);
        r.inner.offset = 500.;
        r.seek(Duration::ZERO).unwrap();
        let mut out = [0.; 4];
        frames(r.read(&mut out), 4);
        assert_eq!(out, [500., -500., 501., -501.]);
    }
}
