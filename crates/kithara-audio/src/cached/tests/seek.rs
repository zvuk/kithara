use kithara_audio_cache::{AudioCache, CacheWritePolicy, TrackScope};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::kithara;

use super::{
    chunk,
    fixtures::{
        Chunked, Decoder, PAGE, abr_handle, cache, decoder_change, deferred, drain, identified,
        setup, time, wrap,
    },
    seek_events,
};
use crate::{
    AudioCacheExt, AudioControl, AudioEvent, AudioRead, AudioSession, ChunkOutcome,
    DecoderChangeCause, ReadOutcome, SeekLifecycleStage, SeekOutcome, SourceSpan,
};

#[kithara::test]
fn ram_eviction_discards_only_the_missing_packet_interval() {
    let scope = CancelScope::new(None);
    let mut r = wrap(cache(&scope), Chunked::default());
    drain(&mut r, 1);
    let held = r.pin_window(0..1).expect("hold first");
    drain(&mut r, 4);
    assert!(held.view(0).is_some() && !r.cache().contains_page(r.key(), 1));
    assert!(r.cache().packet_at(PAGE).is_none());
    for page in [0, 2] {
        let frame = page * PAGE;
        let packet = r.cache().packet_at(frame).expect("retained packet").0;
        assert_eq!(packet.frame_offset, u64::try_from(frame).expect("frame"));
    }
}

#[kithara::test]
#[case::cold(1)]
#[case::resident(2)]
fn half_frame_seeks_round_up_after_a_coarse_landing(#[case] pages: usize) {
    let (_scope, mut r) = setup();
    drain(&mut r, pages);
    r.inner.coarse_back = 1;
    r.seek(Duration::from_nanos(1_343_750)).expect("seek");
    let mut out = [0.; 4];
    r.read(&mut out).expect("read");
    assert_eq!(&out[..2], &[65., -65.]);
    assert_eq!(r.inner.seeks, 2 - pages);
}

#[kithara::test]
#[case::buffer(false)]
#[case::chunk(true)]
fn coarse_seek_trims_the_resident_predecessor(#[case] chunks: bool) {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 1, 0);
    let mut r = wrap(cache(&scope), source);
    drain(&mut r, 1);
    let target = time(r.spec(), PAGE);
    let landed_at = time(r.spec(), PAGE - 1);
    let mut events = r.event_bus().subscribe::<AudioEvent>();
    assert_eq!(
        r.seek(target).expect("seek"),
        SeekOutcome::Landed { target, landed_at }
    );
    assert_eq!(r.position(), landed_at);
    assert!(abr.is_locked());
    while let Ok(envelope) = events.try_recv() {
        assert!(!matches!(
            envelope.event,
            AudioEvent::SeekComplete { .. }
                | AudioEvent::SeekLifecycle {
                    stage: SeekLifecycleStage::OutputCommitted,
                    ..
                }
        ));
    }
    if chunks {
        let got = chunk(&mut r);
        assert_eq!(got.meta.timestamp, target);
        assert_eq!(&got.samples[..2], &[64., -64.]);
    } else {
        let mut out = [0.; 6];
        let v = r.read(&mut out).expect("trimmed read");
        assert!(matches!(v, ReadOutcome::Frames { source_span: Some(s), .. } if s.start() == 64));
        assert_eq!(&out[..2], &[64., -64.]);
    }
    assert_eq!(seek_events(&mut events), (1, vec![target]));
    r.read(&mut [0.; 4]).expect("follow-up");
    assert_eq!(seek_events(&mut events), (0, Vec::new()));
    assert!(!abr.is_locked());
}

#[kithara::test]
fn cached_seek_supersedes_a_pending_resume_at_the_same_position() {
    let scope = CancelScope::new(None);
    let mut r = wrap(cache(&scope), Chunked::default());
    drain(&mut r, 1);
    let page_two = time(r.spec(), 2 * PAGE);
    r.seek(page_two).expect("uncached seek");
    drain(&mut r, 1);
    r.seek(Duration::ZERO).expect("first page");
    drain(&mut r, 1);
    r.inner.decoder.pending = true;
    let mut out = [0.; 2];
    assert!(matches!(r.read(&mut out), Ok(ReadOutcome::Pending { .. })));
    assert_eq!(r.inner.decoder.landing, Some(PAGE));
    r.seek(page_two).expect("second cached seek");
    drain(&mut r, 1);
    assert_eq!(r.position(), r.inner.position());
    let read = r.read(&mut out).expect("resume at frontier");
    assert!(matches!(read, ReadOutcome::Frames { source_span: Some(s), .. } if s.start() == 192));
    assert_eq!(out, [192., -192.]);
    assert_eq!(r.inner.decoder.seeks, 3);
}

#[kithara::test]
fn decoder_variant_switch_invalidates_a_resident_page_before_seek() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    let key = r.key().clone();
    r.inner
        .bus
        .publish(decoder_change(r.spec(), DecoderChangeCause::VariantSwitch));
    r.inner.offset = 1_000.;
    r.seek(Duration::ZERO).expect("new variant");
    assert_ne!(r.key().params_hash(), key.params_hash());
    assert!(r.open_rt_reader().page(0).is_err());
    let mut out = [0.; 2];
    r.read(&mut out).expect("new samples");
    assert_eq!(out, [1_000., -1_000.]);
    assert_eq!((r.inner.calls, r.inner.seeks), (2, 1));
}

#[kithara::test]
fn scanning_another_track_preserves_resident_packets() {
    let scope = CancelScope::new(None);
    let mut store = cache(&scope);
    for (id, offset) in [(1, 100.), (2, 200.)] {
        let track = TrackScope::new(id).with_policy(CacheWritePolicy::BackgroundScan);
        let scan = store.wrap_reader(identified(Some(&scope), offset), track);
        let mut scan = scan.expect("scan");
        drain(&mut scan, 2);
        assert!(scan.cache().contains_page(scan.key(), 1));
        (_, store) = scan.into();
    }
    let mut source = identified(Some(&scope), 0.);
    source.decoder.fail_reads = true;
    source.decoder.fail_seeks = true;
    let mut play = wrap(store, source);
    for start in [0_u16, 64] {
        let got = chunk(&mut play);
        let frame = u64::from(start);
        assert_eq!((got.meta.frame_offset, got.meta.lane_frame), (frame, frame));
        assert_eq!(
            (got.frames(), got.samples[0]),
            (PAGE, 100. + f32::from(start))
        );
    }
    assert_eq!((play.inner.decoder.calls, play.inner.decoder.seeks), (0, 0));
}

#[kithara::test]
#[case::short_tail_plain(3, false)]
#[case::short_tail_chunk(3, true)]
#[case::different_mapping_plain(PAGE, false)]
#[case::different_mapping_chunk(PAGE, true)]
fn a_scan_cannot_relabel_a_protected_playback_page(#[case] n: usize, #[case] chunks: bool) {
    let scope = CancelScope::new(None);
    let track = TrackScope::new(1);
    let mut source = identified(Some(&scope), 100.);
    source.decoder.end = n;
    let count = u64::try_from(n).expect("frames");
    let rate = source.decoder.spec.sample_rate;
    let mapped = SourceSpan::new(0, count, rate, count);
    source.decoder.mapping = mapped.map(|span| span.with_render_revision(1));
    let mut seed = cache(&scope).wrap_reader(source, track).expect("seed");
    let read = seed.read(&mut [0.; 2 * PAGE]);
    assert!(matches!(read, Ok(ReadOutcome::Frames { count, .. }) if count.get() == n * 2));
    assert!(matches!(seed.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
    let key = seed.key().clone();
    let held = seed.pin_window(0..1).expect("pin");
    let (_, store): (_, AudioCache<_>) = seed.into();
    let scan_at = track.with_policy(CacheWritePolicy::BackgroundScan);
    let mut scan = store
        .wrap_reader(identified(Some(&scope), 200.), scan_at)
        .expect("scan");
    assert_eq!(scan.key(), &key);
    drain(&mut scan, 1);
    assert_eq!(scan.cache().valid_frames(&key, 0), Some(n));
    assert!(scan.cache().packet_at(0).is_none());
    let (_, store): (_, AudioCache<_>) = scan.into();
    let new_left = if chunks {
        let mut play = store
            .wrap_reader(identified(Some(&scope), 300.), track)
            .expect("play");
        drain(&mut play, 1);
        assert_eq!(play.inner.decoder.calls, 1);
        let page = play.open_rt_reader().page(0).expect("new");
        assert_eq!(page.valid_frames(), PAGE);
        page.channel(0).expect("left")[0]
    } else {
        let plain_src = Decoder {
            revision: 0,
            abr: Some(abr_handle(7, scope.token())),
            offset: 300.,
            ..Decoder::default()
        };
        let mut plain = store.wrap_reader(plain_src, track).expect("plain");
        drain(&mut plain, 1);
        assert_eq!(plain.inner.calls, 1);
        let page = plain.open_rt_reader().page(0).expect("new");
        assert_eq!(page.valid_frames(), PAGE);
        page.channel(0).expect("left")[0]
    };
    assert_eq!(new_left, 300.);
    assert_eq!(
        held.view(0).expect("old").channel(0).expect("left")[0],
        100.
    );
}
