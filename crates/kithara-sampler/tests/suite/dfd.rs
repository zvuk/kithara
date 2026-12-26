use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio::{
    AudioConfig, AudioRead, NoResamplerBackend, PendingReason, ReadOutcome, SeekOutcome,
    mock::{AudioControlMock, AudioReadMock, AudioSessionMock, TestPcmReader},
};
use kithara_dsp::filter::Response;
use kithara_file::{File, FileConfig, FileSrc};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_render::{
    LaneId, PcmPacket, PlayWorker, PlayWorkerConfig, TrackConfig,
    mock::{PacketRing, chunk},
};
use kithara_sampler::{
    Adsr, Command, DfdDispatcher, DfdError, DfdLoad, DfdProgress, DfdSlice, DfdTail, Direction,
    Lfo, LfoWave, LoadError, ModRoute, ModSource, ModTarget, Refusal, SampleBacking, SamplerConfig,
    SlotId, Start, SubmitError, VoiceFilter,
};
use kithara_signal::{AudioSpec, SegmentId, SessionFrame};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    cancel_token, cancel_token_cancelled, kithara,
    mock::{MockFn, Unimock, matching},
    temp_dir,
};

use super::{
    support::{RATE, Rig, applied_at, bits, count, hz, mono_clip},
    voices::{play, refused},
};

const FRAMES: usize = 256;
const HEAD: usize = 64;

#[kithara::test]
fn dfd_load_observes_cancellation_from_a_pending_read(cancel_token: CancelToken) {
    let cancel = cancel_token.clone();
    let pending = std::sync::atomic::AtomicBool::new(true);
    let spec = AudioSpec::mono(hz(RATE));
    let mut reader = Unimock::new((
        AudioSessionMock::media_origin
            .each_call(matching!())
            .returns(None),
        AudioSessionMock::visible_origin
            .each_call(matching!())
            .returns(None),
        AudioSessionMock::duration
            .each_call(matching!())
            .returns(None),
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
            .answers_arc(Arc::new(move |_, _| {
                if !pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    cancel.cancel();
                }
                Ok(ReadOutcome::Pending {
                    reason: PendingReason::Buffering,
                    position: Duration::ZERO,
                })
            })),
    ));
    let request = DfdLoad::new(count(8)).with_frames(count(64));
    let mut loader = request
        .open(&mut reader, &pools(), &cancel_token)
        .expect("seek");
    assert!(matches!(loader.step(), Ok(DfdProgress::Pending)));
    assert!(matches!(loader.step(), Err(LoadError::Cancelled)));
    assert!(matches!(loader.step(), Err(LoadError::Finished)));
}

#[kithara::test(tokio)]
async fn dfd_heads_keep_exact_source_ranges_and_refuse_invalid_loops(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(hz(RATE));
    let samples: Vec<_> = (0..256_u16).map(f32::from).collect();
    let mut reader = TestPcmReader::with_samples(spec, samples.clone());
    let start = spec.duration_for(48).expect("source offset");
    let load = DfdLoad::new(count(16))
        .with_start(start)
        .with_frames(count(64))
        .with_loop_span(40..48);
    let dfd = load
        .load(&mut reader, &pools(), &cancel_token)
        .await
        .expect("heads");
    let dfd = dfd.slice(0).expect("first slot");
    assert_eq!((dfd.source_start(), dfd.total_frames()), (48, 64));
    assert_eq!(
        dfd.attack_head().clip().pcm().channel(0).expect("mono"),
        &samples[48..64]
    );
    let (at, head) = dfd.loop_head().expect("loop head");
    assert_eq!(*at, 40);
    assert_eq!(
        head.clip().pcm().channel(0).expect("mono"),
        &samples[88..96]
    );
    let clipped = DfdLoad::new(count(16)).with_frames(count(8));
    let clipped = clipped
        .load(&mut reader, &pools(), &cancel_token)
        .await
        .expect("short head");
    let clipped = clipped.slice(0).expect("short slot");
    assert_eq!(clipped.attack_head().region().len(), 8);
    assert!(clipped.is_fully_resident());
    for (lo, hi) in [(12, 12), (20, 12), (60, 65)] {
        let invalid = DfdLoad::new(count(8))
            .with_frames(count(64))
            .with_loop_span(lo..hi);
        assert!(matches!(
            invalid.open(&mut reader, &pools(), &cancel_token),
            Err(LoadError::Dfd(DfdError::LoopBounds { .. }))
        ));
    }
    let long_loop = DfdLoad::new(count(8)).with_loop_span(16..25);
    assert!(matches!(
        long_loop.open(&mut reader, &pools(), &cancel_token),
        Err(LoadError::LoopHead {
            frames: 9,
            head_frames: 8
        })
    ));
    let head = mono_clip(&[1.0; 8], hz(RATE));
    let other = mono_clip(&[1.0; 8], hz(RATE / 2));
    assert!(matches!(
        DfdSlice::try_new(head.clone(), 0, 64, Some((16, other))),
        Err(DfdError::LoopSpecMismatch)
    ));
    assert!(matches!(
        DfdSlice::try_new(head, 0, 64, Some((60, mono_clip(&[1.0; 8], hz(RATE))))),
        Err(DfdError::LoopBounds { .. })
    ));
}

#[kithara::test]
fn dfd_stream_capacity_recovers_after_stop_and_resident_heads_allow_reverse() {
    let head = mono_clip(&[1.0, 2.0, 3.0, 4.0], hz(RATE));
    let streamed = DfdSlice::try_new(head.clone(), 0, 32, None).expect("head");
    let bound = |backing| Command::Bind {
        slot: SlotId(0),
        backing: Some(backing),
    };
    let mut zero = Rig::new(SamplerConfig::builder().dfd_streams(0).build());
    zero.next(vec![bound(streamed.clone().into())]);
    play(&mut zero, 0, 0, |s| s);
    assert_eq!(zero.render(1), [0.0]);
    assert_eq!(zero.outcomes()[1].1, refused(Refusal::DfdStreams));
    let mut r = Rig::new(SamplerConfig::builder().dfd_streams(1).build());
    r.next(vec![bound(streamed.into())]);
    let (voice, _) = play(&mut r, 0, 0, |s| s);
    r.at(2, vec![Command::Stop(voice)]);
    play(&mut r, 2, 0, |s| s);
    assert_eq!(r.render(4), [1.0, 2.0, 1.0, 2.0]);
    assert_eq!(r.last_report.active_voices(), 1);
    let fully = DfdSlice::try_new(head, 0, 4, None).expect("resident DFD");
    zero.next(vec![bound(fully.into())]);
    play(&mut zero, 1, 0, |s| s.with_direction(Direction::Reverse));
    assert_eq!(zero.render(4), [4.0, 3.0, 2.0, 1.0]);
    assert_eq!(zero.last_report.active_voices(), 0);
}

fn abandon_tail(tail: DfdTail, lane: LaneId, retry: bool) {
    let mut rig = Rig::new(SamplerConfig::builder().build());
    rig.render(1);
    let mut batch = rig.control.batch();
    let voice = batch.start(Start::new(SlotId(0))).expect("start");
    batch
        .push(Command::AttachTail {
            voice,
            tail: Some(tail),
        })
        .expect("attach");
    let error = batch
        .submit_at(&rig.applied, SessionFrame::new(0))
        .expect_err("late submission");
    assert!(rig.control.reclaim_dfd().is_empty());
    if retry {
        let SubmitError::Late { commands, .. } = error else {
            panic!("late submission");
        };
        let mut batch = rig.control.batch();
        for command in commands {
            batch.push(command).expect("retry");
        }
    } else {
        drop(error);
    }
    assert_eq!(rig.control.reclaim_dfd(), [lane]);
    assert!(rig.control.reclaim_dfd().is_empty());
}

fn render_tail(
    backing: SampleBacking,
    tail: Option<DfdTail>,
    blocks: &[usize],
) -> (Vec<u32>, Vec<LaneId>) {
    let mut rig = Rig::new(SamplerConfig::builder().build());
    let bound = rig.control.bind(SlotId(0), backing).expect("bind");
    let adsr = Adsr::builder().sustain(0.8).build();
    let start = Start::new(SlotId(0)).with_rate(1.25).with_adsr(adsr);
    let start = start.with_filter(VoiceFilter::svf(Response::LowPass, 8_000.0, 0.7));
    let start = start.with_lfo(Lfo::new(LfoWave::Sine, 5.0));
    let start = start.with_routes(vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.2)]);
    let mut cmds = rig.control.batch();
    let voice = cmds.start(start).expect("mint");
    if tail.is_some() {
        cmds.push(Command::AttachTail { voice, tail })
            .expect("attach");
    }
    let began = cmds
        .submit_at(&rig.applied, SessionFrame::new(8))
        .expect("timed start");
    assert_eq!(rig.render(8), [0.0; 8]);
    let mut out = Vec::new();
    for &frames in blocks {
        out.extend(rig.render(frames));
        assert_eq!(rig.last_report.tail_underruns(), 0);
        assert_eq!(rig.last_report.tail_failures(), 0);
    }
    let stopped = rig.next(vec![Command::Stop(voice)]);
    assert_eq!(rig.render(4), [0.0; 4]);
    let expected =
        [(bound, 0), (began, 8), (stopped, 168)].map(|(seq, frame)| (seq, applied_at(frame)));
    assert_eq!(rig.outcomes(), expected);
    (bits(&out), rig.control.reclaim_dfd())
}

#[kithara::test(tokio, native, flash(false))]
async fn dfd_admission_tail_continuity_underrun_and_retirement(
    cancel_token: CancelToken,
    cancel_token_cancelled: CancelToken,
    temp_dir: TestTempDir,
) {
    let pcm: Vec<f32> = (0..FRAMES)
        .map(|i| f32::from(u16::try_from(i + 1).expect("fixture frame")) / 256.0)
        .collect();
    let reader = || TestPcmReader::with_samples(AudioSpec::mono(hz(RATE)), pcm.clone());
    let t80 = reader().spec().duration_for(80).expect("invariant: t");
    let mut wav = Vec::with_capacity(68 + FRAMES * 4);
    wav.extend_from_slice(b"RIFF<\x04\x00\x00WAVEfmt \x28\x00\x00\x00\xfe\xff\x01\x00");
    wav.extend_from_slice(b"\x80\xbb\x00\x00\x00\xee\x02\x00\x04\x00\x20\x00");
    wav.extend_from_slice(b"\x16\x00\x20\x00\x04\x00\x00\x00\x03\x00\x00\x00\x00\x00\x10\x00");
    wav.extend_from_slice(b"\x80\x00\x00\xaa\x00\x38\x9b\x71data\x00\x04\x00\x00");
    wav.extend(pcm.iter().copied().flat_map(f32::to_le_bytes));
    let load = DfdLoad::new(count(HEAD)).with_loop_span(96..160);
    let slice = load.load(&mut reader(), &pools(), &cancel_token).await;
    let slice = slice
        .expect("invariant: head")
        .slice(0)
        .expect("slot")
        .clone();
    assert_eq!(slice.attack_head().region().len(), HEAD);
    assert_eq!(slice.total_frames(), FRAMES);
    assert!(!slice.is_fully_resident());
    let head = slice.attack_head().clip().pcm();
    assert_eq!(head.channel(0).expect("invariant: mono"), &pcm[..HEAD]);
    let (at, loop_head) = slice.loop_head().expect("invariant: loop");
    assert_eq!((*at, loop_head.region().len()), (96, HEAD));
    let mut source = reader();
    let first_load = DfdLoad::new(count(16)).with_frames(count(40));
    let second_load = DfdLoad::new(count(16))
        .with_frames(count(32))
        .with_start(t80);
    let clip = DfdLoad::open_many(
        &[first_load, second_load],
        count(32),
        &mut source,
        &pools(),
        &cancel_token,
    )
    .expect("open heads")
    .finish()
    .await
    .expect("shared clip");
    let (first, second) = (
        clip.slice(0).expect("first"),
        clip.slice(1).expect("second"),
    );
    assert_eq!((first.source_start(), first.total_frames()), (0, 40));
    assert_eq!((second.source_start(), second.total_frames()), (80, 32));
    let cancelled = DfdLoad::new(count(8));
    let cancelled = cancelled.open(&mut source, &pools(), &cancel_token_cancelled);
    assert!(matches!(cancelled, Err(LoadError::Cancelled)));
    let bind = |slot, backing| Command::Bind {
        slot: SlotId(slot),
        backing: Some(backing),
    };
    let mut rig = Rig::new(SamplerConfig::builder().dfd_streams(1).build());
    rig.next(vec![bind(0, slice.clone().into()), bind(1, slice.into())]);
    let (reverse, seq) = play(&mut rig, 0, 0, |s| s.with_direction(Direction::Reverse));
    rig.render(4);
    assert_eq!(
        rig.outcomes().pop(),
        Some((seq, refused(Refusal::ReverseDfd(reverse))))
    );
    let (voice, _) = play(&mut rig, 4, 0, |s| s);
    let (_, busy) = play(&mut rig, 8, 1, |s| s);
    assert_eq!(rig.render(HEAD), pcm[..HEAD]);
    assert_eq!(
        rig.outcomes().pop(),
        Some((busy, refused(Refusal::DfdStreams)))
    );
    for cmd in [
        Command::Loop {
            voice,
            span: Some(0..HEAD + 1),
        },
        Command::Scrub {
            voice,
            position: 0.0,
        },
    ] {
        let seq = rig.next(vec![cmd]);
        assert_eq!(rig.render(8), [0.0; 8]);
        assert_eq!(rig.last_report.tail_underruns(), 8);
        assert_eq!(rig.outcomes(), [(seq, refused(Refusal::Unbuffered(voice)))]);
    }
    let path = temp_dir.write("tone.wav", &wav);
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let store = AssetStore::builder(worker.pools().clone());
    let store = store.backend(StorageBackend::Memory).build();
    let disp = DfdDispatcher::<TestPools>::try_new(worker.clone());
    let mut disp = disp.expect("invariant: dispatcher");
    let file = |path: &std::path::Path| {
        let src = FileSrc::Local(path.to_path_buf());
        let cfg = FileConfig::for_src(src).store(store.clone()).build();
        AudioConfig::<File<TestPools>, NoResamplerBackend>::for_stream(cfg).build()
    };
    let clip = mono_clip(&pcm, hz(RATE));
    for offset in [0, 17] {
        let start = reader().spec().duration_for(offset).expect("slice offset");
        let load = DfdLoad::new(count(HEAD)).with_start(start);
        let requests = [DfdLoad::new(count(HEAD)), load];
        let slots = DfdLoad::open_many(
            &requests,
            count(HEAD + 17),
            &mut reader(),
            &pools(),
            &cancel_token,
        )
        .expect("open heads")
        .finish()
        .await
        .expect("shared heads");
        let dfd = slots
            .slice(1)
            .expect("second slot")
            .clone()
            .with_media_origin(Some(Duration::ZERO));
        let resident = clip.slice(dfd.source_start()..FRAMES).expect("oracle");
        for _ in 0..3 {
            disp.request(file(&path), TrackConfig::default(), &dfd)
                .expect("open tail");
        }
        let mut tails = Vec::new();
        while tails.len() < 3 {
            tails.extend(disp.poll().map(|item| item.expect("invariant: tail")));
            kithara_platform::time::sleep(Duration::from_millis(5)).await;
        }
        let (oracle, _) = render_tail(resident.into(), None, &[160]);
        assert!(oracle.iter().any(|&v| v != 0));
        let (_, abandoned) = tails.remove(0);
        abandon_tail(abandoned.opened, abandoned.lane, offset != 0);
        disp.release(abandoned.lane)
            .expect("release abandoned lane");
        let (_, one_tail) = tails.remove(0);
        let (_, two_tail) = tails.remove(0);
        let (one, lanes_a) = render_tail(dfd.clone().into(), Some(one_tail.opened), &[160]);
        let (many, lanes_b) = render_tail(dfd.into(), Some(two_tail.opened), &[5, 11, 64, 80]);
        assert_eq!(lanes_a, [one_tail.lane]);
        assert_eq!(lanes_b, [two_tail.lane]);
        assert_eq!(one, oracle);
        assert_eq!(many, one);
        for lane in lanes_a.into_iter().chain(lanes_b) {
            disp.release(lane).expect("release");
        }
    }
    drop(disp);
    let stopped = kithara_platform::tokio::task::spawn_blocking(move || worker.shutdown_and_join());
    stopped.await.expect("join task").expect("worker shutdown");
}

#[kithara::test]
fn shared_heads_preserve_slot_order_bounds_and_source_offsets(cancel_token: CancelToken) {
    let spec = AudioSpec::mono(hz(RATE));
    let samples: Vec<_> = (0..256_u16).map(f32::from).collect();
    let mut reader = TestPcmReader::with_samples(spec, samples);
    let load = |offset| {
        DfdLoad::new(count(8))
            .with_start(spec.duration_for(offset).expect("fixture offset"))
            .with_frames(count(96))
    };
    let requests = [
        load(17).with_loop_span(64..68),
        load(13),
        load(81),
        load(17),
    ];
    assert!(matches!(
        load(180).open(&mut reader, &pools(), &cancel_token),
        Err(LoadError::PastEnd { .. })
    ));
    assert!(matches!(
        DfdLoad::open_many(&requests, count(19), &mut reader, &pools(), &cancel_token),
        Err(LoadError::Budget { budget: 19 })
    ));
    let mut loader = DfdLoad::open_many(&requests, count(20), &mut reader, &pools(), &cancel_token)
        .expect("12 attack frames and 8 distant frames");
    let DfdProgress::Ready(clip) = loader.step().expect("read") else {
        panic!("ready PCM")
    };
    assert!(matches!(loader.step(), Err(LoadError::Finished)));
    let slots: Vec<DfdSlice> = clip.into();
    assert_eq!(slots.len(), 4);
    let first = &slots[0];
    assert_eq!(first.source_start(), 17);
    assert_eq!(first.attack_head().region(), 4..12);
    let shared = first.attack_head().clip().pcm();
    assert_eq!(shared.frames().get(), 12);
    for index in [1, 3] {
        assert!(Arc::ptr_eq(shared, slots[index].attack_head().clip().pcm()));
    }
    let (at, head) = first.loop_head().expect("loop");
    assert_eq!((*at, head.region()), (64, 0..4));
    assert!(Arc::ptr_eq(
        head.clip().pcm(),
        slots[2].attack_head().clip().pcm()
    ));
    let mut rig = Rig::new(SamplerConfig::builder().dfd_streams(2).build());
    for (index, slice) in slots.into_iter().take(2).enumerate() {
        rig.next(vec![Command::Bind {
            slot: SlotId(index),
            backing: Some(slice.into()),
        }]);
    }
    play(&mut rig, 0, 0, |s| s);
    play(&mut rig, 2, 1, |s| s);
    assert_eq!(
        rig.render(10),
        [17.0, 18.0, 32.0, 34.0, 36.0, 38.0, 40.0, 42.0, 19.0, 20.0]
    );
    assert_eq!(rig.last_report.tail_underruns(), 2);
}

#[kithara::test]
fn tail_origin_change_fails_before_shifted_pcm_is_mixed() {
    let spec = AudioSpec::mono(hz(RATE));
    let origin = spec.duration_for(23).expect("encoder delay");
    let head = mono_clip(&[0.25; HEAD], hz(RATE));
    let slice = DfdSlice::try_new(head, 23, FRAMES, None)
        .expect("slice")
        .with_media_origin(Some(origin));
    let mut ring = PacketRing::new(spec, Duration::from_secs(1), 4);
    let mut first = chunk(spec, SegmentId::FIRST, 0, 87, &[0.5]);
    first.meta.media_origin = Some(origin);
    ring.push(PcmPacket::Chunk(Box::new(first)));
    let tail = DfdTail::new(ring.receiver.take().expect("receiver"));
    let mut rig = Rig::new(SamplerConfig::builder().build());
    rig.control.bind(SlotId(0), slice).expect("bind");
    let (voice, _) = rig
        .control
        .trigger_next(Start::new(SlotId(0)))
        .expect("trigger");
    rig.next(vec![Command::AttachTail {
        voice,
        tail: Some(tail),
    }]);
    assert_eq!(rig.render(HEAD), [0.25; HEAD]);
    assert_eq!(rig.render(1), [0.5]);
    let changed = chunk(spec, SegmentId::FIRST, 1, 65, &[0.75; 64]);
    ring.push(PcmPacket::Chunk(Box::new(changed)));
    assert_eq!(rig.render(1), [0.0]);
    assert_eq!(rig.last_report.tail_failures(), 1);
    assert_eq!(rig.last_report.tail_underruns(), 0);
}
