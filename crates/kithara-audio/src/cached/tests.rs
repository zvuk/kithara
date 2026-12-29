use std::num::{NonZeroU32, NonZeroU64, NonZeroU128};

use kithara_audio_cache::{AudioCache, TrackScope};
use kithara_platform::{CancelScope, time::Duration};
use kithara_test_utils::kithara;
use unimock::Unimock;

use self::fixtures::{
    BYTES, Chunked, Decoder, PAGE, abr_handle, assert_failed, cache, deferred, drain, setup, time,
};
use crate::{
    AudioCacheExt, AudioControl, AudioRead, AudioReadError, AudioSession, ChunkOutcome,
    FailureSource, ReadOutcome, SeekOutcome, SourceDiscontinuity, SourceSpan, TrackFailureKind,
};

#[cfg(not(target_arch = "wasm32"))]
mod disk;
mod fixtures;
mod seek;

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
    let n = r
        .read_reverse_planar(13 * PAGE + 2, &mut [&mut l])
        .expect("reverse");
    assert!(n == 4 && l == [833., 832., 831., 830.]);
    r.seek(time(r.spec(), 15 * PAGE)).expect("seek");
    drain(&mut r, 1);
    assert_eq!((r.inner.calls, r.inner.seeks), (16, 0));
    drop(held);
    let mut tail = [0.; 16];
    let last = r.read(&mut tail).expect("tail");
    assert!(matches!(last, ReadOutcome::Frames { count, .. } if count.get() == 6));
    assert_eq!(&tail[..4], &[1024., -1024., 1025., -1025.]);
    assert!(matches!(r.read(&mut tail), Ok(ReadOutcome::Eof { .. })) && r.inner.seeks == 1);
    let (inner, cache): (_, AudioCache<_>) = r.into();
    let mut r = cache
        .wrap_reader(inner, TrackScope::new(1))
        .expect("reopen");
    r.seek(time(r.spec(), 16 * PAGE + 1)).expect("tail seek");
    assert!(matches!(r.read(&mut tail), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 4));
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
    let rate = NonZeroU32::new(44_100).expect("rate");
    r.set_host_sample_rate(rate);
    assert_eq!((r.key().revision(), r.spec().sample_rate), (8, rate));
}

#[kithara::test]
fn cached_seek_resumes_at_the_nearest_frame_after_a_rate_change() {
    let (_scope, mut reader) = setup();
    drain(&mut reader, 1);
    reader.seek(time(reader.spec(), 1)).expect("resident seek");
    let rate = NonZeroU32::new(44_100).expect("rate");
    reader.set_host_sample_rate(rate);
    assert_eq!(reader.position(), time(reader.spec(), 1));
    assert!(reader.open_rt_reader().page(0).is_err());
    let mut samples = [0.; 4];
    let read = reader.read(&mut samples).expect("resume");
    assert!(
        matches!(read, ReadOutcome::Frames { position, source_span: Some(span), .. }
        if position == time(reader.spec(), 3) && span.sample_rate() == rate && span.start() == 1)
    );
    assert_eq!(samples, [1., -1., 2., -2.]);
    assert_eq!((reader.inner.calls, reader.inner.seeks), (2, 1));
}

#[kithara::test]
fn resident_time_seek_uses_the_nearest_frame_without_decoding() {
    let scope = CancelScope::new(None);
    let mut reader = cache(&scope)
        .wrap_reader(Chunked::default(), TrackScope::new(1))
        .expect("reader");
    reader.set_host_sample_rate(NonZeroU32::new(44_100).expect("rate"));
    drain(&mut reader, 1);
    reader.inner.decoder.fail_reads = true;
    reader.inner.decoder.fail_seeks = true;
    let target = Duration::from_millis(1);
    let landed_at = time(reader.spec(), 44);
    assert_eq!(
        reader.seek(target).expect("resident seek"),
        SeekOutcome::Landed { target, landed_at }
    );
    let ChunkOutcome::Chunk(tail) = reader.next_chunk().expect("replay") else {
        panic!("missing tail");
    };
    assert_eq!((tail.meta.frame_offset, tail.meta.frames), (44, 20));
    assert_eq!(&tail.samples[..4], &[44., -44., 45., -45.]);
    assert_eq!(
        (reader.inner.decoder.calls, reader.inner.decoder.seeks),
        (1, 0)
    );
}

#[kithara::test]
fn deferred_host_rate_resumes_on_the_new_grid_and_trims_preroll() {
    for (report, back) in [(true, 0), (false, 0), (false, 1)] {
        let scope = CancelScope::new(None);
        let (source, abr) = deferred(&scope, report, back, 0);
        let mut reader = cache(&scope)
            .wrap_reader(source, TrackScope::new(1))
            .expect("reader");
        drain(&mut reader, 1);
        reader.seek(time(reader.spec(), 1)).expect("resident seek");
        let rate = NonZeroU32::new(44_100).expect("rate");
        reader.set_host_sample_rate(rate);
        assert_ne!(reader.inner.spec().sample_rate, rate);
        if report {
            assert_eq!(reader.spec().sample_rate, rate);
        }
        let mut out = [0.; 4];
        let read = reader.read(&mut out).expect("resume");
        assert!(
            matches!(read, ReadOutcome::Frames { count, source_span: Some(span), .. }
            if count.get() == (2 - back) * 2 && span.start() == 1 && span.sample_rate() == rate)
        );
        assert_eq!(&out[..2], &[1., -1.]);
        assert_eq!(reader.position(), time(reader.spec(), 3 - back));
        assert!(!abr.is_locked());
    }
}

#[kithara::test]
fn disjoint_packet_pages_keep_their_own_replay_offsets() {
    let scope = CancelScope::new(None);
    for (first, last) in [(0, 2), (2, 0)] {
        let mut prior = cache(&scope)
            .wrap_reader(Chunked::default(), TrackScope::new(1))
            .expect("prior session");
        prior.seek(time(prior.spec(), PAGE)).expect("middle");
        drain(&mut prior, 1);
        let (_, cache): (_, AudioCache<_>) = prior.into();
        let mut reader = cache
            .wrap_reader(Chunked::default(), TrackScope::new(1))
            .expect("reader");
        for page in [first, last] {
            reader.seek(time(reader.spec(), page * PAGE)).expect("seek");
            drain(&mut reader, 1);
        }
        reader.inner.decoder.fail_seeks = true;
        reader.inner.decoder.fail_reads = true;
        assert!(reader.cache().contains_page(reader.key(), 1));
        assert!(reader.open_rt_reader().page(1).is_err());
        let pinned = reader.pin_window(0..3).expect("pin");
        assert!(pinned.view(0).is_some() && pinned.view(2).is_some());
        assert!(pinned.view(1).is_none());
        let mut out = [0.; 3];
        let count = reader
            .read_reverse_planar(PAGE, &mut [&mut out])
            .expect("reverse");
        assert_eq!((count, out), (3, [63., 62., 61.]));
        for page in [first, last] {
            reader
                .seek(time(reader.spec(), page * PAGE))
                .expect("cached seek");
            let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("replay") else {
                panic!("missing page");
            };
            let frame = u64::try_from(page * PAGE).expect("frame");
            assert_eq!(
                (chunk.meta.frame_offset, chunk.meta.lane_frame),
                (frame, frame)
            );
            assert_eq!(chunk.frames(), PAGE);
        }
        assert_eq!(
            (reader.inner.decoder.calls, reader.inner.decoder.seeks),
            (2, 2)
        );
    }
}

#[kithara::test]
fn deferred_rate_change_repositions_at_the_replayed_frontier() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, false, 0, 0);
    let mut reader = cache(&scope)
        .wrap_reader(source, TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    reader.seek(Duration::ZERO).expect("resident seek");
    drain(&mut reader, 1);
    assert_eq!(reader.position(), reader.inner.position());
    assert!(reader.inner.decoded_frontier() > reader.position());
    let rate = NonZeroU32::new(44_100).expect("rate");
    reader.set_host_sample_rate(rate);
    let mut out = [0.; 4];
    let read = reader.read(&mut out).expect("resume");
    assert!(
        matches!(read, ReadOutcome::Frames { source_span: Some(span), .. }
        if span.start() == 59 && span.sample_rate() == rate)
    );
    assert_eq!(out, [59., -59., 60., -60.]);
    assert!(!abr.is_locked());
}

#[kithara::test]
fn resident_seek_supersedes_a_landed_seek_before_output() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 0, 0);
    let mut reader = cache(&scope)
        .wrap_reader(source, TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    let target = time(reader.spec(), 2 * PAGE);
    assert!(
        matches!(reader.seek(target), Ok(SeekOutcome::Landed { landed_at, .. }) if landed_at == target)
    );
    assert!(abr.is_locked());
    reader.seek(Duration::ZERO).expect("resident seek");
    assert!(!abr.is_locked());
    let mut out = [0.; 4];
    reader.read(&mut out).expect("cached prefix");
    assert_eq!(out, [0., 0., 1., -1.]);
    assert_eq!(reader.inner.position(), target);
}

#[kithara::test]
fn rejected_resume_releases_only_the_controlled_seek_lock() {
    let scope = CancelScope::new(None);
    let (source, abr) = deferred(&scope, true, 0, 1);
    let mut reader = cache(&scope)
        .wrap_reader(source, TrackScope::new(1))
        .expect("reader");
    drain(&mut reader, 1);
    reader.seek(time(reader.spec(), 1)).expect("resident seek");
    reader.set_host_sample_rate(NonZeroU32::new(44_100).expect("rate"));
    abr.lock();
    assert!(matches!(
        reader.next_chunk(),
        Err(AudioReadError::Decode(
            crate::DecodeError::SeekFailed { .. }
        ))
    ));
    assert!(abr.is_locked());
    abr.unlock();
    assert!(!abr.is_locked());
    assert!(reader.read(&mut [0.; 2]).is_err());
}

#[kithara::test]
fn coarse_landing_trims_preroll_and_rejects_overshoot() {
    let (_scope, mut r) = setup();
    drain(&mut r, 1);
    r.seek(Duration::ZERO).expect("seek");
    drain(&mut r, 1);
    r.inner.coarse_back = 3;
    r.inner.pending = true;
    let mut b = [0.; 4];
    let resume = r.position();
    assert!(
        matches!(r.read(&mut b), Ok(ReadOutcome::Pending { position, .. }) if position == resume)
    );
    assert_eq!(r.position(), resume);
    let read = r.read(&mut b).expect("trim");
    assert!(
        matches!(read, ReadOutcome::Frames { count, source_span: Some(s), .. } if count.get() == 2 && s.start() == 64)
    );
    assert_eq!(&b[..2], &[64., -64.]);
    let read = r.read(&mut b).expect("next");
    assert!(
        matches!(read, ReadOutcome::Frames { count, source_span: Some(s), .. } if count.get() == 4 && s.start() == 65)
    );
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
    let rate = NonZeroU32::new(44_100).expect("rate");
    for rate in [None, Some(rate)] {
        let mut prior = None;
        for (variant, revision, offset) in [(0, 0, 0.0), (1, 0, 1_000.0), (1, 1, 2_000.0)] {
            let source = Decoder {
                abr: Some(abr_handle(variant, scope.token())),
                revision,
                offset,
                ..Decoder::default()
            };
            let track = TrackScope::new(1).with_revision(99);
            let mut reader = cache.wrap_reader(source, track).expect("reader");
            if let Some(rate) = rate {
                reader.set_host_sample_rate(rate);
            }
            if let Some(key) = prior.replace(reader.key().clone()) {
                assert_ne!(&key, reader.key());
            }
            drain(&mut reader, 1);
            reader.seek(Duration::ZERO).expect("cached seek");
            let mut output = [0.; 4];
            assert!(reader.read(&mut output).is_ok() && output[0] == offset);
            assert_eq!(reader.inner.calls, 1);
            (_, cache) = reader.into();
        }
    }
    scope.cancel();
}

#[kithara::test]
fn generated_reader_mock_keeps_the_default_chunk_capability() {
    let reader = Unimock::new(());
    assert!(!reader.supports_chunks());
}

#[kithara::test]
fn default_chunk_eof_preserves_ordinary_reads_and_partial_pages() {
    for prefix in [0, PAGE / 2] {
        let (_scope, mut reader) = setup();
        if prefix != 0 {
            let mut head = vec![0.; prefix * 2];
            assert!(
                matches!(reader.read(&mut head), Ok(ReadOutcome::Frames { count, .. }) if count.get() == head.len())
            );
        }
        let position = reader.position();
        assert!(
            matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { position: end }) if end == position)
        );
        assert_eq!(reader.position(), position);
        assert!(!reader.cache().contains_page(reader.key(), 0));
        let mut tail = vec![0.; (PAGE - prefix) * 2];
        assert!(
            matches!(reader.read(&mut tail), Ok(ReadOutcome::Frames { count, .. }) if count.get() == tail.len())
        );
        for (pair, frame) in tail.chunks_exact(2).zip(prefix..PAGE) {
            let value = f32::from(u16::try_from(frame).expect("frame"));
            assert_eq!(pair, &[value, -value]);
        }
        assert_eq!(reader.cache().valid_frames(reader.key(), 0), Some(PAGE));
        reader.seek(Duration::ZERO).expect("cached seek");
        drain(&mut reader, 1);
        assert_eq!(reader.inner.calls, 1 + usize::from(prefix != 0));
    }
}

#[kithara::test]
fn chunk_eof_publishes_the_final_partial_page() {
    for chunks in [false, true] {
        let scope = CancelScope::new(None);
        let source = Chunked {
            decoder: Decoder {
                end: 3,
                ..Decoder::default()
            },
            ..Chunked::default()
        };
        let mut reader = cache(&scope)
            .wrap_reader(source, TrackScope::new(1))
            .expect("reader");
        assert!(reader.supports_chunks());
        if chunks {
            assert!(
                matches!(reader.next_chunk(), Ok(ChunkOutcome::Chunk(chunk)) if chunk.frames() == 3)
            );
        } else {
            assert!(
                matches!(reader.read(&mut [0.; 6]), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 6)
            );
        }
        assert!(!reader.cache().contains_page(reader.key(), 0));
        let end = time(reader.spec(), 3);
        assert!(
            matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { position }) if position == end)
        );
        assert_eq!(reader.cache().valid_frames(reader.key(), 0), Some(3));
        let mut output = [0.; 3];
        let read = reader
            .open_rt_reader()
            .read_rt(0, 0, &mut output)
            .expect("resident tail");
        assert_eq!((read.frames, read.miss), (3, None));
        assert_eq!(output, [0., 1., 2.]);
        assert!(matches!(
            reader.read(&mut [0.; 6]),
            Ok(ReadOutcome::Eof { .. })
        ));
        reader.seek(Duration::ZERO).expect("cached seek");
        assert!(
            matches!(reader.read(&mut [0.; 6]), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 6)
        );
        assert_eq!(reader.inner.decoder.calls, 2);
        reader.inner.decoder.fail_seeks = true;
        reader.inner.decoder.fail_reads = true;
        reader.seek(Duration::ZERO).expect("chunk seek");
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("resumed chunk") else {
            panic!("chunk");
        };
        assert_eq!(chunk.meta.timestamp, Duration::ZERO);
        assert_eq!(&*chunk.samples, &[0., 0., 1., -1., 2., -2.]);
        assert!(
            matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { position }) if position == end)
        );
        assert_eq!(
            (reader.inner.decoder.calls, reader.inner.decoder.seeks),
            (2, 0)
        );
        assert_eq!(reader.cache().valid_frames(reader.key(), 0), Some(3));
        scope.cancel();
    }
}

#[kithara::test]
fn unsupported_chunk_probes_preserve_detached_cache_replay() {
    for fail_seek in [false, true] {
        let (_scope, mut reader) = setup();
        drain(&mut reader, 1);
        reader.inner.fail_seeks = fail_seek;
        assert!(!reader.supports_chunks());
        for consumed in [0_u16, 4] {
            reader.seek(Duration::ZERO).expect("cached seek");
            if consumed != 0 {
                let mut prefix = vec![0.; usize::from(consumed) * 2];
                assert!(matches!(
                    reader.read(&mut prefix),
                    Ok(ReadOutcome::Frames { .. })
                ));
            }
            let position = reader.position();
            assert!(
                matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { position: end }) if end == position)
            );
            assert_eq!(reader.position(), position);
            assert!(reader.open_rt_reader().page(0).is_ok());
            let mut output = [0.; 2];
            assert!(
                matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2)
            );
            let value = f32::from(consumed);
            assert_eq!(output, [value, -value]);
            assert_eq!((reader.inner.calls, reader.inner.seeks), (1, 0));
        }
    }
}

#[kithara::test]
fn chunk_metadata_owns_generation_when_session_has_no_accessor() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let warmup = PAGE.div_ceil(3);
        let source = Chunked {
            decoder: Decoder {
                end: (warmup + 4) * 3,
                revision: 1,
                offset: 1_000.,
                ..Decoder::default()
            },
            variant: variants.then_some(1),
            ..Chunked::default()
        };
        let mut reader = cache(&scope)
            .wrap_reader(source, TrackScope::new(1).with_revision(99))
            .expect("reader");
        for _ in 0..warmup {
            assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
        }
        let held = reader.pin_window(0..1).expect("old generation");
        assert!(reader.open_rt_reader().page(0).is_ok());
        assert!(reader.inner.source_discontinuity().is_none());
        assert_eq!(
            reader
                .source_discontinuity()
                .map(|source| source.revision()),
            Some(1)
        );
        let mut previous_revision = 1;
        for (revision, packet) in [(2, Some(2)), (2, Some(2)), (1, None), (0, Some(0))] {
            let identity = if variants {
                packet.unwrap_or(previous_revision)
            } else {
                revision
            };
            reader.inner.variant = if variants {
                packet.map(|value| usize::try_from(value).expect("variant"))
            } else {
                None
            };
            reader.inner.decoder.revision = if variants { 1 } else { revision };
            reader.inner.decoder.offset =
                f32::from(u16::try_from(identity).expect("revision")) * 1_000.;
            let key = reader.key().clone();
            let writer = reader.window.writer.cancel_token().clone();
            let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("chunk") else {
                panic!("chunk");
            };
            assert_eq!(
                chunk.meta.source_revision,
                if variants { 1 } else { revision }
            );
            if identity == previous_revision {
                assert_eq!(reader.key(), &key);
                assert!(!writer.is_cancelled());
            } else {
                assert_ne!(reader.key(), &key);
                assert!(writer.is_cancelled());
                assert!(reader.open_rt_reader().page(0).is_err());
            }
            let key = reader.key().clone();
            reader
                .pin_window(0..0)
                .expect("synchronize retained source");
            assert_eq!(reader.key(), &key);
            previous_revision = identity;
        }
        assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
        assert!(!reader.cache().contains_page(reader.key(), 1));
        assert_eq!(
            held.view(0).expect("old page").channel(0).expect("left")[0],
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
        let rate = NonZeroU32::new(44_100).expect("rate");
        let mut previous = None;
        for revision in [1_u16, 2] {
            let offset = f32::from(revision) * 1_000.;
            let source = Chunked {
                decoder: Decoder {
                    end: 3,
                    revision: if variants { 1 } else { u64::from(revision) },
                    offset,
                    ..Decoder::default()
                },
                variant: variants.then_some(usize::from(revision)),
                ..Chunked::default()
            };
            let mut reader = cache
                .wrap_reader(source, TrackScope::new(1).with_revision(99))
                .expect("reader");
            assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
            let digest = reader.key().params_hash();
            reader.set_host_sample_rate(rate);
            assert_eq!(reader.key().params_hash(), digest);
            if let Some(key) = previous.replace(reader.key().clone()) {
                assert_ne!(&key, reader.key());
            }
            let key = reader.key().clone();
            reader.seek(Duration::ZERO).expect("new-rate seek");
            assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
            assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
            assert_eq!(reader.key(), &key);
            reader.seek(Duration::ZERO).expect("cached seek");
            let mut output = [0.; 2];
            assert!(
                matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 2)
            );
            assert_eq!(output, [offset, -offset]);
            assert_eq!(reader.inner.decoder.calls, 3);
            (_, cache) = reader.into();
        }
        scope.cancel();
    }
}

#[kithara::test]
fn conflicting_chunks_do_not_enter_the_canonical_generation() {
    for variants in [false, true] {
        let scope = CancelScope::new(None);
        let source = Chunked {
            decoder: Decoder {
                end: 6,
                revision: 2,
                abr: variants.then(|| abr_handle(1, scope.token())),
                ..Decoder::default()
            },
            reported: Some(SourceDiscontinuity::new(2, Decoder::default().spec)),
            variant: variants.then_some(1),
            ..Chunked::default()
        };
        let mut reader = cache(&scope)
            .wrap_reader(source, TrackScope::new(1).with_revision(99))
            .expect("reader");
        assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Chunk(_))));
        let canonical = reader.key().clone();
        if variants {
            reader.inner.variant = Some(2);
        } else {
            reader.inner.decoder.revision = 1;
        }
        reader.inner.decoder.offset = 1_000.;
        let ChunkOutcome::Chunk(chunk) = reader.next_chunk().expect("stale chunk is delivered")
        else {
            panic!("chunk");
        };
        assert_eq!(&chunk.samples[..2], &[1_003., -1_003.]);
        assert_eq!(reader.key(), &canonical);
        assert!(matches!(reader.next_chunk(), Ok(ChunkOutcome::Eof { .. })));
        assert!(!reader.cache().contains_page(&canonical, 0));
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
    let (_scope, mut reader) = setup();
    reader.inner.mapping = SourceSpan::new(8, 128, reader.spec().sample_rate, 120);
    reader.inner.end = 120;
    reader.inner.offset = 8.;
    drain(&mut reader, 1);
    assert_eq!(reader.position(), time(reader.spec(), 72));
    assert!(!reader.cache().contains_page(reader.key(), 0));
    let mut tail = [0.; 112];
    assert!(
        matches!(reader.read(&mut tail), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 112)
    );
    assert_eq!(reader.position(), time(reader.spec(), 128));
    reader.seek(time(reader.spec(), 64)).expect("cached seek");
    let mut output = [0.; 4];
    assert!(
        matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { source_span: Some(span), .. }) if span.start() == 64)
    );
    assert_eq!(output, [64., -64., 65., -65.]);
    assert_eq!((reader.inner.calls, reader.inner.seeks), (2, 0));
}

#[kithara::test]
fn mapping_admission_preserves_geometry_and_exact_endpoints() {
    for (start, step, change, denominator, rate, admitted) in [
        (0, 2, 0, 1, 48_000, false),
        (1, 2, 0, 2, 48_000, false),
        (0, 63, 2, 126, 48_000, false),
        (0, 441, 0, 480, 44_100, true),
    ] {
        let (_scope, mut reader) = setup();
        let span = SourceSpan::try_from((
            start,
            step,
            change,
            NonZeroU128::new(denominator).expect("denominator"),
            NonZeroU32::new(rate).expect("rate"),
            64,
        ))
        .expect("mapping");
        reader.inner.mapping = Some(span);
        reader.inner.end = PAGE;
        let mut output = [0.; PAGE * 2];
        let endpoint = span.position_at(64).expect("endpoint");
        assert!(
            matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { count, position, source_span }) if count.get() == output.len() && position == endpoint && source_span == Some(span))
        );
        assert_eq!(&output[..4], &[0., 0., 1., -1.]);
        assert_eq!(reader.position(), endpoint);
        assert_eq!(reader.cache().contains_page(reader.key(), 0), admitted);
        assert!(
            matches!(reader.read(&mut output), Ok(ReadOutcome::Eof { position }) if position == endpoint)
        );
    }
}

#[kithara::test]
fn mapped_resume_requires_an_exact_source_boundary() {
    for step in [2, 3] {
        let (_scope, mut reader) = setup();
        drain(&mut reader, 1);
        reader.seek(Duration::ZERO).expect("cached seek");
        drain(&mut reader, 1);
        reader.inner.mapping = SourceSpan::new(0, step * 200, reader.spec().sample_rate, 200);
        reader.inner.coarse_back = if step == 2 { 4 } else { 1 };
        reader.inner.pending = true;
        let target = time(reader.spec(), 64);
        let mut output = [0.; 8];
        assert!(
            matches!(reader.read(&mut output), Ok(ReadOutcome::Pending { position, .. }) if position == target)
        );
        if step == 2 {
            assert!(
                matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { count, source_span: Some(span), position }) if count.get() == 4 && span.start() == 64 && span.end() == 68 && position == time(reader.spec(), 68))
            );
            assert_eq!(&output[..4], &[32., -32., 33., -33.]);
        } else {
            assert!(reader.read(&mut output).is_err());
            assert_failed(&mut reader);
        }
    }
}

#[kithara::test]
fn a_terminal_event_after_a_prefix_blocks_the_next_cached_operation() {
    for operation in 0..5 {
        let (_scope, mut reader) = setup();
        drain(&mut reader, 1);
        reader.inner.fail_after_prefix = true;
        let span = SourceSpan::new(64, 66, reader.spec().sample_rate, 2).expect("span");
        let mut output = [0.; 4];
        assert!(
            matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { count, position, source_span }) if count.get() == 4 && position == time(reader.spec(), 66) && source_span == Some(span))
        );
        assert_eq!(output, [64., -64., 65., -65.]);
        let result = match operation {
            0 => reader.read(&mut output).map(|_| ()),
            1 => reader.next_chunk().map(|_| ()),
            2 => reader.seek(Duration::ZERO).map(|_| ()),
            3 => reader
                .read_reverse_planar(64, &mut [&mut output])
                .map(|_| ()),
            _ => {
                assert!(reader.pin_window(0..1).is_err());
                reader.read(&mut output).map(|_| ())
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
        assert_eq!((reader.inner.calls, reader.inner.seeks), (2, 0));
        assert_failed(&mut reader);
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
            let mut reader = cache
                .wrap_reader(source, TrackScope::new(1))
                .expect("reader");
            drain(&mut reader, 1);
            let key = reader.key().clone();
            let digest = key.params_hash();
            if let Some(previous) = previous.replace(key.clone()) {
                assert_eq!(previous == key, canonical.is_some());
            }
            reader.inner.switch = true;
            reader.inner.event_variant = None;
            drain(&mut reader, 1);
            assert_eq!(reader.key().params_hash(), digest);
            drain(&mut reader, 1);
            reader.seek(time(reader.spec(), 128)).expect("cached seek");
            let mut output = [0.; 2];
            assert!(reader.read(&mut output).is_ok());
            assert_eq!(
                output[0],
                if canonical.is_some() {
                    1_128.
                } else {
                    f32::from(variant) * 1_000. + 128.
                }
            );
            assert_eq!(
                reader.inner.calls,
                if canonical.is_some() && variant == 2 {
                    2
                } else {
                    3
                }
            );
            (_, cache) = reader.into();
        }
    }
}

#[kithara::test]
fn resident_geometry_outlives_trailing_pins_and_the_reader() {
    let (_scope, mut reader) = setup();
    let span = SourceSpan::try_from((
        0,
        441,
        NonZeroU128::new(480).expect("ratio"),
        NonZeroU32::new(44_100).expect("rate"),
        320,
    ))
    .expect("span")
    .with_render_revision(7)
    .with_mapping_revision(NonZeroU64::new(5));
    reader.inner.mapping = Some(span);
    drain(&mut reader, 5);
    assert!(reader.cache().contains_page(reader.key(), 0));
    for rewrap in [false, true] {
        if rewrap {
            let (inner, cache): (_, AudioCache<_>) = reader.into();
            reader = cache
                .wrap_reader(inner, TrackScope::new(1))
                .expect("rewrap");
        }
        reader.seek(time(reader.spec(), 1)).expect("cached seek");
        let mut output = [0.; 6];
        assert!(
            matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { source_span, .. }) if source_span == span.for_output_range(1..4))
        );
        assert_eq!(output, [1., -1., 2., -2., 3., -3.]);
        assert_eq!((reader.inner.calls, reader.inner.seeks), (5, 0));
    }
}

#[kithara::test]
fn incompatible_mapping_revisions_discard_only_the_partial_page() {
    for tail in [true, false] {
        let (_scope, mut reader) = setup();
        let rate = reader.spec().sample_rate;
        let span = SourceSpan::new(0, 128, rate, 128).expect("span");
        reader.inner.mapping = Some(span);
        reader.read(&mut [0.; 64]).expect("first half");
        reader.inner.mapping = Some(span.with_render_revision(1));
        reader.inner.end = if tail { 48 } else { 128 };
        let mut output = [0.; 192];
        reader.read(&mut output).expect("incompatible continuation");
        assert!(matches!(
            reader.read(&mut output),
            Ok(ReadOutcome::Eof { .. })
        ));
        assert!(!reader.cache().contains_page(reader.key(), 0));
        assert_eq!(reader.cache().contains_page(reader.key(), 1), !tail);
    }
}

#[kithara::test]
fn a_wider_generation_recalculates_its_window_before_a_resident_seek() {
    let scope = CancelScope::new(None);
    let mut seed = cache(&scope)
        .wrap_reader(
            Decoder {
                revision: 1,
                cursor: 9 * PAGE,
                ..Decoder::default()
            },
            TrackScope::new(1),
        )
        .expect("seed");
    let spec = seed.spec();
    seed.apply_discontinuity(SourceDiscontinuity::new(1, spec))
        .expect("generation");
    drain(&mut seed, 1);
    let key = seed.key().clone();
    let (_, cache): (_, AudioCache<_>) = seed.into();
    let mut reader = cache
        .wrap_reader(
            Decoder {
                spec: kithara_signal::AudioSpec::mono(spec.sample_rate),
                ..Decoder::default()
            },
            TrackScope::new(1),
        )
        .expect("mono reader");
    assert!(
        matches!(reader.read(&mut [0.; PAGE]), Ok(ReadOutcome::Frames { count, .. }) if count.get() == PAGE)
    );
    reader.inner.spec = spec;
    reader.inner.revision = 1;
    reader
        .seek(time(spec, 9 * PAGE))
        .expect("resident wider seek");
    assert_eq!(reader.key(), &key);
    let mut output = [0.; 4];
    assert!(
        matches!(reader.read(&mut output), Ok(ReadOutcome::Frames { count, .. }) if count.get() == 4)
    );
    assert_eq!(output, [576., -576., 577., -577.]);
    assert_eq!((reader.inner.calls, reader.inner.seeks), (1, 0));
}
