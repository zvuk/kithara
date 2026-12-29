use kithara_audio_cache::{AudioCache, CacheWritePolicy, TrackScope};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::kithara;

use super::fixtures::{
    Chunked, Decoder, PAGE, abr_handle, cache, decoder_change, deferred, drain, setup, time,
};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, ChunkOutcome, DecoderChangeCause, ReadOutcome,
    SeekOutcome, SourceDiscontinuity, SourceSpan,
};

#[kithara::test]
fn ram_eviction_discards_only_the_missing_packet_interval() {
    let scope = CancelScope::new(None);
    let mut reader = cache(&scope)
        .wrap_reader(Chunked::default(), TrackScope::new(1))
        .expect("reader");
    let held = {
        drain(&mut reader, 1);
        reader.pin_window(0..1).expect("hold first")
    };
    drain(&mut reader, 4);
    assert!(held.view(0).is_some());
    assert!(!reader.cache().contains_page(reader.key(), 1));
    assert!(reader.cache().packet_at(PAGE).is_none());
    for page in [0, 2] {
        let frame = page * PAGE;
        let (packet, _) = reader.cache().packet_at(frame).expect("retained packet");
        assert_eq!(packet.frame_offset, u64::try_from(frame).expect("frame"));
    }
}

#[kithara::test]
#[case::cold(1)]
#[case::resident(2)]
fn half_frame_seeks_round_up_after_a_coarse_landing(#[case] pages: usize) {
    let (_scope, mut reader) = setup();
    drain(&mut reader, pages);
    reader.inner.coarse_back = 1;
    reader.seek(Duration::from_nanos(1_343_750)).expect("seek");
    let mut out = [0.; 4];
    reader.read(&mut out).expect("read");
    assert_eq!(&out[..2], &[65., -65.]);
    assert_eq!(reader.inner.seeks, 2 - pages);
}

#[kithara::test]
#[case::buffer(false)]
#[case::chunk(true)]
fn coarse_seek_trims_the_resident_predecessor(#[case] chunks: bool) {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 1, 0);
    let mut reader = cache(&scope)
        .wrap_reader(source, TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    let target = time(reader.spec(), PAGE);
    let landed_at = time(reader.spec(), PAGE - 1);
    assert_eq!(
        reader.seek(target).expect("seek"),
        SeekOutcome::Landed { target, landed_at }
    );
    assert_eq!(reader.position(), landed_at);
    assert!(abr.is_locked());
    if chunks {
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
            panic!("missing post-seek chunk");
        };
        assert_eq!(chunk.meta.timestamp, target);
        assert_eq!(&chunk.samples[..2], &[64., -64.]);
    } else {
        let mut out = [0.; 6];
        let read = reader.read(&mut out).expect("trimmed read");
        assert!(
            matches!(read, ReadOutcome::Frames { source_span: Some(span), .. } if span.start() == 64)
        );
        assert_eq!(&out[..2], &[64., -64.]);
    }
    assert!(!abr.is_locked());
}

#[kithara::test]
fn cached_seek_supersedes_a_pending_resume_at_the_same_position() {
    let scope = CancelScope::new(None);
    let mut reader = cache(&scope)
        .wrap_reader(Chunked::default(), TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    let page_two = time(reader.spec(), 2 * PAGE);
    reader.seek(page_two).expect("uncached seek");
    drain(&mut reader, 1);
    reader.seek(Duration::ZERO).expect("first page");
    drain(&mut reader, 1);
    reader.inner.decoder.pending = true;
    let mut out = [0.; 2];
    assert!(matches!(
        reader.read(&mut out),
        Ok(ReadOutcome::Pending { .. })
    ));
    assert_eq!(reader.inner.decoder.landing, Some(PAGE));
    reader.seek(page_two).expect("second cached seek");
    drain(&mut reader, 1);
    assert_eq!(reader.position(), reader.inner.position());
    let read = reader.read(&mut out).expect("resume at frontier");
    assert!(
        matches!(read, ReadOutcome::Frames { source_span: Some(span), .. } if span.start() == 192)
    );
    assert_eq!(out, [192., -192.]);
    assert_eq!(reader.inner.decoder.seeks, 3);
}

#[kithara::test]
fn decoder_variant_switch_invalidates_a_resident_page_before_seek() {
    let (_scope, mut reader) = setup();
    drain(&mut reader, 1);
    let key = reader.key().clone();
    reader.inner.bus.publish(decoder_change(
        reader.spec(),
        DecoderChangeCause::VariantSwitch,
    ));
    reader.inner.offset = 1_000.;
    reader.seek(Duration::ZERO).expect("new variant");
    assert_ne!(reader.key().params_hash(), key.params_hash());
    assert!(reader.open_rt_reader().page(0).is_err());
    let mut out = [0.; 2];
    reader.read(&mut out).expect("new samples");
    assert_eq!(out, [1_000., -1_000.]);
    assert_eq!((reader.inner.calls, reader.inner.seeks), (2, 1));
}

fn identified(scope: &CancelScope, offset: f32) -> Chunked {
    Chunked {
        decoder: Decoder {
            abr: Some(abr_handle(7, scope.token())),
            offset,
            ..Decoder::default()
        },
        reported: Some(SourceDiscontinuity::new(0, Decoder::default().spec)),
        variant: Some(7),
        ..Chunked::default()
    }
}

#[kithara::test]
fn scanning_another_track_preserves_resident_packets() {
    let scope = CancelScope::new(None);
    let mut store = cache(&scope);
    for (id, offset) in [(1, 100.), (2, 200.)] {
        let track = TrackScope::new(id).with_policy(CacheWritePolicy::BackgroundScan);
        let mut scan = store
            .wrap_reader(identified(&scope, offset), track)
            .expect("scan");
        drain(&mut scan, 2);
        assert!(scan.cache().contains_page(scan.key(), 1));
        (_, store) = scan.into();
    }
    let mut source = identified(&scope, 0.);
    source.decoder.fail_reads = true;
    source.decoder.fail_seeks = true;
    let mut play = store.wrap_reader(source, TrackScope::new(1)).expect("play");
    for start in [0_u16, 64] {
        let ChunkOutcome::Chunk(chunk) = play.next_chunk().expect("warm") else {
            panic!("missing scanned page");
        };
        assert_eq!(
            (chunk.meta.frame_offset, chunk.meta.lane_frame),
            (u64::from(start), u64::from(start))
        );
        assert_eq!(
            (chunk.frames(), chunk.samples[0]),
            (PAGE, 100. + f32::from(start))
        );
    }
    assert_eq!((play.inner.decoder.calls, play.inner.decoder.seeks), (0, 0));
}

#[kithara::test]
#[case::short_tail(3)]
#[case::different_mapping(PAGE)]
fn a_scan_cannot_relabel_a_protected_playback_page(#[case] frames: usize) {
    let scope = CancelScope::new(None);
    let track = TrackScope::new(1);
    let mut source = identified(&scope, 100.);
    source.decoder.end = frames;
    let count = u64::try_from(frames).expect("frames");
    source.decoder.mapping = SourceSpan::new(0, count, source.decoder.spec.sample_rate, count)
        .map(|s| s.with_render_revision(1));
    let mut seed = cache(&scope).wrap_reader(source, track).expect("seed");
    assert!(
        matches!(seed.read(&mut [0.; 2 * PAGE]), Ok(ReadOutcome::Frames {count, ..}) if count.get() == frames * 2)
    );
    assert!(matches!(seed.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
    let key = seed.key().clone();
    let held = seed.pin_window(0..1).expect("pin");
    let (_, store): (_, AudioCache<_>) = seed.into();
    let mut scan = store
        .wrap_reader(
            identified(&scope, 200.),
            track.with_policy(CacheWritePolicy::BackgroundScan),
        )
        .expect("scan");
    assert_eq!(scan.key(), &key);
    drain(&mut scan, 1);
    assert_eq!(scan.cache().valid_frames(&key, 0), Some(frames));
    assert!(scan.cache().packet_at(0).is_none());
    let (_, store): (_, AudioCache<_>) = scan.into();
    let mut play = store
        .wrap_reader(identified(&scope, 300.), track)
        .expect("play");
    drain(&mut play, 1);
    assert_eq!(play.inner.decoder.calls, 1);
    let new = play.open_rt_reader().page(0).expect("new");
    assert_eq!(new.valid_frames(), PAGE);
    assert_eq!(new.channel(0).expect("left")[0], 300.);
    assert_eq!(
        held.view(0).expect("old").channel(0).expect("left")[0],
        100.
    );
}
