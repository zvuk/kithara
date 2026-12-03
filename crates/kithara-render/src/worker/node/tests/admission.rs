#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
use kithara_command::{ChannelConfig, channel};
use kithara_command::{Outcome, Publication, PublicationState, Rejection};
use kithara_signal::AudioChunkInfo;
use kithara_sync::SpeedCurve;
#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
use kithara_warp::{Pitch, Warp, WarpConfig, WarpControls};
use num_traits::ToPrimitive;

use super::*;
use crate::{LaneFrame, PcmReceiver};
#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
use crate::{LaneSetup, WarpSource, mock::PacketRing};

type Node = DecoderNode<ScriptedSource, TestPools>;

const AT: u64 = 256;

fn source() -> ScriptedSource {
    source_at(AudioSpec::new(2, NonZeroU32::new(44_100).expect("rate")))
}

fn source_at(spec: AudioSpec) -> ScriptedSource {
    let packets = [(0, 128), (128, 4096), (4224, 4096)].map(|(start, frames)| {
        let pcm: Vec<_> = (start..start + frames)
            .flat_map(|frame| {
                let sample = (f64::from(u32::try_from(frame).expect("small source frame")) * 0.03)
                    .sin()
                    .to_f32()
                    .expect("finite sample");
                [sample, -sample]
            })
            .collect();
        TrackStep::Produced(Fetch::data(chunk(
            spec,
            SegmentId::FIRST,
            start,
            start,
            &pcm,
        )))
    });
    ScriptedSource::new(packets)
}

fn at(frame: u64) -> LaneFrame {
    LaneFrame {
        segment: SegmentId::FIRST,
        frame,
    }
}

fn speed(value: f32) -> Batch<LaneProtocol> {
    Batch {
        basis: Vec::new(),
        commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(value))],
    }
}

fn capture(node: &mut Node, receiver: &mut PcmReceiver, through: u64) -> Vec<AudioChunk> {
    let mut output = Vec::new();
    for _ in 0..128 {
        while let Some(packet) = receiver.pop() {
            let PcmPacket::Chunk(chunk) = packet else {
                panic!("source remains healthy");
            };
            output.push(*chunk);
        }
        if node.source.cursor().frame >= through {
            return output;
        }
        assert_eq!(
            node.tick(),
            TickResult::Progress,
            "refill never waits for the publication owner"
        );
    }
    panic!("bounded source must cover the requested frame");
}

fn samples(chunks: &[AudioChunk], through: u64) -> Vec<f32> {
    chunks
        .iter()
        .flat_map(|chunk| {
            let frames = through
                .saturating_sub(chunk.meta.lane_frame)
                .min(u64::from(chunk.meta.frames));
            chunk.samples[..usize::try_from(frames).expect("short capture") * 2]
                .iter()
                .copied()
        })
        .collect()
}

fn assert_geometry(meta: AudioChunkInfo, revision: u64, accepted: bool) {
    let span = meta.source_span.expect("real Warp output geometry");
    assert_eq!(meta.segment, SegmentId::FIRST);
    let changed = accepted && meta.lane_frame >= AT;
    assert_eq!(meta.render_revision, if changed { revision } else { 0 });
    if accepted {
        assert!(meta.lane_frame >= AT || meta.lane_frame + u64::from(meta.frames) <= AT);
    }
    for offset in 0..=u64::from(meta.frames) {
        let frame = meta.lane_frame + offset;
        let source = if accepted && frame >= AT {
            AT + (frame - AT) * 2
        } else {
            frame
        };
        let (numerator, denominator) = span.source_ratio_at(offset).expect("exact source frame");
        assert_eq!(numerator, u128::from(source) * denominator.get());
    }
}

#[kithara::test(tokio)]
#[case::one_published(1, true)]
#[case::two_published(2, true)]
#[case::one_owner_delayed(1, false)]
#[case::two_owner_delayed(2, false)]
async fn shared_speed_admission_preserves_prefix_and_refills_past_the_decision(
    #[case] lanes: usize,
    #[case] publish: bool,
) {
    let (mut owner, participants) =
        Publication::new(NonZeroUsize::new(lanes).expect("participants"));
    let (mut control, mut control_rx, _control_lane) = prepared_node(source(), 1, 1).await;
    let control = capture(&mut control, &mut control_rx, 1024);
    let mut fixtures = Vec::new();
    for participant in participants {
        let (mut node, mut receiver, mut lane) = prepared_node(source(), 1, 1).await;
        let prefix = capture(&mut node, &mut receiver, 128);
        assert_eq!(node.source.cursor(), at(128));
        let seq = lane
            .propose(at(AT), speed(2.0), participant)
            .expect("candidate credit");
        node.synchronize()
            .expect("prepare without changing the law");
        assert_eq!(node.source.cursor(), at(128));
        assert!(lane.receipts().next().is_none());
        fixtures.push((node, receiver, lane, seq, prefix));
    }
    assert_eq!(owner.state(), PublicationState::Ready);
    if publish {
        owner
            .publish()
            .expect("single acceptance before either worker reaches T");
    } else {
        let (node, receiver, _, _, prefix) = &mut fixtures[0];
        prefix.extend(capture(node, receiver, AT));
        assert_eq!(node.source.cursor(), at(AT));
        node.synchronize().expect("expiry refuses without waiting");
        assert_eq!(owner.publish(), Err(PublicationState::Aborted));
        for (node, ..) in &mut fixtures {
            node.synchronize()
                .expect("late owner cannot resurrect a sibling");
        }
    }
    for (mut node, mut receiver, mut lane, seq, mut output) in fixtures {
        output.extend(capture(&mut node, &mut receiver, 1024));
        assert_eq!(samples(&output, AT), samples(&control, AT));
        if !publish {
            assert_eq!(samples(&output, 1024), samples(&control, 1024));
        }
        let mut next = 0;
        for chunk in output {
            assert_eq!(chunk.meta.lane_frame, next, "continuous PCM coverage");
            next += u64::from(chunk.meta.frames);
            assert_geometry(chunk.meta, seq.get(), publish);
        }
        let receipt = lane.receipts().next().expect("one terminal receipt");
        assert_eq!(receipt.seq(), seq);
        if publish {
            assert!(
                matches!(receipt.outcome(), Outcome::Applied { at: frame, .. } if *frame == at(AT))
            );
        } else {
            assert!(matches!(
                receipt.outcome(),
                Outcome::Rejected(Rejection::Aborted)
            ));
        }
        assert!(lane.receipts().next().is_none());
    }
}

#[kithara::test(tokio)]
#[case::invalid_law(false)]
#[case::producer_overtake(true)]
async fn a_second_worker_refusal_keeps_the_first_law_and_all_held_pcm(#[case] overtake: bool) {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two unique votes");
    let (mut node, mut receiver, mut lane) = prepared_node(source(), 1, 1).await;
    assert_eq!(node.tick(), TickResult::Progress);
    let admitted = receiver.next_chunk_info().expect("full ring");
    for _ in 0..32 {
        if node.pending.is_some() {
            break;
        }
        assert!(matches!(
            node.tick(),
            TickResult::Progress | TickResult::Backpressured
        ));
    }
    let pending = node.pending.as_ref().expect("produced beyond ring");
    let PcmPacket::Chunk(held) = &pending.packet else {
        panic!("pending PCM");
    };
    let meta = held.meta;
    let storage = held.samples.as_ptr();
    let pcm = held.samples.to_vec();
    let target = at(node.source.cursor().frame + 256);
    let seq = lane.propose(target, speed(2.0), first).expect("first vote");
    node.synchronize()
        .expect("first prepares beyond the produced frontier");
    assert_eq!(owner.state(), PublicationState::Preparing);
    let (mut other, mut other_rx, mut other_lane) = prepared_node(source(), 1, 1).await;
    let _ = capture(
        &mut other,
        &mut other_rx,
        if overtake { target.frame + 1 } else { 128 },
    );
    let second_seq = other_lane
        .propose(target, speed(if overtake { 2.0 } else { f32::NAN }), second)
        .expect("second vote");
    other
        .synchronize()
        .expect("refuse candidate without failing playback");
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    node.synchronize()
        .expect("observe second participant refusal");
    let pending = node.pending.as_ref().expect("old pending retained");
    let PcmPacket::Chunk(held) = &pending.packet else {
        panic!("pending PCM");
    };
    assert_eq!(held.meta, meta);
    assert_eq!(held.samples.as_ptr(), storage);
    assert_eq!(&held.samples[..], pcm);
    assert_eq!(receiver.next_chunk_info(), Some(admitted));
    let first_receipt = lane.receipts().next().expect("first receipt");
    assert_eq!(first_receipt.seq(), seq);
    assert!(matches!(
        first_receipt.outcome(),
        Outcome::Rejected(Rejection::Aborted)
    ));
    let second_receipt = other_lane.receipts().next().expect("second receipt");
    assert_eq!(second_receipt.seq(), second_seq);
    assert!(matches!(second_receipt.outcome(), Outcome::Rejected(Rejection::Late)) == overtake);
    assert!(
        matches!(
            second_receipt.outcome(),
            Outcome::Rejected(Rejection::Refused(TrackFailureKind::Render))
        ) == !overtake
    );
    let _ = capture(&mut node, &mut receiver, target.frame + 512);
}

#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
#[kithara::test(tokio)]
#[case::published(true)]
#[case::owner_delayed(false)]
async fn shared_native_keylock_admission_keeps_the_produced_prefix_and_refill(
    #[case] publish: bool,
) {
    let make = || {
        let spec = AudioSpec::new(2, NonZeroU32::new(8_000).expect("sample rate"));
        let pools = pools();
        let (sender, inbox) = channel(ChannelConfig::builder().build());
        let config = WarpConfig::builder()
            .speed(0.6)
            .render_quantum_frames(NonZeroUsize::new(512).expect("worker quantum"))
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .source_block_frames(NonZeroUsize::new(65_536).expect("source block"))
            .build();
        let source = WarpSource::new(
            source_at(spec),
            Warp::new((), &config).renderer(spec, pools.clone()),
            spec,
            pools.clone(),
            LaneSetup {
                inbox,
                preload_chunks: NonZeroUsize::MIN,
                declick: crate::consts::DEFAULT_DECLICK,
            },
        );
        let (receiver, producer) = PacketRing::new(spec, Duration::from_secs(1), 1).into_ends();
        (
            DecoderNode::new(
                source,
                producer,
                None,
                AudioChunkInfo {
                    spec,
                    ..Default::default()
                },
                None,
                pools,
                None,
            ),
            receiver,
            sender,
        )
    };
    let (mut owner, participants) =
        Publication::new(NonZeroUsize::new(2).expect("two native workers"));
    let mut fixtures = Vec::new();
    let mut target = None;
    for participant in participants {
        let (mut node, mut receiver, mut sender) = make();
        let prefix = capture(&mut node, &mut receiver, 1024);
        let latency = u64::try_from(node.engine_latency().get()).expect("native output latency");
        let boundary = at(node.source.cursor().frame + latency + 2048);
        assert_eq!(*target.get_or_insert(boundary), boundary);
        let seq = sender
            .propose(boundary, speed(0.8), participant)
            .expect("native proposal");
        node.synchronize()
            .expect("validate with live native output retained");
        fixtures.push((node, receiver, sender, seq, prefix));
    }
    let target = target.expect("common native boundary");
    assert_eq!(owner.state(), PublicationState::Ready);
    let through = target.frame + 1024;
    let (mut control, mut control_rx, _control_sender) = make();
    let control = capture(&mut control, &mut control_rx, through);
    let timed_control = if publish {
        let (mut reference, mut receiver, mut sender) = make();
        let seq = sender
            .send(When::At(target), speed(0.8))
            .expect("existing timed path");
        let output = capture(&mut reference, &mut receiver, through);
        let receipt = sender.receipts().next().expect("timed control applied");
        assert_eq!(receipt.seq(), seq);
        assert!(matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == target));
        Some(samples(&output, through))
    } else {
        None
    };
    if publish {
        owner
            .publish()
            .expect("both native workers protected the boundary");
    } else {
        let (node, receiver, _, _, output) = &mut fixtures[0];
        output.extend(capture(node, receiver, target.frame));
        assert_eq!(
            owner.state(),
            PublicationState::Aborted,
            "expiry precedes native output beyond T"
        );
        node.synchronize()
            .expect("native worker expires instead of waiting");
        assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    }
    for (mut node, mut receiver, mut sender, seq, mut output) in fixtures {
        let protected = output.last().map_or(0, |chunk| {
            chunk.meta.lane_frame + u64::from(chunk.meta.frames)
        });
        output.extend(capture(&mut node, &mut receiver, through));
        let unchanged = if publish { protected } else { through };
        if let Some(expected) = &timed_control {
            assert_eq!(
                samples(&output, through),
                *expected,
                "shared acceptance renders the same PCM as the existing timed path"
            );
        }
        assert_eq!(
            samples(&output, unchanged),
            samples(&control, unchanged),
            "produced native PCM is immutable"
        );
        let mut next = 0;
        for chunk in output {
            assert_eq!(
                chunk.meta.lane_frame, next,
                "native coverage stays continuous"
            );
            next += u64::from(chunk.meta.frames);
            let changed = publish && chunk.meta.lane_frame >= target.frame;
            if publish && !changed {
                assert!(next <= target.frame, "native PCM splits at T");
            }
            assert_eq!(
                chunk.meta.render_revision,
                if changed { seq.get() } else { 0 }
            );
        }
        let receipt = sender.receipts().next().expect("native terminal receipt");
        assert_eq!(receipt.seq(), seq);
        if publish {
            assert!(matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == target));
        } else {
            assert!(matches!(
                receipt.outcome(),
                Outcome::Rejected(Rejection::Aborted)
            ));
        }
    }
}

#[kithara::test(tokio)]
#[case::before_acceptance(false)]
#[case::after_acceptance(true)]
async fn finite_eof_returns_a_proposal_whose_frame_cannot_be_reached(#[case] publish: bool) {
    let mut finite = source();
    finite.steps.truncate(1);
    let (mut node, mut receiver, mut sender) = prepared_node(finite, 1, 1).await;
    let _ = capture(&mut node, &mut receiver, 128);
    let (mut owner, mut participants) = Publication::new(NonZeroUsize::MIN);
    let seq = sender
        .propose(at(4096), speed(2.0), participants.pop().expect("vote"))
        .expect("proposal");
    node.synchronize().expect("ready before EOF is known");
    assert_eq!(owner.state(), PublicationState::Ready);
    if publish {
        owner.publish().expect("accepted before source ends");
    }
    let mut eof = false;
    for _ in 0..32 {
        assert_eq!(node.tick(), TickResult::Progress);
        while let Some(packet) = receiver.pop() {
            let PcmPacket::Chunk(chunk) = packet else {
                panic!("natural EOF remains visible");
            };
            eof |= chunk.meta.end_of_track;
        }
        if eof {
            break;
        }
    }
    assert!(eof);
    assert_eq!(
        owner.state(),
        if publish {
            PublicationState::Published
        } else {
            PublicationState::Aborted
        }
    );
    let receipt = sender
        .receipts()
        .next()
        .expect("EOF returns candidate custody");
    assert_eq!(receipt.seq(), seq);
    if publish {
        assert!(matches!(
            receipt.outcome(),
            Outcome::Rejected(Rejection::Refused(TrackFailureKind::Render))
        ));
    } else {
        assert!(matches!(
            receipt.outcome(),
            Outcome::Rejected(Rejection::Aborted)
        ));
    }
    assert!(sender.receipts().next().is_none());
}
