use kithara_audio_cache::{AudioCache, CacheWritePolicy, TrackScope};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::kithara;

use super::{
    chunk,
    fixtures::{
        Chunked, Decoder, PAGE, abr_handle, cache, decoder_change, deferred, drain, identified,
        setup, time, wrap,
    },
    frames, seek_events, span_of,
};
use crate::{
    AudioCacheExt, AudioControl, AudioEvent, AudioRead, AudioSession, ChunkOutcome,
    DecoderChangeCause, ReadOutcome, SeekOutcome, SourceSpan,
};

#[kithara::test]
fn ram_eviction_discards_only_the_missing_packet_interval() {
    let scope = CancelScope::new(None);
    let mut r = wrap(cache(&scope), Chunked::default());
    drain(&mut r, 1);
    let held = r.pin_window(0..1).unwrap();
    drain(&mut r, 4);
    assert!(held.view(0).is_some() && !r.cache().contains_page(r.key(), 1));
    assert!(r.cache().packet_at(PAGE).is_none());
    for page in [0, 2] {
        let (f, want) = (page * PAGE, u64::try_from(page * PAGE).unwrap());
        assert_eq!(r.cache().packet_at(f).unwrap().0.frame_offset, want);
    }
}
#[kithara::test]
#[case::cold(1)]
#[case::resident(2)]
fn half_frame_seeks_round_up_after_a_coarse_landing(#[case] pages: usize) {
    let (_scope, mut r) = setup();
    drain(&mut r, pages);
    r.inner.coarse_back = 1;
    r.seek(Duration::from_nanos(1_343_750)).unwrap();
    let mut out = [0.; 4];
    r.read(&mut out).unwrap();
    assert!(&out[..2] == [65., -65.] && r.inner.seeks == 2 - pages);
}
#[kithara::test]
#[case::buffer(false)]
#[case::chunk(true)]
fn coarse_seek_trims_the_resident_predecessor(#[case] chunks: bool) {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 1, 0);
    let mut r = wrap(cache(&scope), source);
    drain(&mut r, 1);
    let (target, landed_at) = (time(r.spec(), PAGE), time(r.spec(), PAGE - 1));
    let mut events = r.event_bus().subscribe::<AudioEvent>();
    assert_eq!(
        r.seek(target).unwrap(),
        SeekOutcome::Landed { target, landed_at }
    );
    assert!(r.position() == landed_at && abr.is_locked());
    assert_eq!(seek_events(&mut events), (0, Vec::new()));
    if chunks {
        let got = chunk(&mut r);
        assert!(got.meta.timestamp == target && got.samples[..2] == [64., -64.]);
    } else {
        let mut out = [0.; 6];
        let (_, s) = span_of(r.read(&mut out), 4);
        assert!(s.start() == 64 && out[..2] == [64., -64.]);
    }
    assert_eq!(seek_events(&mut events), (1, vec![target]));
    r.read(&mut [0.; 4]).unwrap();
    assert!(seek_events(&mut events) == (0, Vec::new()) && !abr.is_locked());
}
#[kithara::test]
fn cached_seek_supersedes_a_pending_resume_at_the_same_position() {
    let scope = CancelScope::new(None);
    let mut r = wrap(cache(&scope), Chunked::default());
    drain(&mut r, 1);
    let page_two = time(r.spec(), 2 * PAGE);
    r.seek(page_two).unwrap();
    drain(&mut r, 1);
    r.seek(Duration::ZERO).unwrap();
    drain(&mut r, 1);
    r.inner.decoder.pending = true;
    let mut out = [0.; 2];
    assert!(matches!(r.read(&mut out), Ok(ReadOutcome::Pending { .. })));
    assert_eq!(r.inner.decoder.landing, Some(PAGE));
    r.seek(page_two).unwrap();
    drain(&mut r, 1);
    assert_eq!(r.position(), r.inner.position());
    let (_, s) = span_of(r.read(&mut out), 2);
    assert!(s.start() == 192 && out == [192., -192.] && r.inner.decoder.seeks == 3);
}
#[kithara::test]
fn decoder_variant_switch_invalidates_a_resident_page_before_seek() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    let hash = r.key().params_hash();
    let ev = decoder_change(r.spec(), DecoderChangeCause::VariantSwitch);
    r.inner.bus.publish(ev);
    r.inner.offset = 1_000.;
    r.seek(Duration::ZERO).unwrap();
    assert!(r.key().params_hash() != hash && r.open_rt_reader().page(0).is_err());
    let mut out = [0.; 2];
    r.read(&mut out).unwrap();
    assert!(out == [1_000., -1_000.] && (r.inner.calls, r.inner.seeks) == (2, 1));
}
#[kithara::test]
fn scanning_another_track_preserves_resident_packets() {
    let scope = CancelScope::new(None);
    let mut store = cache(&scope);
    for (id, offset) in [(1, 100.), (2, 200.)] {
        let track = TrackScope::new(id).with_policy(CacheWritePolicy::BackgroundScan);
        let mut scan = store
            .wrap_reader(identified(Some(&scope), offset), track)
            .unwrap();
        drain(&mut scan, 2);
        assert!(scan.cache().contains_page(scan.key(), 1));
        (_, store) = scan.into();
    }
    let mut src = identified(Some(&scope), 0.);
    (src.decoder.fail_reads, src.decoder.fail_seeks) = (true, true);
    let mut play = wrap(store, src);
    for start in [0_u16, 64] {
        let (got, f) = (chunk(&mut play), u64::from(start));
        assert!((got.meta.frame_offset, got.meta.lane_frame) == (f, f));
        assert!((got.frames(), got.samples[0]) == (PAGE, 100. + f32::from(start)));
    }
    assert_eq!((play.inner.decoder.calls, play.inner.decoder.seeks), (0, 0));
}
#[kithara::test]
#[case::short_tail_plain(3, false)]
#[case::short_tail_chunk(3, true)]
#[case::different_mapping_plain(PAGE, false)]
#[case::different_mapping_chunk(PAGE, true)]
fn a_scan_cannot_relabel_a_protected_playback_page(#[case] n: usize, #[case] chunks: bool) {
    let (scope, track) = (CancelScope::new(None), TrackScope::new(1));
    let (mut src, count) = (identified(Some(&scope), 100.), u64::try_from(n).unwrap());
    src.decoder.end = n;
    let mapped = SourceSpan::new(0, count, src.decoder.spec.sample_rate, count);
    src.decoder.mapping = mapped.map(|s| s.with_render_revision(1));
    let mut seed = cache(&scope).wrap_reader(src, track).unwrap();
    frames(seed.read(&mut [0.; 2 * PAGE]), n * 2);
    assert!(matches!(seed.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
    let (key, held) = (seed.key().clone(), seed.pin_window(0..1).unwrap());
    let (_, store): (_, AudioCache<_>) = seed.into();
    let scan_at = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = store
        .wrap_reader(identified(Some(&scope), 200.), scan_at)
        .unwrap();
    drain(&mut scan, 1);
    assert!(scan.key() == &key && scan.cache().valid_frames(&key, 0) == Some(n));
    assert!(scan.cache().packet_at(0).is_none());
    let (_, store): (_, AudioCache<_>) = scan.into();
    let new_left = if chunks {
        let mut play = store
            .wrap_reader(identified(Some(&scope), 300.), track)
            .unwrap();
        drain(&mut play, 1);
        let p = play.open_rt_reader().page(0).unwrap();
        assert!((play.inner.decoder.calls, p.valid_frames()) == (1, PAGE));
        p.channel(0).unwrap()[0]
    } else {
        let abr = Some(abr_handle(7, scope.token()));
        let mut plain = store
            .wrap_reader(
                Decoder {
                    abr,
                    offset: 300.,
                    ..Decoder::default()
                },
                track,
            )
            .unwrap();
        drain(&mut plain, 1);
        let p = plain.open_rt_reader().page(0).unwrap();
        assert!((plain.inner.calls, p.valid_frames()) == (1, PAGE));
        p.channel(0).unwrap()[0]
    };
    assert!((new_left, held.view(0).unwrap().channel(0).unwrap()[0]) == (300., 100.));
}
