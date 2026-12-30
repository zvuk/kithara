use std::num::{NonZeroU32, NonZeroU64, NonZeroU128};

use kithara_audio_cache::{AudioCache, TrackScope};
use kithara_events::EventReceiver;
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::kithara;
use unimock::Unimock;

use self::fixtures::{
    BYTES, Chunked, Decoder, PAGE, abr_handle, assert_failed, cache, deferred, drain, setup, time,
    wrap,
};
use crate::{
    AudioCacheExt, AudioControl, AudioEvent, AudioRead, AudioReadError, AudioSession, ChunkOutcome,
    DecodeError, FailureSource, ReadOutcome, SeekLifecycleStage, SeekOutcome, SourceDiscontinuity,
    SourceSpan, TrackFailureKind,
};

#[cfg(not(target_arch = "wasm32"))]
mod disk;
mod fixtures;
mod seek;

fn host() -> NonZeroU32 {
    NonZeroU32::new(44_100).expect("rate")
}

fn seek_events(events: &mut EventReceiver<AudioEvent>) -> (usize, Vec<Duration>) {
    let (mut n, mut pos) = (0, Vec::new());
    while let Ok(env) = events.try_recv() {
        if matches!(
            env.event,
            AudioEvent::SeekLifecycle {
                stage: SeekLifecycleStage::OutputCommitted,
                ..
            }
        ) {
            n += 1;
        } else if let AudioEvent::SeekComplete { position } = env.event {
            pos.push(position);
        }
    }
    (n, pos)
}

fn frames(read: Result<ReadOutcome, AudioReadError>, n: usize) {
    assert!(matches!(read, Ok(ReadOutcome::Frames { count, .. }) if count.get() == n));
}

fn span_of(read: Result<ReadOutcome, AudioReadError>, n: usize) -> (Duration, SourceSpan) {
    let ReadOutcome::Frames {
        count,
        position,
        source_span: Some(s),
    } = read.unwrap()
    else {
        panic!("frames");
    };
    assert_eq!(count.get(), n);
    (position, s)
}

fn chunk(reader: &mut impl AudioRead) -> kithara_signal::AudioChunk {
    let ChunkOutcome::Chunk(c) = reader.next_chunk().unwrap() else {
        panic!("chunk")
    };
    *c
}

fn chunked(end: usize, revision: u64, offset: f32, variant: Option<usize>) -> Chunked {
    let decoder = Decoder {
        end,
        revision,
        offset,
        ..Decoder::default()
    };
    Chunked {
        decoder,
        variant,
        ..Chunked::default()
    }
}

fn track99() -> TrackScope {
    TrackScope::new(1).with_revision(99)
}

#[kithara::test]
fn shared_window_replays_both_directions_then_resumes_on_the_first_miss() {
    let (_scope, mut r) = setup();
    drain(&mut r, 16);
    assert!(r.cache().pools().stats().peak_allocated_bytes <= 6 * BYTES);
    assert!(!r.cache().contains_page(r.key(), 0));
    let held = r.pin_window(12..16).expect("pin");
    let p12 = r.open_rt_reader().page(12).unwrap().channel(0).unwrap();
    assert_eq!(
        p12.as_ptr(),
        held.view(12).unwrap().channel(0).unwrap().as_ptr()
    );
    r.seek(time(r.spec(), 12 * PAGE + 1)).expect("seek");
    let (mut l, mut right) = ([0.; 4], [0.; 4]);
    let (_, s) = span_of(r.read_planar(&mut [&mut l, &mut right]), 4);
    assert!(s.start() == 769 && l == [769., 770., 771., 772.]);
    assert_eq!(right, [-769., -770., -771., -772.]);
    let n = r.read_reverse_planar(13 * PAGE + 2, &mut [&mut l]);
    assert!(n.expect("rev") == 4 && l == [833., 832., 831., 830.]);
    r.seek(time(r.spec(), 15 * PAGE)).expect("seek");
    drain(&mut r, 1);
    assert_eq!((r.inner.calls, r.inner.seeks), (16, 0));
    drop(held);
    let mut tail = [0.; 16];
    frames(r.read(&mut tail), 6);
    assert_eq!(&tail[..4], &[1024., -1024., 1025., -1025.]);
    assert!(matches!(r.read(&mut tail), Ok(ReadOutcome::Eof { .. })) && r.inner.seeks == 1);
    let (inner, cache): (_, AudioCache<_>) = r.into();
    let mut r = wrap(cache, inner);
    r.seek(time(r.spec(), 16 * PAGE + 1)).expect("tail seek");
    frames(r.read(&mut tail), 4);
    assert_eq!(tail[0], 1025.);
}

#[kithara::test]
fn switch_during_decode_never_publishes_to_the_prior_generation() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    let (key, old) = (r.key().clone(), r.window.writer.cancel_token().clone());
    let held = r.pin_window(0..1).expect("pin");
    r.inner.switch = true;
    drain(&mut r, 1);
    assert!(old.is_cancelled() && !r.cache().contains_page(&key, 1));
    assert!(held.view(0).is_some() && r.open_rt_reader().page(0).is_err());
    r.inner.revision = 7;
    r.seek(Duration::ZERO).expect("same-format switch");
    assert!(r.inner.seeks == 1 && r.key().revision() == 7);
    r.set_host_sample_rate(host());
    assert_eq!((r.key().revision(), r.spec().sample_rate), (8, host()));
}

#[kithara::test]
fn cached_seek_resumes_at_the_nearest_frame_after_a_rate_change() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    r.seek(time(r.spec(), 1)).expect("resident seek");
    r.set_host_sample_rate(host());
    assert!(r.position() == time(r.spec(), 1) && r.open_rt_reader().page(0).is_err());
    let mut samples = [0.; 4];
    let (pos, s) = span_of(r.read(&mut samples), 4);
    assert!(pos == time(r.spec(), 3) && (s.sample_rate(), s.start()) == (host(), 1));
    assert!(samples == [1., -1., 2., -2.] && (r.inner.calls, r.inner.seeks) == (2, 1));
}

#[kithara::test]
fn resident_time_seek_uses_the_nearest_frame_without_decoding() {
    let scope = CancelScope::new(None);
    let mut r = wrap(cache(&scope), Chunked::default());
    r.set_host_sample_rate(host());
    drain(&mut r, 1);
    (r.inner.decoder.fail_reads, r.inner.decoder.fail_seeks) = (true, true);
    let (target, landed_at) = (Duration::from_millis(1), time(r.spec(), 44));
    assert_eq!(
        r.seek(target).unwrap(),
        SeekOutcome::Landed { target, landed_at }
    );
    let tail = chunk(&mut r);
    assert!((tail.meta.frame_offset, tail.meta.frames) == (44, 20));
    assert!(&tail.samples[..4] == [44., -44., 45., -45.]);
    assert_eq!((r.inner.decoder.calls, r.inner.decoder.seeks), (1, 0));
}

#[kithara::test]
fn deferred_host_rate_resumes_on_the_new_grid_and_trims_preroll() {
    for (report, back) in [(true, 0), (false, 0), (false, 1)] {
        let scope = CancelScope::new(None);
        let (source, abr) = deferred(&scope, report, back, 0);
        let mut r = wrap(cache(&scope), source);
        drain(&mut r, 1);
        let mut events = r.event_bus().subscribe::<AudioEvent>();
        r.seek(time(r.spec(), 1)).expect("resident seek");
        assert_eq!(seek_events(&mut events), (0, Vec::new()));
        r.set_host_sample_rate(host());
        assert!(
            seek_events(&mut events) == (0, Vec::new()) && r.inner.spec().sample_rate != host()
        );
        assert!(!report || r.spec().sample_rate == host());
        let mut out = [0.; 4];
        let (_, s) = span_of(r.read(&mut out), (2 - back) * 2);
        assert!((s.start(), s.sample_rate()) == (1, host()) && out[..2] == [1., -1.]);
        assert_eq!(r.position(), time(r.spec(), 3 - back));
        assert_eq!(seek_events(&mut events), (1, vec![time(r.spec(), 1)]));
        r.read(&mut out).expect("follow-up");
        assert!(seek_events(&mut events) == (0, Vec::new()) && !abr.is_locked());
    }
}

#[kithara::test]
fn disjoint_packet_pages_keep_their_own_replay_offsets() {
    let scope = CancelScope::new(None);
    for (first, last) in [(0, 2), (2, 0)] {
        let mut prior = wrap(cache(&scope), Chunked::default());
        prior.seek(time(prior.spec(), PAGE)).expect("middle");
        drain(&mut prior, 1);
        let (_, cache): (_, AudioCache<_>) = prior.into();
        let mut r = wrap(cache, Chunked::default());
        for page in [first, last] {
            r.seek(time(r.spec(), page * PAGE)).expect("seek");
            drain(&mut r, 1);
        }
        (r.inner.decoder.fail_seeks, r.inner.decoder.fail_reads) = (true, true);
        assert!(r.cache().contains_page(r.key(), 1) && r.open_rt_reader().page(1).is_err());
        let pinned = r.pin_window(0..3).expect("pin");
        assert!(pinned.view(0).is_some() && pinned.view(2).is_some() && pinned.view(1).is_none());
        let mut out = [0.; 3];
        assert!(
            r.read_reverse_planar(PAGE, &mut [&mut out]).unwrap() == 3 && out == [63., 62., 61.]
        );
        for page in [first, last] {
            r.seek(time(r.spec(), page * PAGE)).expect("cached seek");
            let (c, f) = (chunk(&mut r), u64::try_from(page * PAGE).unwrap());
            assert_eq!(
                (c.meta.frame_offset, c.meta.lane_frame, c.frames()),
                (f, f, PAGE)
            );
        }
        assert_eq!((r.inner.decoder.calls, r.inner.decoder.seeks), (2, 2));
    }
}

#[kithara::test]
fn deferred_rate_change_repositions_at_the_replayed_frontier() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, false, 0, 0);
    let mut r = wrap(cache(&scope), source);
    drain(&mut r, 1);
    r.seek(Duration::ZERO).expect("resident seek");
    drain(&mut r, 1);
    assert!(r.position() == r.inner.position() && r.inner.decoded_frontier() > r.position());
    r.set_host_sample_rate(host());
    let mut out = [0.; 4];
    let (_, s) = span_of(r.read(&mut out), 4);
    assert!((s.start(), s.sample_rate()) == (59, host()) && out == [59., -59., 60., -60.]);
    assert!(!abr.is_locked());
}

#[kithara::test]
fn resident_seek_supersedes_a_landed_seek_before_output() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 0, 0);
    let mut r = wrap(cache(&scope), source);
    drain(&mut r, 1);
    let target = time(r.spec(), 2 * PAGE);
    assert!(
        matches!(r.seek(target), Ok(SeekOutcome::Landed { landed_at: at, .. }) if at == target)
    );
    assert!(abr.is_locked());
    let mut events = r.event_bus().subscribe::<AudioEvent>();
    r.seek(Duration::ZERO).expect("resident seek");
    assert!(!abr.is_locked() && events.try_recv().is_err());
    let mut out = [0.; 4];
    r.read(&mut out).expect("cached prefix");
    assert!(out == [0., 0., 1., -1.] && r.inner.position() == target);
    assert_eq!(seek_events(&mut events), (1, vec![Duration::ZERO]));
    r.read(&mut [0.; 2 * PAGE - 4]).expect("cached suffix");
    r.read(&mut out).expect("realign");
    assert!(out == [64., -64., 65., -65.] && seek_events(&mut events) == (0, Vec::new()));
}

#[kithara::test]
fn rejected_resume_releases_only_the_controlled_seek_lock() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 0, 1);
    let mut r = wrap(cache(&scope), source);
    drain(&mut r, 1);
    r.seek(time(r.spec(), 1)).expect("resident seek");
    r.set_host_sample_rate(host());
    abr.lock();
    assert!(matches!(
        r.next_chunk(),
        Err(AudioReadError::Decode(DecodeError::SeekFailed { .. }))
    ));
    assert!(abr.is_locked());
    abr.unlock();
    assert!(!abr.is_locked() && r.read(&mut [0.; 2]).is_err());
}

#[kithara::test]
fn coarse_landing_trims_preroll_and_rejects_overshoot() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    r.seek(Duration::ZERO).expect("seek");
    drain(&mut r, 1);
    (r.inner.coarse_back, r.inner.pending) = (3, true);
    let (mut b, resume) = ([0.; 4], r.position());
    assert!(matches!(r.read(&mut b), Ok(ReadOutcome::Pending { position: p, .. }) if p == resume));
    assert_eq!(r.position(), resume);
    let (_, s1) = span_of(r.read(&mut b), 2);
    assert!(s1.start() == 64 && b[..2] == [64., -64.]);
    let (_, s2) = span_of(r.read(&mut b), 4);
    assert!(s2.start() == 65 && b == [65., -65., 66., -66.]);
    r.seek(Duration::ZERO).expect("seek");
    (r.inner.coarse_back, r.inner.overshoot) = (0, 2);
    drain(&mut r, 1);
    assert!(r.read(&mut b).is_err());
    assert_failed(&mut r);
}

#[kithara::test]
fn same_format_abr_variants_isolate_cross_session_cache() {
    let scope = CancelScope::new(None);
    let mut cache = cache(&scope);
    for rate in [None, Some(host())] {
        let mut prior = None;
        for (v, revision, offset) in [(0, 0, 0.0), (1, 0, 1_000.0), (1, 1, 2_000.0)] {
            let abr = Some(abr_handle(v, scope.token()));
            let src = Decoder {
                abr,
                revision,
                offset,
                ..Decoder::default()
            };
            let mut r = cache.wrap_reader(src, track99()).unwrap();
            if let Some(rate) = rate {
                r.set_host_sample_rate(rate);
            }
            if let Some(key) = prior.replace(r.key().clone()) {
                assert_ne!(&key, r.key());
            }
            drain(&mut r, 1);
            r.seek(Duration::ZERO).unwrap();
            let mut out = [0.; 4];
            assert!(r.read(&mut out).is_ok() && out[0] == offset && r.inner.calls == 1);
            (_, cache) = r.into();
        }
    }
    scope.cancel();
}

#[kithara::test]
fn generated_reader_mock_keeps_the_default_chunk_capability() {
    assert!(!Unimock::new(()).supports_chunks());
}

#[kithara::test]
fn default_chunk_eof_preserves_ordinary_reads_and_partial_pages() {
    for prefix in [0, PAGE / 2] {
        let (_scope, mut r) = setup();
        if prefix != 0 {
            let mut head = vec![0.; prefix * 2];
            frames(r.read(&mut head), head.len());
        }
        let pos = r.position();
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position: p }) if p == pos));
        assert!(r.position() == pos && !r.cache().contains_page(r.key(), 0));
        let mut tail = vec![0.; (PAGE - prefix) * 2];
        frames(r.read(&mut tail), tail.len());
        for (pair, frame) in tail.chunks_exact(2).zip(prefix..PAGE) {
            let val = f32::from(u16::try_from(frame).unwrap());
            assert_eq!(pair, &[val, -val]);
        }
        assert_eq!(r.cache().valid_frames(r.key(), 0), Some(PAGE));
        r.seek(Duration::ZERO).unwrap();
        drain(&mut r, 1);
        assert_eq!(r.inner.calls, 1 + usize::from(prefix != 0));
    }
}

#[kithara::test]
fn chunk_eof_publishes_the_final_partial_page() {
    for chunks in [false, true] {
        let scope = CancelScope::new(None);
        let mut r = wrap(cache(&scope), Chunked::default());
        r.inner.decoder.end = 3;
        assert!(r.supports_chunks());
        if chunks {
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(c)) if c.frames() == 3));
        } else {
            frames(r.read(&mut [0.; 6]), 6);
        }
        assert!(!r.cache().contains_page(r.key(), 0));
        let end = time(r.spec(), 3);
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position }) if position == end));
        assert_eq!(r.cache().valid_frames(r.key(), 0), Some(3));
        let mut out = [0.; 3];
        let rt = r.open_rt_reader().read_rt(0, 0, &mut out).unwrap();
        assert_eq!((rt.frames, rt.miss, out), (3, None, [0., 1., 2.]));
        assert!(matches!(r.read(&mut [0.; 6]), Ok(ReadOutcome::Eof { .. })));
        r.seek(Duration::ZERO).unwrap();
        frames(r.read(&mut [0.; 6]), 6);
        assert_eq!(r.inner.decoder.calls, 2);
        (r.inner.decoder.fail_seeks, r.inner.decoder.fail_reads) = (true, true);
        r.seek(Duration::ZERO).unwrap();
        let got = chunk(&mut r);
        assert!(
            got.meta.timestamp == Duration::ZERO && &*got.samples == [0., 0., 1., -1., 2., -2.]
        );
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position }) if position == end));
        assert!((r.inner.decoder.calls, r.inner.decoder.seeks) == (2, 0));
        assert_eq!(r.cache().valid_frames(r.key(), 0), Some(3));
        scope.cancel();
    }
}

#[kithara::test]
fn unsupported_chunk_probes_preserve_detached_cache_replay() {
    for fail_seek in [false, true] {
        let (_scope, mut r) = setup();
        drain(&mut r, 1);
        r.inner.fail_seeks = fail_seek;
        assert!(!r.supports_chunks());
        for c in [0_u16, 4] {
            r.seek(Duration::ZERO).unwrap();
            if c != 0 {
                frames(
                    r.read(&mut vec![0.; usize::from(c) * 2]),
                    usize::from(c) * 2,
                );
            }
            let pos = r.position();
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position: p }) if p == pos));
            assert!(r.position() == pos && r.open_rt_reader().page(0).is_ok());
            let mut out = [0.; 2];
            frames(r.read(&mut out), 2);
            assert!(
                out == [f32::from(c), -f32::from(c)] && (r.inner.calls, r.inner.seeks) == (1, 0)
            );
        }
    }
}

#[kithara::test]
fn chunk_metadata_owns_generation_when_session_has_no_accessor() {
    for variants in [false, true] {
        let (scope, warmup) = (CancelScope::new(None), PAGE.div_ceil(3));
        let src = chunked((warmup + 4) * 3, 1, 1_000., variants.then_some(1));
        let mut r = cache(&scope).wrap_reader(src, track99()).unwrap();
        for _ in 0..warmup {
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
        }
        let held = r.pin_window(0..1).unwrap();
        assert!(r.open_rt_reader().page(0).is_ok() && r.inner.source_discontinuity().is_none());
        assert_eq!(r.source_discontinuity().map(|s| s.revision()), Some(1));
        let mut prev = 1;
        for (rev, pkt) in [(2, Some(2)), (2, Some(2)), (1, None), (0, Some(0))] {
            let id = [rev, pkt.unwrap_or(prev)][usize::from(variants)];
            r.inner.variant = variants
                .then_some(pkt)
                .flatten()
                .map(|v| usize::try_from(v).unwrap());
            r.inner.decoder.revision = [rev, 1][usize::from(variants)];
            r.inner.decoder.offset = f32::from(u16::try_from(id).unwrap()) * 1_000.;
            let (key, w) = (r.key().clone(), r.window.writer.cancel_token().clone());
            assert_eq!(
                chunk(&mut r).meta.source_revision,
                [rev, 1][usize::from(variants)]
            );
            if id == prev {
                assert!(r.key() == &key && !w.is_cancelled());
            } else {
                assert!(r.key() != &key && w.is_cancelled() && r.open_rt_reader().page(0).is_err());
            }
            let key = r.key().clone();
            r.pin_window(0..0).unwrap();
            assert_eq!(r.key(), &key);
            prev = id;
        }
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
        assert!(!r.cache().contains_page(r.key(), 1));
        assert_eq!(held.view(0).unwrap().channel(0).unwrap()[0], 1_000.);
        scope.cancel();
    }
}

#[kithara::test]
fn chunk_only_generations_survive_identical_host_rate_changes() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let (mut cache, mut previous) = (cache(&scope), None);
        for rev in [1_u16, 2] {
            let (off, r_id) = (
                f32::from(rev) * 1_000.,
                [u64::from(rev), 1][usize::from(variants)],
            );
            let mut r = cache
                .wrap_reader(
                    chunked(3, r_id, off, variants.then_some(usize::from(rev))),
                    track99(),
                )
                .unwrap();
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
            let digest = r.key().params_hash();
            r.set_host_sample_rate(host());
            assert_eq!(r.key().params_hash(), digest);
            if let Some(key) = previous.replace(r.key().clone()) {
                assert_ne!(&key, r.key());
            }
            let key = r.key().clone();
            r.seek(Duration::ZERO).unwrap();
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { .. })) && r.key() == &key);
            r.seek(Duration::ZERO).unwrap();
            let mut out = [0.; 2];
            frames(r.read(&mut out), 2);
            assert!(out == [off, -off] && r.inner.decoder.calls == 3);
            (_, cache) = r.into();
        }
        scope.cancel();
    }
}

#[kithara::test]
fn conflicting_chunks_do_not_enter_the_canonical_generation() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let mut src = chunked(6, 2, 0., variants.then_some(1));
        src.decoder.abr = variants.then(|| abr_handle(1, scope.token()));
        src.reported = Some(SourceDiscontinuity::new(2, Decoder::default().spec));
        let mut r = cache(&scope).wrap_reader(src, track99()).unwrap();
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
        let canonical = r.key().clone();
        if variants {
            r.inner.variant = Some(2);
        } else {
            r.inner.decoder.revision = 1;
        }
        r.inner.decoder.offset = 1_000.;
        assert!(&chunk(&mut r).samples[..2] == [1_003., -1_003.] && r.key() == &canonical);
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
        assert!(!r.cache().contains_page(&canonical, 0));
        scope.cancel();
    }
}

#[kithara::test]
fn terminal_decoder_and_seek_failures_persist_over_cached_pages() {
    let (_s1, mut r1) = setup();
    drain(&mut r1, 1);
    r1.inner.fail_reads = true;
    assert!(r1.read(&mut [0.; 4]).is_err());
    assert_failed(&mut r1);
    let (_s2, mut r2) = setup();
    drain(&mut r2, 1);
    r2.inner.fail_seeks = true;
    assert!(r2.seek(time(r2.spec(), 8 * PAGE)).is_err());
    assert_failed(&mut r2);
}

#[kithara::test]
fn offset_origins_publish_only_complete_source_pages() {
    let (_scope, mut r) = setup();
    r.inner.mapping = SourceSpan::new(8, 128, r.spec().sample_rate, 120);
    (r.inner.end, r.inner.offset) = (120, 8.);
    drain(&mut r, 1);
    assert!(r.position() == time(r.spec(), 72) && !r.cache().contains_page(r.key(), 0));
    frames(r.read(&mut [0.; 112]), 112);
    assert_eq!(r.position(), time(r.spec(), 128));
    r.seek(time(r.spec(), 64)).unwrap();
    let mut out = [0.; 4];
    let (_, s) = span_of(r.read(&mut out), 4);
    assert!(
        s.start() == 64
            && out == [64., -64., 65., -65.]
            && (r.inner.calls, r.inner.seeks) == (2, 0)
    );
}

#[kithara::test]
fn mapping_admission_preserves_geometry_and_exact_endpoints() {
    for (start, step, change, den, rate, admitted) in [
        (0, 2, 0, 1, 48_000, false),
        (1, 2, 0, 2, 48_000, false),
        (0, 63, 2, 126, 48_000, false),
        (0, 441, 0, 480, 44_100, true),
    ] {
        let (_scope, mut r) = setup();
        let (den, hz) = (
            NonZeroU128::new(den).unwrap(),
            NonZeroU32::new(rate).unwrap(),
        );
        let span = SourceSpan::try_from((start, step, change, den, hz, 64)).unwrap();
        (r.inner.mapping, r.inner.end) = (Some(span), PAGE);
        let (mut out, end) = ([0.; PAGE * 2], span.position_at(64).unwrap());
        let (pos, got) = span_of(r.read(&mut out), out.len());
        assert!((pos, got) == (end, span) && out[..4] == [0., 0., 1., -1.]);
        assert!(r.position() == end && r.cache().contains_page(r.key(), 0) == admitted);
        assert!(matches!(r.read(&mut out), Ok(ReadOutcome::Eof { position: p }) if p == end));
    }
}

#[kithara::test]
fn mapped_resume_requires_an_exact_source_boundary() {
    for step in [2, 3] {
        let (_scope, mut r) = setup();
        drain(&mut r, 1);
        r.seek(Duration::ZERO).unwrap();
        drain(&mut r, 1);
        r.inner.mapping = SourceSpan::new(0, step * 200, r.spec().sample_rate, 200);
        (r.inner.coarse_back, r.inner.pending) = ([1, 4][usize::from(step == 2)], true);
        let (target, mut out) = (time(r.spec(), 64), [0.; 8]);
        assert!(
            matches!(r.read(&mut out), Ok(ReadOutcome::Pending { position: at, .. }) if at == target)
        );
        if step == 2 {
            let (pos, s) = span_of(r.read(&mut out), 4);
            assert!((s.start(), s.end(), pos) == (64, 68, time(r.spec(), 68)));
            assert_eq!(&out[..4], &[32., -32., 33., -33.]);
        } else {
            assert!(r.read(&mut out).is_err());
            assert_failed(&mut r);
        }
    }
}

#[kithara::test]
fn a_terminal_event_after_a_prefix_blocks_the_next_cached_operation() {
    for op in 0..5 {
        let (_scope, mut r) = setup();
        drain(&mut r, 1);
        r.inner.fail_after_prefix = true;
        let span = SourceSpan::new(64, 66, r.spec().sample_rate, 2).unwrap();
        let mut out = [0.; 4];
        let (pos, got) = span_of(r.read(&mut out), 4);
        assert!((pos, got) == (time(r.spec(), 66), span) && out == [64., -64., 65., -65.]);
        let res = match op {
            0 => r.read(&mut out).map(|_| ()),
            1 => r.next_chunk().map(|_| ()),
            2 => r.seek(Duration::ZERO).map(|_| ()),
            3 => r.read_reverse_planar(64, &mut [&mut out]).map(|_| ()),
            _ => {
                assert!(r.pin_window(0..1).is_err());
                r.read(&mut out).map(|_| ())
            }
        };
        assert!(matches!(
            res,
            Err(AudioReadError::Stream {
                source: FailureSource::Producer {
                    failure: TrackFailureKind::ChannelClosed
                },
                ..
            })
        ));
        assert_eq!((r.inner.calls, r.inner.seeks), (2, 0));
        assert_failed(&mut r);
    }
}

#[kithara::test]
fn event_only_variants_isolate_sessions_and_retain_canonical_precedence() {
    let scope = CancelScope::new(None);
    for canonical in [None, Some(9)] {
        let (mut cache, mut previous) = (cache(&scope), None);
        for v in [1_u16, 2] {
            let abr = canonical.map(|val| abr_handle(val, scope.token()));
            let src = Decoder {
                switch: true,
                event_variant: Some(u32::from(v)),
                offset: f32::from(v) * 1_000.,
                abr,
                ..Decoder::default()
            };
            let mut r = wrap(cache, src);
            drain(&mut r, 1);
            let (key, digest) = (r.key().clone(), r.key().params_hash());
            if let Some(prev) = previous.replace(key.clone()) {
                assert_eq!(prev == key, canonical.is_some());
            }
            (r.inner.switch, r.inner.event_variant) = (true, None);
            drain(&mut r, 1);
            assert_eq!(r.key().params_hash(), digest);
            drain(&mut r, 1);
            r.seek(time(r.spec(), 128)).unwrap();
            let mut out = [0.; 2];
            assert!(r.read(&mut out).is_ok());
            assert_eq!(
                out[0],
                [f32::from(v) * 1_000. + 128., 1_128.][usize::from(canonical.is_some())]
            );
            assert_eq!(
                r.inner.calls,
                [3, 2][usize::from(canonical.is_some() && v == 2)]
            );
            (_, cache) = r.into();
        }
    }
}

#[kithara::test]
fn resident_geometry_outlives_trailing_pins_and_the_reader() {
    let (_scope, mut r) = setup();
    let span = SourceSpan::try_from((0, 441, NonZeroU128::new(480).unwrap(), host(), 320))
        .unwrap()
        .with_render_revision(7)
        .with_mapping_revision(NonZeroU64::new(5));
    r.inner.mapping = Some(span);
    drain(&mut r, 5);
    assert!(r.cache().contains_page(r.key(), 0));
    for rewrap in [false, true] {
        if rewrap {
            let (inner, cache): (_, AudioCache<_>) = r.into();
            r = wrap(cache, inner);
        }
        r.seek(time(r.spec(), 1)).unwrap();
        let (mut out, want) = ([0.; 6], span.for_output_range(1..4));
        assert!(
            matches!(r.read(&mut out).unwrap(), ReadOutcome::Frames { source_span, .. } if source_span == want)
        );
        assert!(out == [1., -1., 2., -2., 3., -3.] && (r.inner.calls, r.inner.seeks) == (5, 0));
    }
}

#[kithara::test]
fn incompatible_mapping_revisions_discard_only_the_partial_page() {
    for tail in [true, false] {
        let (_scope, mut r) = setup();
        let span = SourceSpan::new(0, 128, r.spec().sample_rate, 128).unwrap();
        r.inner.mapping = Some(span);
        r.read(&mut [0.; 64]).unwrap();
        (r.inner.mapping, r.inner.end) = (
            Some(span.with_render_revision(1)),
            [128, 48][usize::from(tail)],
        );
        let mut out = [0.; 192];
        r.read(&mut out).unwrap();
        assert!(matches!(r.read(&mut out), Ok(ReadOutcome::Eof { .. })));
        assert!(
            !r.cache().contains_page(r.key(), 0) && r.cache().contains_page(r.key(), 1) == !tail
        );
    }
}

#[kithara::test]
fn a_wider_generation_recalculates_its_window_before_a_resident_seek() {
    let scope = CancelScope::new(None);
    let mut seed = wrap(
        cache(&scope),
        Decoder {
            revision: 1,
            cursor: 9 * PAGE,
            ..Decoder::default()
        },
    );
    let spec = seed.spec();
    seed.apply_discontinuity(SourceDiscontinuity::new(1, spec))
        .unwrap();
    drain(&mut seed, 1);
    let (key, (_, cache)): (_, (_, AudioCache<_>)) = (seed.key().clone(), seed.into());
    let mut r = wrap(
        cache,
        Decoder {
            spec: kithara_signal::AudioSpec::mono(spec.sample_rate),
            ..Decoder::default()
        },
    );
    frames(r.read(&mut [0.; PAGE]), PAGE);
    (r.inner.spec, r.inner.revision) = (spec, 1);
    r.seek(time(spec, 9 * PAGE)).unwrap();
    let mut out = [0.; 4];
    frames(r.read(&mut out), 4);
    assert!(
        r.key() == &key
            && out == [576., -576., 577., -577.]
            && (r.inner.calls, r.inner.seeks) == (1, 0)
    );
}
