use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::atomic::{AtomicUsize, Ordering},
};

use kithara_audio::{
    ReadOutcome, SeekOutcome,
    mock::{AudioControlMock, AudioReadMock, AudioSessionMock, TestPcmReader},
};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_render::{
    PcmPacket,
    mock::{PacketRing, chunk},
};
use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer, SegmentId, SourceSpan};
use kithara_test_utils::{
    bufpool::pools,
    cancel_token, kithara,
    mock::{MockFn, Unimock, matching},
};

use super::{Clip, DfdLoad, DfdProgress, DfdSlice, DfdTail, LoadError, tail::tail_position};

#[kithara::test]
fn tail_seek_subtracts_the_reader_origin_once(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(NonZeroU32::new(48_000).expect("sample rate"));
    let origin = spec.duration_for(1_105).expect("encoder delay");
    let start = spec.duration_for(95_936).expect("attack");
    let end = Duration::from_secs(2);
    let stream_end = Duration::from_secs(3);
    let head = NonZeroUsize::new(64).expect("attack length");
    let mut reader = Unimock::new((
        AudioSessionMock::duration
            .each_call(matching!())
            .returns(Some(stream_end - start)),
        AudioSessionMock::visible_origin
            .each_call(matching!())
            .returns(Some(start)),
        AudioSessionMock::media_origin
            .each_call(matching!())
            .returns(Some(origin)),
        AudioReadMock::spec.each_call(matching!()).returns(spec),
        AudioControlMock::seek
            .some_call(matching!(_))
            .returns(Ok(SeekOutcome::Landed {
                target: start,
                landed_at: start - Duration::from_millis(1),
            }))
            .once(),
        AudioReadMock::read
            .some_call(matching!(_))
            .answers_arc(Arc::new(move |_, samples| {
                samples.fill(0.25);
                Ok(ReadOutcome::Frames {
                    count: head,
                    position: end,
                    source_span: None,
                })
            }))
            .once(),
    ));
    let request = DfdLoad::new(head).with_start(start);
    let frames = NonZeroUsize::new(48_064).expect("remaining frames");
    let past = request.clone().with_frames(frames.saturating_add(1));
    assert!(matches!(
        past.open(&mut reader, &pools(), &cancel_token),
        Err(LoadError::PastEnd { duration }) if duration == stream_end
    ));
    let requests = [request.with_frames(frames), DfdLoad::new(head)];
    let mut loader =
        DfdLoad::open_many(&requests, head, &mut reader, &pools(), &cancel_token).expect("open");
    let DfdProgress::Ready(bank) = loader.step().expect("load") else {
        panic!("buffered head");
    };
    let slice = bank.slice(0).expect("slot");
    assert_eq!(slice.total_frames(), frames.get());
    assert_eq!(
        bank.slice(1).expect("inferred").total_frames(),
        frames.get()
    );
    assert_eq!(slice.source_start(), 95_936);
    let position = tail_position(slice).expect("worker position");
    assert_eq!(origin + position, end);
}

#[kithara::test]
fn implicit_start_accepts_late_visible_origin(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(NonZeroU32::new(48_000).expect("sample rate"));
    let origin = spec.duration_for(1_024).expect("priming");
    let head = NonZeroUsize::new(64).expect("head");
    let mut reader = Unimock::new((
        AudioSessionMock::duration
            .each_call(matching!())
            .returns(None),
        AudioSessionMock::visible_origin
            .each_call(matching!())
            .returns(None),
        AudioSessionMock::media_origin
            .each_call(matching!())
            .returns(Some(origin)),
        AudioReadMock::spec.each_call(matching!()).returns(spec),
        AudioControlMock::seek
            .each_call(matching!(_))
            .answers_arc(Arc::new(|_, target| {
                Ok(SeekOutcome::Landed {
                    target,
                    landed_at: target,
                })
            })),
        AudioReadMock::read
            .each_call(matching!(_))
            .answers_arc(Arc::new(move |_, samples| {
                samples.fill(0.25);
                let count = NonZeroUsize::new(samples.len()).expect("read capacity");
                let frames = u64::try_from(samples.len()).expect("short block");
                Ok(ReadOutcome::Frames {
                    count,
                    position: spec.duration_for(1_024 + frames).expect("block end"),
                    source_span: None,
                })
            })),
    ));
    let request = DfdLoad::new(head).with_frames(head.saturating_add(64));
    let mut loader = request
        .open(&mut reader, &pools(), &cancel_token)
        .expect("open");
    let DfdProgress::Ready(bank) = loader.step().expect("load") else {
        panic!("buffered head");
    };
    let slice = bank.slice(0).expect("slot");
    assert_eq!(slice.source_start(), 1_024);
    assert_eq!(
        origin + tail_position(slice).expect("tail"),
        spec.duration_for(1_088).expect("boundary")
    );
    let load = super::Load::new(head).with_frames(head);
    let implicit = load
        .open(&mut reader, &pools(), cancel_token.clone())
        .expect("open");
    assert!(matches!(
        implicit.step(&mut reader),
        Ok(super::Progress::Ready(_))
    ));
    let explicit = load
        .with_start(Duration::ZERO)
        .open(&mut reader, &pools(), cancel_token)
        .expect("seek");
    assert!(matches!(
        explicit.step(&mut reader),
        Err(LoadError::Landing)
    ));
}

#[kithara::test]
fn explicit_slice_seeks_directly_into_a_retained_stream(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let start = Duration::from_secs(1);
    let head = NonZeroUsize::new(64).expect("head");
    let mut reader = Unimock::new((
        AudioSessionMock::duration
            .each_call(matching!())
            .returns(Some(Duration::from_millis(800))),
        AudioSessionMock::visible_origin
            .each_call(matching!())
            .returns(None),
        AudioSessionMock::media_origin
            .each_call(matching!())
            .returns(Some(Duration::from_millis(700))),
        AudioReadMock::spec.each_call(matching!()).returns(spec),
        AudioControlMock::seek
            .some_call(matching!(_))
            .answers_arc(Arc::new(move |_, target| {
                assert_eq!(target, start);
                Ok(SeekOutcome::Landed {
                    target,
                    landed_at: start,
                })
            }))
            .once(),
        AudioReadMock::read
            .some_call(matching!(_))
            .answers_arc(Arc::new(move |_, samples| {
                samples.fill(0.5);
                Ok(ReadOutcome::Frames {
                    count: head,
                    position: Duration::from_millis(1_064),
                    source_span: None,
                })
            }))
            .once(),
    ));
    let request = DfdLoad::new(head).with_start(start).with_frames(head);
    let mut loader = request
        .open(&mut reader, &pools(), &cancel_token)
        .expect("direct seek");
    let DfdProgress::Ready(bank) = loader.step().expect("load") else {
        panic!("buffered head");
    };
    assert_eq!(bank.slice(0).expect("slot").source_start(), 1_000);
}

#[kithara::test]
fn shared_heads_reject_a_gap_between_reads(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let head = NonZeroUsize::new(4).expect("head");
    let requests = [
        DfdLoad::new(head),
        DfdLoad::new(head).with_start(Duration::from_millis(4)),
    ];
    for mapped in [false, true] {
        let mut reader = Unimock::new((
            AudioSessionMock::duration
                .each_call(matching!())
                .returns(Some(Duration::from_millis(16))),
            AudioSessionMock::visible_origin
                .each_call(matching!())
                .returns(Some(Duration::ZERO)),
            AudioSessionMock::media_origin
                .each_call(matching!())
                .returns(Some(Duration::ZERO)),
            AudioReadMock::spec.each_call(matching!()).returns(spec),
            AudioControlMock::seek
                .some_call(matching!(_))
                .returns(Ok(SeekOutcome::Landed {
                    target: Duration::ZERO,
                    landed_at: Duration::ZERO,
                }))
                .once(),
            AudioReadMock::read
                .each_call(matching!(_))
                .answers_arc(Arc::new(move |_, samples| {
                    let (start, end) = match samples.len() {
                        8 => (0, 2),
                        6 => (4, 10),
                        _ => panic!("unexpected read"),
                    };
                    let frames = end - start;
                    let count = usize::try_from(frames).expect("small block");
                    samples[..count].fill(0.25);
                    let source_span = if mapped {
                        Some(SourceSpan::new(start, end, spec.sample_rate, frames).expect("span"))
                    } else {
                        None
                    };
                    Ok(ReadOutcome::Frames {
                        source_span,
                        count: NonZeroUsize::new(count).expect("nonempty block"),
                        position: Duration::from_millis(if mapped && start != 0 { 8 } else { end }),
                    })
                })),
        ));
        let budget = NonZeroUsize::new(8).expect("merged range");
        let mut loader =
            DfdLoad::open_many(&requests, budget, &mut reader, &pools(), &cancel_token)
                .expect("open");
        assert!(matches!(
            loader.step(),
            Err(LoadError::Discontinuity {
                expected: 2,
                actual: 4
            })
        ));
        assert!(matches!(loader.step(), Err(LoadError::Finished)));
    }
}

#[kithara::test]
fn tail_admission_checks_encoder_delay_before_raw_offsets() {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let origin = Duration::from_millis(23);
    let pcm = PlanarBuffer::new(&pools(), spec, FrameCount::new(64)).expect("head");
    let head = Clip::try_new(Arc::new(pcm)).expect("clip");
    let slice = DfdSlice::try_new(head, 23, 128, None)
        .expect("slice")
        .with_media_origin(Some(origin));
    assert_eq!(
        tail_position(&slice).expect("seek"),
        Duration::from_millis(64)
    );
    for (offset, media_origin, accepted) in [
        (64, Some(Duration::ZERO), false),
        (64, None, false),
        (87, Some(origin), true),
    ] {
        let mut ring = PacketRing::new(spec, Duration::from_secs(1), 2);
        let mut packet = chunk(spec, SegmentId::FIRST, 0, offset, &[0.5; 64]);
        packet.meta.media_origin = media_origin;
        ring.push(PcmPacket::Chunk(Box::new(packet)));
        let tail = DfdTail::new(ring.receiver.take().expect("receiver"));
        assert_eq!(tail.covers(&slice), accepted);
    }
}

#[kithara::test]
fn shared_heads_reject_origin_changes_during_first_read_and_later_reads(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let origin = Duration::from_millis(23);
    let head = NonZeroUsize::new(64).expect("head");
    let budget = NonZeroUsize::new(128).expect("bank");
    for (second, switch_at) in [(87, 1), (87, 2), (151, 2)] {
        let reads = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&reads);
        let completed = Arc::clone(&reads);
        let mut reader = Unimock::new((
            AudioSessionMock::duration
                .each_call(matching!())
                .returns(Some(Duration::from_secs(1))),
            AudioSessionMock::visible_origin
                .each_call(matching!())
                .returns(Some(origin)),
            AudioSessionMock::media_origin
                .each_call(matching!())
                .answers_arc(Arc::new(move |_| {
                    Some(if observed.load(Ordering::Relaxed) < switch_at {
                        origin
                    } else {
                        Duration::ZERO
                    })
                })),
            AudioReadMock::spec.each_call(matching!()).returns(spec),
            AudioControlMock::seek
                .each_call(matching!(_))
                .answers_arc(Arc::new(|_, target| {
                    Ok(SeekOutcome::Landed {
                        target,
                        landed_at: target,
                    })
                })),
            AudioReadMock::read
                .each_call(matching!(_))
                .answers_arc(Arc::new(move |_, samples| {
                    let end = match reads.fetch_add(1, Ordering::Relaxed) {
                        0 => {
                            let capacity = if second == 87 { budget } else { head };
                            assert_eq!(samples.len(), capacity.get());
                            87
                        }
                        1 => second + 64,
                        _ => panic!("unexpected read"),
                    };
                    samples[..head.get()].fill(0.25);
                    Ok(ReadOutcome::Frames {
                        count: head,
                        position: Duration::from_millis(end),
                        source_span: None,
                    })
                })),
        ));
        let requests = [
            DfdLoad::new(head).with_start(origin),
            DfdLoad::new(head).with_start(Duration::from_millis(second)),
        ];
        let mut loader =
            DfdLoad::open_many(&requests, budget, &mut reader, &pools(), &cancel_token)
                .expect("open");
        assert!(matches!(
            loader.step(),
            Err(LoadError::OriginChanged { expected, actual })
                if expected == Some(origin) && actual == Some(Duration::ZERO)
        ));
        assert_eq!(completed.load(Ordering::Relaxed), switch_at);
        assert!(matches!(loader.step(), Err(LoadError::Finished)));
    }
}

#[kithara::test]
fn tail_seek_rejects_nonpositive_media_positions() {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let pcm = PlanarBuffer::new(&pools(), spec, FrameCount::new(64)).expect("head");
    let head = Clip::try_new(Arc::new(pcm)).expect("clip");
    let slice = DfdSlice::try_new(head, 23, 128, None).expect("slice");
    for millis in [87, 88] {
        let shifted = slice
            .clone()
            .with_media_origin(Some(Duration::from_millis(millis)));
        assert!(tail_position(&shifted).is_err());
    }
}

#[kithara::test]
fn unknown_origin_preserves_raw_tail_coordinates(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let mut reader = TestPcmReader::with_samples(spec, vec![0.25; 128]);
    let request = DfdLoad::new(NonZeroUsize::new(64).expect("head"));
    let mut loader = request
        .open(&mut reader, &pools(), &cancel_token)
        .expect("open");
    let DfdProgress::Ready(bank) = loader.step().expect("load") else {
        panic!("buffered head");
    };
    let slice = bank.slice(0).expect("slot");
    assert_eq!(
        tail_position(slice).expect("sequential open"),
        Duration::ZERO
    );
    for origin in [None, Some(Duration::ZERO)] {
        let mut ring = PacketRing::new(spec, Duration::from_secs(1), 2);
        let mut packet = chunk(spec, SegmentId::FIRST, 0, 64, &[0.5; 64]);
        packet.meta.media_origin = origin;
        ring.push(PcmPacket::Chunk(Box::new(packet)));
        let tail = DfdTail::new(ring.receiver.take().expect("receiver"));
        assert_eq!(tail.covers(slice), origin.is_none());
    }
}

#[kithara::test]
fn sequential_tail_keeps_the_packet_that_contains_the_boundary() {
    let spec = AudioSpec::mono(NonZeroU32::new(1_000).expect("sample rate"));
    let mut ring = PacketRing::new(spec, Duration::from_secs(1), 8);
    let mut tail = DfdTail::new(ring.receiver.take().expect("receiver"));
    assert!(!tail.advance_to(43));
    for offset in (0..48).step_by(8) {
        let mut packet = chunk(spec, SegmentId::FIRST, offset, offset, &[0.5; 8]);
        packet.meta.media_origin = None;
        ring.push(PcmPacket::Chunk(Box::new(packet)));
    }
    assert!(!tail.advance_to(43));
    assert!(tail.advance_to(43));
    let first = tail.receiver.next_chunk_info().expect("tail packet");
    assert_eq!(first.frame_range(), 40..48);
}
