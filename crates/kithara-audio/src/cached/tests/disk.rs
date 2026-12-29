use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheWritePolicy, DiskCodec, DiskRetentionPolicy,
    TrackScope,
};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::{TestTempDir, kithara, temp_dir};

use super::{
    BYTES, Chunked, Decoder, PAGE, abr_handle, drain,
    fixtures::{decoder_change, time},
};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, ChunkOutcome, DecoderChangeCause, SourceDiscontinuity,
    test_pools,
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
#[case::packet_only(false, false, false)]
#[case::scanner_abr(true, false, false)]
#[case::playback_abr(false, true, false)]
#[case::decoder_initial(true, false, true)]
fn playback_recovers_a_scan_across_variant_discovery(
    #[case] scanner_abr: bool,
    #[case] playback_abr: bool,
    #[case] initial: bool,
) {
    let root = temp_dir();
    let scope = CancelScope::new(None);
    let cache = disk_cache(&root, &scope);
    let track = TrackScope::new(4);
    let source = |abr: bool| Chunked {
        decoder: Decoder {
            abr: abr.then(|| abr_handle(7, scope.token())),
            ..Decoder::default()
        },
        reported: Some(SourceDiscontinuity::new(0, Decoder::default().spec)),
        variant: Some(7),
        ..Chunked::default()
    };
    let mut scan = cache
        .wrap_reader(
            source(scanner_abr),
            track.with_policy(CacheWritePolicy::BackgroundScan),
        )
        .expect("scan");
    drain(&mut scan, 12);
    let key = scan.key().clone();
    let (_, cache): (_, AudioCache<_>) = scan.into();
    let mut play = cache
        .wrap_reader(source(playback_abr), track)
        .expect("play");
    if initial {
        play.inner
            .decoder
            .bus
            .publish(decoder_change(play.spec(), DecoderChangeCause::Initial));
    }
    let identified = playback_abr || initial;
    play.inner.decoder.fail_reads = identified;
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
    assert_eq!(
        (play.inner.decoder.calls, play.inner.decoder.seeks),
        (usize::from(!identified), 0)
    );
}

#[kithara::test]
#[case::spill(CacheWritePolicy::Playback)]
#[case::scan(CacheWritePolicy::BackgroundScan)]
fn disk_replay_keeps_packet_boundaries_after_lane_restarts(#[case] policy: CacheWritePolicy) {
    let root = temp_dir();
    let scope = CancelScope::new(None);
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
    let mut reader = disk_cache(&root, &scope)
        .wrap_reader(source, track.with_policy(policy))
        .expect("reader");
    let mut data = [0.; 2 * PAGE / 4];
    for n in 0..512 {
        reader.read(&mut data).expect("decode");
        let bytes = reader.cache().resident_bytes();
        assert!(bytes <= reader.cache().ram_bytes());
        if n == 0 {
            assert!(bytes > BYTES);
        }
    }
    assert!(!reader.cache().contains_page(reader.key(), 0));
    if policy == CacheWritePolicy::BackgroundScan {
        let (source, cache): (_, AudioCache<_>) = reader.into();
        reader = cache.wrap_reader(source, track).expect("play");
    }
    reader.inner.decoder.fail_reads = true;
    reader.inner.decoder.fail_seeks = true;
    reader.seek(Duration::ZERO).expect("reload");
    for start in [0_u16, 16, 32, 48, 64, 8_160, 8_176] {
        if start == 8_160 {
            reader
                .seek(time(reader.spec(), usize::from(start)))
                .expect("late page");
        }
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
            panic!("missing packet");
        };
        assert_eq!(
            (
                chunk.meta.frame_offset,
                chunk.meta.lane_frame,
                chunk.frames()
            ),
            (u64::from(start), 0, 16)
        );
        assert_eq!(chunk.samples[0], f32::from(start));
        assert!(reader.cache().resident_bytes() <= reader.cache().ram_bytes());
    }
    assert_eq!(
        (reader.inner.decoder.calls, reader.inner.decoder.seeks),
        (512, 0)
    );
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
