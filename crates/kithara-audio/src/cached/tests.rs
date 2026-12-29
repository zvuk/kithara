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
    while let Ok(envelope) = events.try_recv() {
        match envelope.event {
            AudioEvent::SeekLifecycle {
                stage: SeekLifecycleStage::OutputCommitted,
                ..
            } => n += 1,
            AudioEvent::SeekComplete { position } => pos.push(position),
            _ => {}
        }
    }
    (n, pos)
}

fn frames(read: Result<ReadOutcome, AudioReadError>, n: usize) {
    assert!(matches!(read, Ok(ReadOutcome::Frames { count, .. }) if count.get() == n));
}

fn chunk(reader: &mut impl AudioRead) -> kithara_signal::AudioChunk {
    match reader.next_chunk().expect("chunk") {
        ChunkOutcome::Chunk(chunk) => *chunk,
        ChunkOutcome::Eof { .. } | ChunkOutcome::Pending { .. } => panic!("chunk"),
    }
}

fn chunked(end: usize, revision: u64, offset: f32, variant: Option<usize>) -> Chunked {
    Chunked {
        decoder: Decoder {
            end,
            revision,
            offset,
            ..Decoder::default()
        },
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
    let page = r.open_rt_reader().page(12).expect("page");
    let sampler = held.view(12).expect("view");
    assert_eq!(
        page.channel(0).expect("left").as_ptr(),
        sampler.channel(0).expect("left").as_ptr()
    );
    r.seek(time(r.spec(), 12 * PAGE + 1)).expect("seek");
    let (mut l, mut right) = ([0.; 4], [0.; 4]);
    let read = r.read_planar(&mut [&mut l, &mut right]).expect("read");
    assert!(matches!(read, ReadOutcome::Frames { source_span: Some(s), .. } if s.start() == 769));
    assert!(l == [769., 770., 771., 772.] && right == [-769., -770., -771., -772.]);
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
    let key = r.key().clone();
    let old = r.window.writer.cancel_token().clone();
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
    let read = r.read(&mut samples).expect("resume");
    assert!(matches!(
        read,
        ReadOutcome::Frames { position, source_span: Some(s), .. }
            if position == time(r.spec(), 3) && s.sample_rate() == host() && s.start() == 1
    ));
    assert_eq!(samples, [1., -1., 2., -2.]);
    assert_eq!((r.inner.calls, r.inner.seeks), (2, 1));
}

#[kithara::test]
fn resident_time_seek_uses_the_nearest_frame_without_decoding() {
    let scope = CancelScope::new(None);
    let mut r = wrap(cache(&scope), Chunked::default());
    r.set_host_sample_rate(host());
    drain(&mut r, 1);
    (r.inner.decoder.fail_reads, r.inner.decoder.fail_seeks) = (true, true);
    let target = Duration::from_millis(1);
    let landed_at = time(r.spec(), 44);
    assert_eq!(
        r.seek(target).expect("seek"),
        SeekOutcome::Landed { target, landed_at }
    );
    let tail = chunk(&mut r);
    assert_eq!((tail.meta.frame_offset, tail.meta.frames), (44, 20));
    assert_eq!(&tail.samples[..4], &[44., -44., 45., -45.]);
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
        assert_eq!(seek_events(&mut events), (0, Vec::new()));
        assert_ne!(r.inner.spec().sample_rate, host());
        if report {
            assert_eq!(r.spec().sample_rate, host());
        }
        let mut out = [0.; 4];
        let read = r.read(&mut out).expect("resume");
        assert!(matches!(
            read,
            ReadOutcome::Frames { count, source_span: Some(s), .. }
                if count.get() == (2 - back) * 2 && s.start() == 1 && s.sample_rate() == host()
        ));
        assert_eq!(&out[..2], &[1., -1.]);
        assert_eq!(r.position(), time(r.spec(), 3 - back));
        assert_eq!(seek_events(&mut events), (1, vec![time(r.spec(), 1)]));
        r.read(&mut out).expect("follow-up");
        assert_eq!(seek_events(&mut events), (0, Vec::new()));
        assert!(!abr.is_locked());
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
        assert_eq!(
            r.read_reverse_planar(PAGE, &mut [&mut out]).expect("rev"),
            3
        );
        assert_eq!(out, [63., 62., 61.]);
        for page in [first, last] {
            r.seek(time(r.spec(), page * PAGE)).expect("cached seek");
            let c = chunk(&mut r);
            let frame = u64::try_from(page * PAGE).expect("frame");
            assert_eq!(
                (c.meta.frame_offset, c.meta.lane_frame, c.frames()),
                (frame, frame, PAGE)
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
    let read = r.read(&mut out).expect("resume");
    assert!(matches!(
        read,
        ReadOutcome::Frames { source_span: Some(s), .. }
            if s.start() == 59 && s.sample_rate() == host()
    ));
    assert_eq!(out, [59., -59., 60., -60.]);
    assert!(!abr.is_locked());
}

#[kithara::test]
fn resident_seek_supersedes_a_landed_seek_before_output() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 0, 0);
    let mut r = wrap(cache(&scope), source);
    drain(&mut r, 1);
    let target = time(r.spec(), 2 * PAGE);
    assert!(matches!(
        r.seek(target),
        Ok(SeekOutcome::Landed { landed_at: at, .. }) if at == target
    ));
    assert!(abr.is_locked());
    let mut events = r.event_bus().subscribe::<AudioEvent>();
    r.seek(Duration::ZERO).expect("resident seek");
    assert!(!abr.is_locked());
    assert!(events.try_recv().is_err());
    let mut out = [0.; 4];
    r.read(&mut out).expect("cached prefix");
    assert_eq!(out, [0., 0., 1., -1.]);
    assert_eq!(r.inner.position(), target);
    assert_eq!(seek_events(&mut events), (1, vec![Duration::ZERO]));
    r.read(&mut [0.; 2 * PAGE - 4]).expect("cached suffix");
    r.read(&mut out).expect("realign");
    assert_eq!(out, [64., -64., 65., -65.]);
    assert_eq!(seek_events(&mut events), (0, Vec::new()));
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
    assert!(!abr.is_locked());
    assert!(r.read(&mut [0.; 2]).is_err());
}

#[kithara::test]
fn coarse_landing_trims_preroll_and_rejects_overshoot() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    r.seek(Duration::ZERO).expect("seek");
    drain(&mut r, 1);
    (r.inner.coarse_back, r.inner.pending) = (3, true);
    let mut b = [0.; 4];
    let resume = r.position();
    assert!(matches!(r.read(&mut b), Ok(ReadOutcome::Pending { position: p, .. }) if p == resume));
    assert_eq!(r.position(), resume);
    let read = r.read(&mut b).expect("trim");
    assert!(matches!(
        read,
        ReadOutcome::Frames { count, source_span: Some(s), .. }
            if count.get() == 2 && s.start() == 64
    ));
    assert_eq!(&b[..2], &[64., -64.]);
    let read = r.read(&mut b).expect("next");
    assert!(matches!(
        read,
        ReadOutcome::Frames { count, source_span: Some(s), .. }
            if count.get() == 4 && s.start() == 65
    ));
    assert_eq!(b, [65., -65., 66., -66.]);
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
        for (variant, revision, offset) in [(0, 0, 0.0), (1, 0, 1_000.0), (1, 1, 2_000.0)] {
            let source = Decoder {
                abr: Some(abr_handle(variant, scope.token())),
                revision,
                offset,
                ..Decoder::default()
            };
            let mut r = cache.wrap_reader(source, track99()).expect("reader");
            if let Some(rate) = rate {
                r.set_host_sample_rate(rate);
            }
            if let Some(key) = prior.replace(r.key().clone()) {
                assert_ne!(&key, r.key());
            }
            drain(&mut r, 1);
            r.seek(Duration::ZERO).expect("cached seek");
            let mut output = [0.; 4];
            assert!(r.read(&mut output).is_ok() && output[0] == offset);
            assert_eq!(r.inner.calls, 1);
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
        let position = r.position();
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position: p }) if p == position));
        assert!(r.position() == position && !r.cache().contains_page(r.key(), 0));
        let mut tail = vec![0.; (PAGE - prefix) * 2];
        frames(r.read(&mut tail), tail.len());
        for (pair, frame) in tail.chunks_exact(2).zip(prefix..PAGE) {
            let value = f32::from(u16::try_from(frame).expect("frame"));
            assert_eq!(pair, &[value, -value]);
        }
        assert_eq!(r.cache().valid_frames(r.key(), 0), Some(PAGE));
        r.seek(Duration::ZERO).expect("cached seek");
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
        let mut output = [0.; 3];
        let read = r.open_rt_reader().read_rt(0, 0, &mut output).expect("rt");
        assert_eq!((read.frames, read.miss, output), (3, None, [0., 1., 2.]));
        assert!(matches!(r.read(&mut [0.; 6]), Ok(ReadOutcome::Eof { .. })));
        r.seek(Duration::ZERO).expect("cached seek");
        frames(r.read(&mut [0.; 6]), 6);
        assert_eq!(r.inner.decoder.calls, 2);
        (r.inner.decoder.fail_seeks, r.inner.decoder.fail_reads) = (true, true);
        r.seek(Duration::ZERO).expect("chunk seek");
        let got = chunk(&mut r);
        assert_eq!(got.meta.timestamp, Duration::ZERO);
        assert_eq!(&*got.samples, &[0., 0., 1., -1., 2., -2.]);
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position }) if position == end));
        assert_eq!((r.inner.decoder.calls, r.inner.decoder.seeks), (2, 0));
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
        for consumed in [0_u16, 4] {
            r.seek(Duration::ZERO).expect("cached seek");
            if consumed != 0 {
                let mut prefix = vec![0.; usize::from(consumed) * 2];
                assert!(matches!(
                    r.read(&mut prefix),
                    Ok(ReadOutcome::Frames { .. })
                ));
            }
            let pos = r.position();
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { position: p }) if p == pos));
            assert!(r.position() == pos && r.open_rt_reader().page(0).is_ok());
            let mut output = [0.; 2];
            frames(r.read(&mut output), 2);
            assert_eq!(output, [f32::from(consumed), -f32::from(consumed)]);
            assert_eq!((r.inner.calls, r.inner.seeks), (1, 0));
        }
    }
}

#[kithara::test]
fn chunk_metadata_owns_generation_when_session_has_no_accessor() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let warmup = PAGE.div_ceil(3);
        let source = chunked((warmup + 4) * 3, 1, 1_000., variants.then_some(1));
        let mut r = cache(&scope).wrap_reader(source, track99()).expect("ok");
        for _ in 0..warmup {
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
        }
        let held = r.pin_window(0..1).expect("old generation");
        assert!(r.open_rt_reader().page(0).is_ok() && r.inner.source_discontinuity().is_none());
        assert_eq!(r.source_discontinuity().map(|s| s.revision()), Some(1));
        let mut previous = 1;
        for (revision, packet) in [(2, Some(2)), (2, Some(2)), (1, None), (0, Some(0))] {
            let identity = [revision, packet.unwrap_or(previous)][usize::from(variants)];
            let variant = variants.then_some(packet).flatten();
            r.inner.variant = variant.map(|v| usize::try_from(v).expect("v"));
            r.inner.decoder.revision = [revision, 1][usize::from(variants)];
            r.inner.decoder.offset = f32::from(u16::try_from(identity).expect("rev")) * 1_000.;
            let key = r.key().clone();
            let writer = r.window.writer.cancel_token().clone();
            let got = chunk(&mut r);
            assert_eq!(
                got.meta.source_revision,
                [revision, 1][usize::from(variants)]
            );
            if identity == previous {
                assert!(r.key() == &key && !writer.is_cancelled());
            } else {
                assert_ne!(r.key(), &key);
                assert!(writer.is_cancelled() && r.open_rt_reader().page(0).is_err());
            }
            let key = r.key().clone();
            r.pin_window(0..0).expect("sync");
            assert_eq!(r.key(), &key);
            previous = identity;
        }
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
        assert!(!r.cache().contains_page(r.key(), 1));
        assert_eq!(
            held.view(0).expect("old").channel(0).expect("left")[0],
            1_000.
        );
        scope.cancel();
    }
}

#[kithara::test]
fn chunk_only_generations_survive_identical_host_rate_changes() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let mut cache = cache(&scope);
        let mut previous = None;
        for revision in [1_u16, 2] {
            let offset = f32::from(revision) * 1_000.;
            let rev = [u64::from(revision), 1][usize::from(variants)];
            let source = chunked(3, rev, offset, variants.then_some(usize::from(revision)));
            let mut r = cache.wrap_reader(source, track99()).expect("reader");
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
            let digest = r.key().params_hash();
            r.set_host_sample_rate(host());
            assert_eq!(r.key().params_hash(), digest);
            if let Some(key) = previous.replace(r.key().clone()) {
                assert_ne!(&key, r.key());
            }
            let key = r.key().clone();
            r.seek(Duration::ZERO).expect("new-rate seek");
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
            assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
            assert_eq!(r.key(), &key);
            r.seek(Duration::ZERO).expect("cached seek");
            let mut output = [0.; 2];
            frames(r.read(&mut output), 2);
            assert_eq!(output, [offset, -offset]);
            assert_eq!(r.inner.decoder.calls, 3);
            (_, cache) = r.into();
        }
        scope.cancel();
    }
}

#[kithara::test]
fn conflicting_chunks_do_not_enter_the_canonical_generation() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let mut source = chunked(6, 2, 0., variants.then_some(1));
        source.decoder.abr = variants.then(|| abr_handle(1, scope.token()));
        source.reported = Some(SourceDiscontinuity::new(2, Decoder::default().spec));
        let mut r = cache(&scope).wrap_reader(source, track99()).expect("ok");
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
        let canonical = r.key().clone();
        if variants {
            r.inner.variant = Some(2);
        } else {
            r.inner.decoder.revision = 1;
        }
        r.inner.decoder.offset = 1_000.;
        let got = chunk(&mut r);
        assert_eq!(&got.samples[..2], &[1_003., -1_003.]);
        assert_eq!(r.key(), &canonical);
        assert!(matches!(r.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
        assert!(!r.cache().contains_page(&canonical, 0));
        scope.cancel();
    }
}

#[kithara::test]
fn terminal_decoder_and_seek_failures_persist_over_cached_pages() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    r.inner.fail_reads = true;
    assert!(r.read(&mut [0.; 4]).is_err());
    assert_failed(&mut r);
    let (_scope2, mut r2) = setup();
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
    let mut tail = [0.; 112];
    frames(r.read(&mut tail), 112);
    assert_eq!(r.position(), time(r.spec(), 128));
    r.seek(time(r.spec(), 64)).expect("cached seek");
    let mut output = [0.; 4];
    let read = r.read(&mut output).expect("cached");
    assert!(matches!(read, ReadOutcome::Frames { source_span: Some(s), .. } if s.start() == 64));
    assert_eq!(output, [64., -64., 65., -65.]);
    assert_eq!((r.inner.calls, r.inner.seeks), (2, 0));
}

#[kithara::test]
fn mapping_admission_preserves_geometry_and_exact_endpoints() {
    for (start, step, change, denominator, rate, admitted) in [
        (0, 2, 0, 1, 48_000, false),
        (1, 2, 0, 2, 48_000, false),
        (0, 63, 2, 126, 48_000, false),
        (0, 441, 0, 480, 44_100, true),
    ] {
        let (_scope, mut r) = setup();
        let den = NonZeroU128::new(denominator).expect("den");
        let hz = NonZeroU32::new(rate).expect("rate");
        let span = SourceSpan::try_from((start, step, change, den, hz, 64));
        let span = span.expect("mapping");
        r.inner.mapping = Some(span);
        r.inner.end = PAGE;
        let mut output = [0.; PAGE * 2];
        let end = span.position_at(64).expect("endpoint");
        let read = r.read(&mut output).expect("mapped");
        assert!(matches!(
            read,
            ReadOutcome::Frames { count, position, source_span }
                if count.get() == output.len() && position == end && source_span == Some(span)
        ));
        assert_eq!(&output[..4], &[0., 0., 1., -1.]);
        assert!(r.position() == end && r.cache().contains_page(r.key(), 0) == admitted);
        assert!(matches!(r.read(&mut output), Ok(ReadOutcome::Eof { position: p }) if p == end));
    }
}

#[kithara::test]
fn mapped_resume_requires_an_exact_source_boundary() {
    for step in [2, 3] {
        let (_scope, mut r) = setup();
        drain(&mut r, 1);
        r.seek(Duration::ZERO).expect("cached seek");
        drain(&mut r, 1);
        r.inner.mapping = SourceSpan::new(0, step * 200, r.spec().sample_rate, 200);
        (r.inner.coarse_back, r.inner.pending) = ([1, 4][usize::from(step == 2)], true);
        let target = time(r.spec(), 64);
        let mut output = [0.; 8];
        let pending = r.read(&mut output);
        assert!(matches!(pending, Ok(ReadOutcome::Pending { position: at, .. }) if at == target));
        if step == 2 {
            let read = r.read(&mut output).expect("mapped resume");
            assert!(matches!(
                read,
                ReadOutcome::Frames { count, source_span: Some(s), position }
                    if count.get() == 4 && s.start() == 64 && s.end() == 68
                        && position == time(r.spec(), 68)
            ));
            assert_eq!(&output[..4], &[32., -32., 33., -33.]);
        } else {
            assert!(r.read(&mut output).is_err());
            assert_failed(&mut r);
        }
    }
}

#[kithara::test]
fn a_terminal_event_after_a_prefix_blocks_the_next_cached_operation() {
    for operation in 0..5 {
        let (_scope, mut r) = setup();
        drain(&mut r, 1);
        r.inner.fail_after_prefix = true;
        let span = SourceSpan::new(64, 66, r.spec().sample_rate, 2).expect("span");
        let mut output = [0.; 4];
        let read = r.read(&mut output).expect("prefix");
        assert!(matches!(
            read,
            ReadOutcome::Frames { count, position, source_span }
                if count.get() == 4 && position == time(r.spec(), 66) && source_span == Some(span)
        ));
        assert_eq!(output, [64., -64., 65., -65.]);
        let result = match operation {
            0 => r.read(&mut output).map(|_| ()),
            1 => r.next_chunk().map(|_| ()),
            2 => r.seek(Duration::ZERO).map(|_| ()),
            3 => r.read_reverse_planar(64, &mut [&mut output]).map(|_| ()),
            _ => {
                assert!(r.pin_window(0..1).is_err());
                r.read(&mut output).map(|_| ())
            }
        };
        assert!(matches!(
            result,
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
        let mut cache = cache(&scope);
        let mut previous = None;
        for variant in [1_u16, 2] {
            let source = Decoder {
                switch: true,
                event_variant: Some(u32::from(variant)),
                offset: f32::from(variant) * 1_000.,
                abr: canonical.map(|value| abr_handle(value, scope.token())),
                ..Decoder::default()
            };
            let mut r = wrap(cache, source);
            drain(&mut r, 1);
            let (key, digest) = (r.key().clone(), r.key().params_hash());
            if let Some(previous) = previous.replace(key.clone()) {
                assert_eq!(previous == key, canonical.is_some());
            }
            (r.inner.switch, r.inner.event_variant) = (true, None);
            drain(&mut r, 1);
            assert_eq!(r.key().params_hash(), digest);
            drain(&mut r, 1);
            r.seek(time(r.spec(), 128)).expect("cached seek");
            let mut output = [0.; 2];
            assert!(r.read(&mut output).is_ok());
            let canon = usize::from(canonical.is_some());
            assert_eq!(
                output[0],
                [f32::from(variant) * 1_000. + 128., 1_128.][canon]
            );
            assert_eq!(
                r.inner.calls,
                [3, 2][usize::from(canonical.is_some() && variant == 2)]
            );
            (_, cache) = r.into();
        }
    }
}

#[kithara::test]
fn resident_geometry_outlives_trailing_pins_and_the_reader() {
    let (_scope, mut r) = setup();
    let ratio = NonZeroU128::new(480).expect("ratio");
    let hz = NonZeroU32::new(44_100).expect("rate");
    let span = SourceSpan::try_from((0, 441, ratio, hz, 320))
        .expect("span")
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
        r.seek(time(r.spec(), 1)).expect("cached seek");
        let mut output = [0.; 6];
        let read = r.read(&mut output).expect("geometry");
        let want = span.for_output_range(1..4);
        assert!(matches!(read, ReadOutcome::Frames { source_span, .. } if source_span == want));
        assert!(output == [1., -1., 2., -2., 3., -3.] && (r.inner.calls, r.inner.seeks) == (5, 0));
    }
}

#[kithara::test]
fn incompatible_mapping_revisions_discard_only_the_partial_page() {
    for tail in [true, false] {
        let (_scope, mut r) = setup();
        let span = SourceSpan::new(0, 128, r.spec().sample_rate, 128).expect("span");
        r.inner.mapping = Some(span);
        r.read(&mut [0.; 64]).expect("first half");
        r.inner.mapping = Some(span.with_render_revision(1));
        r.inner.end = [128, 48][usize::from(tail)];
        let mut output = [0.; 192];
        r.read(&mut output).expect("incompatible continuation");
        assert!(matches!(r.read(&mut output), Ok(ReadOutcome::Eof { .. })));
        assert!(!r.cache().contains_page(r.key(), 0));
        assert_eq!(r.cache().contains_page(r.key(), 1), !tail);
    }
}

#[kithara::test]
fn a_wider_generation_recalculates_its_window_before_a_resident_seek() {
    let scope = CancelScope::new(None);
    let seed_src = Decoder {
        revision: 1,
        cursor: 9 * PAGE,
        ..Decoder::default()
    };
    let mut seed = wrap(cache(&scope), seed_src);
    let spec = seed.spec();
    seed.apply_discontinuity(SourceDiscontinuity::new(1, spec))
        .expect("gen");
    drain(&mut seed, 1);
    let key = seed.key().clone();
    let (_, cache): (_, AudioCache<_>) = seed.into();
    let wide = Decoder {
        spec: kithara_signal::AudioSpec::mono(spec.sample_rate),
        ..Decoder::default()
    };
    let mut r = wrap(cache, wide);
    frames(r.read(&mut [0.; PAGE]), PAGE);
    (r.inner.spec, r.inner.revision) = (spec, 1);
    r.seek(time(spec, 9 * PAGE)).expect("resident wider seek");
    assert_eq!(r.key(), &key);
    let mut output = [0.; 4];
    frames(r.read(&mut output), 4);
    assert_eq!(output, [576., -576., 577., -577.]);
    assert_eq!((r.inner.calls, r.inner.seeks), (1, 0));
}
