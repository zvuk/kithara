use std::num::{NonZeroU64, NonZeroUsize};

use kithara_render::{
    LaneApplied, PcmPacket,
    mock::{PacketRing, chunk, envelope},
    rt::StreamShape,
};

use super::{
    gain::{ORIGIN, PreparedOutputs, prepared_outputs},
    *,
};
use crate::{CrossfadeCurve, CrossfadeLength::Seconds};

const PACKET: usize = 16;
const RECYCLE: usize = 1;
const STALE: usize = 4;
const PEER_PACKETS: usize = 8;
const CHECKED_FRAMES: usize = 24;
const REPLACEMENTS: [f32; 8] = [1.25, 1.5, 0.75, 1.125, 1.3, 0.9, 1.4, 1.1];
const ROUND_FRAMES: usize = 16;

fn lane_at(track: &Track, frame: u64) -> LaneFrame {
    LaneFrame {
        segment: track.segment.id,
        frame,
    }
}

fn ramp(index: usize) -> f32 {
    index.to_f32().expect("fixture index fits f32") / 1024.0
}

fn packet(
    spec: AudioSpec,
    segment: SegmentId,
    index: usize,
    value: fn(usize) -> f32,
) -> (PcmPacket, *const f32) {
    let samples: Vec<f32> = (0..PACKET)
        .flat_map(|frame| {
            let sample = value(index * PACKET + frame);
            [sample, sample]
        })
        .collect();
    let lane = u64::try_from(index * PACKET).expect("fixture lane frame");
    let chunk = chunk(spec, segment, lane, lane, &samples);
    let pointer = chunk.samples.as_ptr();
    (PcmPacket::Chunk(Box::new(chunk)), pointer)
}

fn identity(packet: &PcmPacket) -> *const f32 {
    let PcmPacket::Chunk(chunk) = packet else {
        panic!("fixture rings carry only PCM chunks");
    };
    chunk.samples.as_ptr()
}

/// The returned packet still holds the samples and geometry it was pushed
/// with: no stage rewrote, trimmed or resliced it.
fn assert_untouched(packet: &PcmPacket, index: usize, value: fn(usize) -> f32) {
    let PcmPacket::Chunk(chunk) = packet else {
        panic!("fixture rings carry only PCM chunks");
    };
    let lane = u64::try_from(index * PACKET).expect("fixture lane frame");
    assert_eq!((chunk.meta.lane_frame, chunk.frames()), (lane, PACKET));
    for (frame, [left, right]) in chunk.samples.as_chunks::<2>().0.iter().enumerate() {
        let sample = value(index * PACKET + frame).to_bits();
        assert_eq!([left.to_bits(), right.to_bits()], [sample, sample]);
    }
}

fn send_publish(mixer: &mut mock::MixerRig, at: SessionFrame, commands: Vec<DeckPart>) {
    let scope = mixer.scope;
    mixer
        .ring
        .scope(scope)
        .expect("live mixer scope")
        .send(
            When::At(at),
            Batch {
                basis: Vec::new(),
                commands,
            },
        )
        .expect("deck batch");
    mixer
        .ring
        .publish()
        .expect("published before the checked block");
}

fn drain_receipts(mixer: &mut mock::MixerRig) {
    while mixer.ring.receipt().is_some() {}
}

/// Replacing an unpublished exact speed plan on one sounding voice touches
/// only that voice's lane: the peer lane receives nothing, the peer slot keeps
/// reading the same chunk at a contiguous lane frame, the owner keeps one
/// applied speed and no candidate after every round and regains its lane
/// credit, and the audio callback renders both voices without allocating or
/// freeing.
#[kithara::test]
#[case::allocation(false)]
#[case::read_boundary(true)]
fn plan_replacement_keeps_the_peer_lane_and_the_callback_untouched(#[case] observe: bool) {
    let _observer = (!observe)
        .then(|| tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default()));
    let trace = observe.then(kithara_test_utils::test::usdt::scope);
    let here = std::thread::current().id();
    let read_events = |trace: &kithara_test_utils::test::usdt::Scope| {
        trace
            .events_of("pcm_consumed_segment")
            .into_iter()
            .filter(|event| event.thread == here)
            .collect::<Vec<_>>()
    };
    let mut outputs = prepared_outputs();
    let mut buffers = outputs.sample_buffers;
    buffers.sort_unstable();
    assert_ne!(buffers[0], buffers[1]);
    let credits = outputs
        .tracks
        .each_ref()
        .map(|track| track.lane.available());
    let peer = outputs.mixer.ends.snapshot.read().slots[1]
        .mark
        .expect("sounding peer mark");
    let peer_source = outputs.mixer.ends.snapshot.read().slots[1].source;
    for (round, speed) in REPLACEMENTS.into_iter().enumerate() {
        let PreparedOutputs {
            mixer,
            dispatcher,
            tracks,
            _lanes: lanes,
            ..
        } = &mut outputs;
        let offset = i64::try_from(round * ROUND_FRAMES).expect("small round offset");
        let now = frame(ORIGIN + 2 + offset);
        let candidate = with_mixer(mixer, dispatcher, now, |out| {
            tracks[0].apply(
                TrackCommand::AdmitSpeed {
                    speed: SpeedCurve::Constant(2.0),
                    at: frame(ORIGIN + 1_000_000 + offset),
                },
                out,
            )
        })
        .expect("admitted candidate")
        .expect("candidate sequence");
        lanes[0].prepare_timed(lane_at(&tracks[0], 0), |_| Ok(()));
        let replacement = with_mixer(mixer, dispatcher, now, |out| {
            tracks[0].apply(
                TrackCommand::SetSpeed {
                    speed: SpeedCurve::Constant(speed),
                    at: When::Next,
                },
                out,
            )
        })
        .expect("admitted replacement")
        .expect("replacement sequence");
        lanes[0].prepare_timed(lane_at(&tracks[0], 0), |_| Ok(()));
        with_mixer(mixer, dispatcher, now, |out| tracks[0].tick(now, out));
        assert!(matches!(
            tracks[0].lane_receipt(),
            Some(Settled::Rejected { seq, reason: Rejection::Aborted }) if seq == candidate
        ));
        assert_eq!(tracks[0].projected().speed(), speed);
        let due = lanes[0]
            .next_due(lane_at(&tracks[0], 0), 1)
            .expect("replacement reaches its own lane");
        assert_eq!(due.seq(), replacement);
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
        with_mixer(mixer, dispatcher, now, |out| tracks[0].tick(now, out));
        assert!(
            matches!(tracks[0].lane_receipt(), Some(Settled::Applied { seq, .. }) if seq == replacement)
        );
        assert!(tracks[0].lane_receipt().is_none());
        assert!(tracks[0].lane_commands.admission.is_none());
        assert_eq!(
            tracks.each_ref().map(|track| track.lane.available()),
            credits
        );
        assert!(!lanes[1].has_proposals());
        let operations = tracks[0].lane_commands.operations();
        assert_eq!(operations.len(), 1, "round {round}");
        assert_eq!(operations[0].seq, replacement);
        assert!(operations[0].applied);
        assert!(tracks[1].lane_commands.operations().is_empty());
        mixer
            .ring
            .publish()
            .expect("published before the checked block");
        let (mut left, mut right) = ([0.0; ROUND_FRAMES], [0.0; ROUND_FRAMES]);
        let mut render = || {
            mixer
                .block_frames(now, [&mut left, &mut right])
                .expect("bounded real processing");
        };
        if let Some(trace) = &trace {
            let before = read_events(trace).len();
            render();
            let events = read_events(trace);
            let reads = &events[before..];
            assert_eq!(reads.len(), 2, "one direct read per sounding voice");
            let mut actual: Vec<_> = reads
                .iter()
                .map(|event| {
                    assert_eq!(
                        event.field("sample_offset"),
                        Some(u64::try_from(2 * (1 + round * ROUND_FRAMES)).expect("sample offset"))
                    );
                    event.field("sample_start").expect("read buffer")
                        - event.field("sample_offset").expect("read offset") * 4
                })
                .collect();
            actual.sort_unstable();
            assert_eq!(
                actual.as_slice(),
                buffers.as_slice(),
                "replacement reads the producer packet buffers"
            );
        } else {
            assert_no_alloc::assert_no_alloc(render);
        }
        assert_eq!(left, [0.25; ROUND_FRAMES]);
        assert_eq!(right, left);
        assert!(mixer.ring.receipt().is_none());
        let rendered = u64::try_from((round + 1) * ROUND_FRAMES).expect("rendered frames");
        let snapshot = mixer.ends.snapshot.read();
        let mark = snapshot.slots[1].mark.expect("sounding peer mark");
        assert_eq!(mark.lane.segment, peer.lane.segment);
        assert_eq!(mark.lane.frame, peer.lane.frame + rendered);
        assert_eq!(snapshot.slots[1].source, peer_source);
    }
}

/// Adopting a new segment on one voice retires its stale reader packets
/// through the reverse ring, at most `recycle_per_block` per callback, with
/// their sample buffers and contents intact, so nothing copied them and the
/// last free happens on the producer side. The peer voice reads its own
/// pushed chunks in place: its mark advances one lane frame per session frame
/// on the original segment, the observed chunk is the pushed one, every
/// sample matches bit for bit, and its packets come back whole, untouched and
/// in order. No callback allocates or frees.
#[kithara::test]
fn stale_reader_retirement_returns_every_packet_off_the_callback() {
    let _observer = tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
    let mut declick = DeckMixerConfig::default().declick();
    declick.smooth_seconds = 0.0;
    let config = DeckMixerConfig::builder()
        .eq_bands(0)
        .declick(declick)
        .recycle_per_block(NonZeroUsize::new(RECYCLE).expect("recycle budget"))
        .build();
    let shape = StreamShape::new(NonZeroU32::new(64).expect("block"), mock::SAMPLE_RATE);
    let mut mixer = mock::MixerRig::new(config, shape, &pools()).expect("real processor");
    let spec = AudioSpec::stereo(mock::SAMPLE_RATE);
    let (old, current) = (SegmentId::FIRST, SegmentId::FIRST.next());
    let mut edited = PacketRing::new(spec, Duration::from_secs(1), PEER_PACKETS);
    let mut peer = PacketRing::new(spec, Duration::from_secs(1), PEER_PACKETS);
    let stale: Vec<_> = (0..STALE)
        .map(|index| {
            let (packet, pointer) = packet(spec, old, index, |_| 1.0);
            edited.push(packet);
            pointer
        })
        .collect();
    let peer_packets: Vec<_> = (0..PEER_PACKETS)
        .map(|index| {
            let (packet, pointer) = packet(spec, old, index, ramp);
            peer.push(packet);
            pointer
        })
        .collect();
    let instant = Fade::Crossfade(envelope(
        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5)
            .expect("instant envelope"),
    ));
    let mut parts = Vec::new();
    for (slot, ring) in [(A, &mut edited), (B, &mut peer)] {
        parts.push(DeckPart::Attach {
            item_id: TrackId::allocate(),
            slot,
            pcm: Box::new(ring.receiver.take().expect("fixture receiver")),
            segment: old,
        });
        parts.push(DeckPart::Start {
            slot,
            fade: instant,
        });
    }
    send_publish(&mut mixer, frame(0), parts);
    let (mut left, mut right) = ([0.0; 1], [0.0; 1]);
    mixer
        .block_frames(frame(0), [&mut left, &mut right])
        .expect("attachment frame");
    assert_eq!(left, [1.0]);
    drain_receipts(&mut mixer);
    for index in 0..2 {
        edited.push(packet(spec, current, index, |_| 0.0).0);
    }
    send_publish(
        &mut mixer,
        frame(1),
        vec![
            DeckPart::Stop {
                slot: A,
                fade: instant,
            },
            DeckPart::Adopt {
                slot: A,
                segment: current,
            },
            DeckPart::Start {
                slot: A,
                fade: instant,
            },
        ],
    );
    let (mut retired, mut consumed) = (Vec::new(), Vec::new());
    for at in 1..=CHECKED_FRAMES {
        let (mut left, mut right) = ([0.0; 1], [0.0; 1]);
        let start = frame(i64::try_from(at).expect("fixture frame"));
        assert_no_alloc::assert_no_alloc(|| {
            mixer
                .block_frames(start, [&mut left, &mut right])
                .expect("bounded real processing");
        });
        assert_eq!(left[0].to_bits(), ramp(at).to_bits(), "frame {at}");
        assert_eq!(right, left);
        drain_receipts(&mut mixer);
        let snapshot = mixer.ends.snapshot.read();
        let mark = snapshot.slots[1].mark.expect("sounding peer mark");
        let lane = u64::try_from(at + 1).expect("fixture lane frame");
        assert_eq!(
            (mark.lane.segment, mark.lane.frame),
            (old, lane),
            "frame {at}"
        );
        let source = snapshot.slots[1].source.expect("observed peer chunk");
        let chunk = u64::try_from((at + 1) / PACKET * PACKET).expect("fixture lane frame");
        assert_eq!(
            (source.segment, source.lane_frame),
            (old, chunk),
            "frame {at}"
        );
        assert_eq!(
            source.frames,
            u32::try_from(PACKET).expect("fixture frames")
        );
        let before = retired.len();
        while let Some(packet) = edited.returned() {
            if retired.len() < STALE {
                assert_untouched(&packet, retired.len(), |_| 1.0);
            }
            retired.push(identity(&packet));
        }
        assert!(retired.len() - before <= RECYCLE, "frame {at}");
        while let Some(packet) = peer.returned() {
            assert_untouched(&packet, consumed.len(), ramp);
            consumed.push(identity(&packet));
        }
    }
    assert!(retired.starts_with(&stale), "{retired:?} != {stale:?}");
    assert_eq!(consumed, peer_packets[..consumed.len()]);
    assert_eq!(consumed.len(), CHECKED_FRAMES / PACKET);
}

fn apply_history(track: &mut Track, history: Vec<(LaneFrame, SpeedCurve)>) -> Vec<Seq> {
    let segment = track.segment.id;
    history
        .into_iter()
        .map(|(at, speed)| {
            let seq = track
                .send_lane(LaneCommand::SetSpeed(speed), When::At(at))
                .expect("admitted speed history");
            assert_eq!(track.lane_commands.applied(seq, at, segment).count(), 1);
            seq
        })
        .collect()
}

fn consume_through(track: &mut Track, frame: u64) {
    let source = track.observed_source.expect("observed fixture source");
    let position = source
        .source_geometry()
        .and_then(|span| span.position_at(frame - source.lane_frame))
        .expect("consumed source position");
    track.mark = Some(SlotMark {
        session: SessionFrame::new(0),
        lane: lane_at(track, frame),
        position,
    });
}

type Projection = (
    [(Position, f64); 6],
    [SpeedCurve; 6],
    Option<SessionFrame>,
    u32,
    Option<SpeedCurve>,
);

fn project(track: &Track, rate: NonZeroU32) -> Projection {
    let frames = [0, 1, 2, 5, 12, 20];
    (
        frames.map(|at| track.planned(frame(at), rate).expect("planned position")),
        frames.map(|at| track.planned_law(frame(at)).expect("planned law")),
        track.planned_end(rate).expect("planned end"),
        track.consumed_speed().expect("consumed speed").to_bits(),
        track.prepared_speed().cloned(),
    )
}

fn approach(initial: f64, target: f64, time_constant: f64) -> SpeedCurve {
    SpeedCurve::Approach(
        kithara_signal::ExponentialApproach::new(initial, target, time_constant)
            .expect("finite fixture approach"),
    )
}

/// Folding applied speeds that a consumed constant speed supersedes changes
/// no projection: position, rate and restated law at every queried frame,
/// the planned end and the consumed speed stay bit for bit across steps,
/// approach and ramp history, an approaching future and an operation timed
/// on the next segment, while the history shrinks to the superseding
/// constant, the unconsumed future and the next segment.
#[kithara::test]
fn folding_superseded_speeds_keeps_every_projection() {
    let mut baseline = None;
    for fold in [false, true] {
        let (mut track, rate) = projecting_track();
        let (sender, _inbox) = lane();
        replace_lane_sender(&mut track.lane, sender);
        let at = |frame| lane_at(&track, frame);
        let next = LaneFrame {
            segment: track.segment.id.next(),
            frame: 1,
        };
        let history = vec![
            (at(1), SpeedCurve::Steps([(0, 1.1), (1, 0.9)].into())),
            (at(2), approach(0.9, 1.5, 2.0)),
            (
                at(3),
                SpeedCurve::Ramp {
                    to: 0.75,
                    frames: NonZeroU64::new(2).expect("nonempty ramp"),
                },
            ),
            (at(6), SpeedCurve::Constant(1.25)),
            (at(10), approach(1.25, 2.0, 4.0)),
            (next, SpeedCurve::Constant(0.8)),
        ];
        let sent = apply_history(&mut track, history);
        consume_through(&mut track, 8);
        if fold {
            track
                .lane_commands
                .fold_superseded_speeds(track.segment.id, 8);
            let mut kept: Vec<_> = track
                .lane_commands
                .operations()
                .iter()
                .map(|operation| operation.seq)
                .collect();
            kept.sort_unstable();
            assert_eq!(kept, sent[3..]);
        }
        let current = project(&track, rate);
        assert!(current.2.is_some(), "current segment has a projected end");
        track.select_segment(Segment::issued(next.segment, Some(Duration::ZERO), 1.0));
        let mut source = track.observed_source.expect("fixture source");
        source.segment = next.segment;
        track.observed_source = Some(source);
        track.source_basis = Some(source);
        consume_through(&mut track, 2);
        let next = project(&track, rate);
        assert!(next.2.is_some(), "next segment has a projected end");
        let projections = (current, next);
        if let Some(baseline) = &baseline {
            assert_eq!(&projections, baseline);
        } else {
            baseline = Some(projections);
        }
    }
}

/// Constant speeds scheduled in descending frame order give every earlier
/// frame a newer sequence. Once the consumed mark passes them all, only the
/// chronological anchor and the newest operation by sequence remain, at any
/// batch size, and no projection changes.
#[kithara::test]
#[case::five(5)]
#[case::eight(8)]
fn descending_constant_speeds_fold_to_two_operations(#[case] count: u64) {
    let (mut track, rate) = projecting_track();
    let (sender, _inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let history = (0..count)
        .map(|index| {
            let speed = 1.0 + index.to_f32().expect("small index") / 64.0;
            (
                lane_at(&track, count - index - 1),
                SpeedCurve::Constant(speed),
            )
        })
        .collect();
    let sent = apply_history(&mut track, history);
    consume_through(&mut track, count + 1);
    let before = project(&track, rate);
    track
        .lane_commands
        .fold_superseded_speeds(track.segment.id, count + 1);
    assert_eq!(project(&track, rate), before);
    let kept: Vec<_> = track
        .lane_commands
        .operations()
        .iter()
        .map(|operation| operation.seq)
        .collect();
    assert_eq!(kept, [sent[sent.len() - 1], sent[0]]);
}

/// A pending speed cannot displace the applied sequence maximum: its later
/// refusal must reveal the same prepared speed after consumed history folds.
#[kithara::test]
fn pending_speed_rejection_keeps_the_applied_prepared_speed() {
    let (mut track, _) = projecting_track();
    let (sender, mut inbox) = lane();
    replace_lane_sender(&mut track.lane, sender);
    let mut sent = Vec::new();
    for (at, speed) in [(10, 1.25), (0, 1.5), (30, 2.0)] {
        sent.push(
            track
                .send_lane(
                    LaneCommand::SetSpeed(SpeedCurve::Constant(speed)),
                    When::At(lane_at(&track, at)),
                )
                .expect("admitted speed"),
        );
    }
    inbox.drain();
    for expected in [sent[1], sent[0]] {
        let due = inbox
            .next_due(lane_at(&track, 0), 13)
            .expect("applied speed");
        assert_eq!(due.seq(), expected);
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
    }
    consume_through(&mut track, 12);
    track.settle_lane();
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .any(|operation| operation.seq == sent[2] && !operation.applied)
    );
    let due = inbox
        .next_due(lane_at(&track, 30), 1)
        .expect("pending speed");
    assert_eq!(due.seq(), sent[2]);
    due.refuse(kithara_audio::TrackFailureKind::Render);
    track.settle_lane();
    assert_eq!(track.prepared_speed(), Some(&SpeedCurve::Constant(1.5)));
    let kept: Vec<_> = track
        .lane_commands
        .operations()
        .iter()
        .map(|operation| {
            assert!(operation.applied);
            operation.seq
        })
        .collect();
    assert_eq!(kept, [sent[1], sent[0]], "only two applied speeds survive");
}
