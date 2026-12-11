use std::task::{Context, Waker};

use futures::channel::oneshot;
use kithara_command::{Outcome, Publication, PublicationState, Rejection};
use kithara_platform::sync::mpsc;
use kithara_signal::AudioChunkInfo;
use kithara_sync::SpeedCurve;
use num_traits::ToPrimitive;

use super::*;
use crate::{LaneFrame, PcmReceiver, dispatcher::LaneTask};

pub(super) type Node = DecoderNode<ScriptedSource, TestPools>;

const AT: u64 = 256;

pub(super) fn source() -> ScriptedSource {
    source_at(AudioSpec::stereo(NonZeroU32::new(44_100).expect("rate")))
}

pub(super) fn source_at(spec: AudioSpec) -> ScriptedSource {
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

pub(super) fn at(frame: u64) -> LaneFrame {
    LaneFrame {
        frame,
        segment: SegmentId::FIRST,
    }
}

pub(super) fn speed(value: f32) -> Batch<LaneProtocol> {
    Batch {
        basis: Vec::new(),
        commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(value))],
    }
}

pub(super) fn capture(
    node: &mut Node,
    receiver: &mut PcmReceiver,
    through: u64,
) -> Vec<AudioChunk> {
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
        let _ = node.poll_commands(&mut Context::from_waker(Waker::noop()));
        node.recycle();
        assert_eq!(
            node.tick(),
            TickResult::Progress,
            "refill never waits for the publication owner"
        );
    }
    panic!("bounded source must cover the requested frame");
}

pub(super) fn samples(chunks: &[AudioChunk], through: u64) -> Vec<f32> {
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

#[derive(Clone, Copy, Debug)]
enum DecisionOrder {
    OwnerFirst,
    WorkerFirst,
    Concurrent,
}

#[kithara::test(tokio)]
#[case::owner_first(DecisionOrder::OwnerFirst)]
#[case::worker_first(DecisionOrder::WorkerFirst)]
#[case::concurrent(DecisionOrder::Concurrent)]
async fn worker_expiry_and_publication_keep_both_pcm_laws_together(#[case] order: DecisionOrder) {
    let through = 1024;
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("unique votes");
    let (mut worker, mut worker_rx, mut worker_lane) = prepared_node(source(), 1, 1).await;
    let mut worker_output = capture(&mut worker, &mut worker_rx, 128);
    let (mut peer, mut peer_rx, mut peer_lane) = prepared_node(source(), 1, 1).await;
    let mut peer_output = capture(&mut peer, &mut peer_rx, 128);
    let credits = (worker_lane.available(), peer_lane.available());
    let worker_seq = worker_lane
        .propose(at(AT), speed(2.0), first)
        .expect("worker vote");
    let peer_seq = peer_lane
        .propose(at(AT), speed(2.0), second)
        .expect("peer vote");
    worker.synchronize().expect("worker prepares");
    peer.synchronize().expect("peer prepares");
    assert_eq!(owner.state(), PublicationState::Ready);
    assert_eq!(worker.source.cursor(), at(128));
    assert_eq!(peer.source.cursor(), at(128));
    let (entered, entering) = oneshot::channel();
    let (release, released) = mpsc::channel();
    let rendering = kithara_platform::tokio::task::spawn_sync(move || {
        entered
            .send(())
            .expect("worker reached the decision window");
        released.recv().expect("owner releases worker progress");
        let produced = capture(&mut worker, &mut worker_rx, through);
        (worker, worker_rx, produced)
    });
    entering.await.expect("worker owns its render loop");
    let (published, (worker, _worker_rx, produced)) = match order {
        DecisionOrder::OwnerFirst => {
            owner.publish().expect("owner wins before worker progress");
            release.send(()).expect("render accepted law");
            (true, rendering.await.expect("worker completes"))
        }
        DecisionOrder::WorkerFirst => {
            release.send(()).expect("owner stays delayed");
            let produced = rendering
                .await
                .expect("worker refills beyond expiry without owner");
            assert_eq!(owner.publish(), Err(PublicationState::Aborted));
            (false, produced)
        }
        DecisionOrder::Concurrent => {
            release.send(()).expect("race with worker expiry");
            let published = owner.publish().is_ok();
            (
                published,
                rendering.await.expect("worker completes independently"),
            )
        }
    };
    assert!(worker.source.cursor().frame >= through);
    assert_eq!(
        owner.state(),
        if published {
            PublicationState::Published
        } else {
            PublicationState::Aborted
        }
    );
    worker_output.extend(produced);
    peer_output.extend(capture(&mut peer, &mut peer_rx, through));
    let (mut control, mut control_rx, _control_lane) = prepared_node(source(), 1, 1).await;
    let control = capture(&mut control, &mut control_rx, through);
    let (mut reference, mut reference_rx, mut reference_lane) = prepared_node(source(), 1, 1).await;
    if published {
        reference_lane
            .send(When::At(at(AT)), speed(2.0))
            .expect("ordinary accepted control");
    }
    let reference = capture(&mut reference, &mut reference_rx, through);
    for (output, seq, sender) in [
        (worker_output, worker_seq, &mut worker_lane),
        (peer_output, peer_seq, &mut peer_lane),
    ] {
        assert_eq!(samples(&output, AT), samples(&control, AT));
        assert_eq!(samples(&output, through), samples(&reference, through));
        let mut end = 0;
        for chunk in output {
            assert_eq!(chunk.meta.lane_frame, end, "uninterrupted worker coverage");
            end += u64::from(chunk.meta.frames);
            assert_geometry(chunk.meta, seq.get(), published);
        }
        assert!(end >= through);
        let receipt = sender.receipts().next().expect("one terminal outcome");
        assert_eq!(receipt.seq(), seq);
        if published {
            assert!(
                matches!(receipt.outcome(), Outcome::Applied { at: frame, .. } if *frame == at(AT))
            );
        } else {
            assert!(matches!(
                receipt.outcome(),
                Outcome::Rejected(Rejection::Aborted)
            ));
        }
        drop(receipt);
        assert!(sender.receipts().next().is_none());
    }
    assert_eq!((worker_lane.available(), peer_lane.available()), credits);
}

fn assert_geometry(meta: AudioChunkInfo, revision: u64, accepted: bool) {
    assert_geometry_at(meta, revision, accepted, AT);
}

fn assert_geometry_at(meta: AudioChunkInfo, revision: u64, accepted: bool, at: u64) {
    let span = meta.source_span.expect("real Warp output geometry");
    assert_eq!(meta.segment, SegmentId::FIRST);
    let changed = accepted && meta.lane_frame >= at;
    assert_eq!(meta.render_revision, if changed { revision } else { 0 });
    if accepted {
        assert!(meta.lane_frame >= at || meta.lane_frame + u64::from(meta.frames) <= at);
    }
    for offset in 0..=u64::from(meta.frames) {
        let frame = meta.lane_frame + offset;
        let source = if accepted && frame >= at {
            at + (frame - at) * 2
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

/// Leaves the node with its ring full and one packet rendered that it cannot
/// queue yet, and returns the frame that packet ends on.
fn render_past_ring(node: &mut Node) -> u64 {
    assert_eq!(node.tick(), TickResult::Progress);
    for _ in 0..32 {
        if node.pending.is_some() {
            break;
        }
        assert!(matches!(
            node.tick(),
            TickResult::Progress | TickResult::Backpressured
        ));
    }
    assert!(node.pending.is_some(), "the node produced beyond its ring");
    node.source.cursor().frame
}

/// A lane whose ring is full has one packet rendered that it cannot queue
/// yet, so its cursor stands on the frame an ASAP proposal takes and the
/// proposal is due when the lane first reads it. Until that packet is
/// admitted the lane renders nothing. Expiring the proposal in the service
/// that voted decided the shared change before a peer on the same worker
/// got its first turn. The lane keeps the proposal and decides it in the
/// first service that renders.
#[kithara::test(tokio)]
#[case::peer_votes(true)]
#[case::owner_delayed(false)]
async fn a_full_lane_keeps_a_due_proposal_until_it_renders(#[case] publish: bool) {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two unique votes");
    let (mut node, mut receiver, mut lane) = prepared_node(source(), 1, 1).await;
    let target = at(render_past_ring(&mut node));
    let through = target.frame + 1024;
    let seq = lane.propose(target, speed(2.0), first).expect("first vote");
    node.synchronize()
        .expect("a full lane votes where the proposal is due");
    assert_eq!(node.source.cursor(), target);
    assert_eq!(
        owner.state(),
        PublicationState::Preparing,
        "a lane that cannot render keeps the proposal it is due on"
    );
    node.synchronize().expect("the lane still cannot render");
    assert_eq!(owner.state(), PublicationState::Preparing);
    assert!(
        lane.receipts().next().is_none(),
        "nothing expired while the packet waits for room"
    );

    let (mut peer, mut peer_rx, mut peer_lane) = prepared_node(source(), 1, 1).await;
    let mut peer_output = capture(&mut peer, &mut peer_rx, 128);
    let peer_seq = peer_lane
        .propose(target, speed(2.0), second)
        .expect("second vote");
    peer.synchronize().expect("the peer votes with lead");
    assert_eq!(owner.state(), PublicationState::Ready);
    if publish {
        owner.publish().expect("both lanes protected the boundary");
    }

    // The peer processes the publication before the first lane does.
    while let Some(packet) = peer_rx.pop() {
        let PcmPacket::Chunk(chunk) = packet else {
            panic!("source remains healthy");
        };
        peer_output.push(*chunk);
    }
    let _ = peer.poll_commands(&mut Context::from_waker(Waker::noop()));
    peer.recycle();

    // The reader takes the queued packet: the pending one is admitted, and
    // the lane still renders nothing.
    let mut output = Vec::new();
    while let Some(packet) = receiver.pop() {
        let PcmPacket::Chunk(chunk) = packet else {
            panic!("source remains healthy");
        };
        output.push(*chunk);
    }
    let _ = node.poll_commands(&mut Context::from_waker(Waker::noop()));
    node.recycle();
    assert_eq!(
        node.tick(),
        TickResult::Progress,
        "admitting the pending packet renders nothing"
    );
    let applied = publish.then(|| {
        lane.receipts()
            .next()
            .expect("a published decision applies on its frame")
    });
    if !publish {
        assert_eq!(owner.state(), PublicationState::Ready);
        assert!(
            lane.receipts().next().is_none(),
            "an owner that is still delayed keeps the proposal"
        );
    }

    // Room for the next packet too: the lane renders now and decides its
    // proposal itself.
    while let Some(packet) = receiver.pop() {
        let PcmPacket::Chunk(chunk) = packet else {
            panic!("source remains healthy");
        };
        output.push(*chunk);
    }
    let _ = node.poll_commands(&mut Context::from_waker(Waker::noop()));
    node.recycle();
    assert_eq!(
        node.tick(),
        TickResult::Progress,
        "the first service that renders decides the proposal"
    );
    assert_eq!(
        owner.state(),
        if publish {
            PublicationState::Published
        } else {
            PublicationState::Aborted
        }
    );
    output.extend(capture(&mut node, &mut receiver, through));
    peer_output.extend(capture(&mut peer, &mut peer_rx, through));

    let (mut control, mut control_rx, _control_lane) = prepared_node(source(), 1, 1).await;
    let control = capture(&mut control, &mut control_rx, through);
    let (mut reference, mut reference_rx, mut reference_lane) = prepared_node(source(), 1, 1).await;
    if publish {
        reference_lane
            .send(When::At(target), speed(2.0))
            .expect("ordinary accepted control");
    }
    let reference = capture(&mut reference, &mut reference_rx, through);
    for (output, revision) in [(&output, seq), (&peer_output, peer_seq)] {
        assert_eq!(
            samples(output, target.frame),
            samples(&control, target.frame)
        );
        if publish {
            assert_eq!(
                samples(output, through),
                samples(&reference, through),
                "a kept proposal applies like a timed speed change"
            );
        } else {
            assert_eq!(
                samples(output, through),
                samples(&control, through),
                "an expired proposal leaves the law alone"
            );
        }
        let mut end = 0;
        for chunk in output {
            assert_eq!(chunk.meta.lane_frame, end, "continuous PCM coverage");
            end += u64::from(chunk.meta.frames);
            assert_geometry_at(chunk.meta, revision.get(), publish, target.frame);
        }
        assert!(end >= through);
        assert!(
            end > target.frame,
            "the capture covers the frame the proposal applies on"
        );
    }
    let first = applied
        .or_else(|| lane.receipts().next())
        .expect("one terminal receipt");
    assert_eq!(first.seq(), seq);
    let peer_receipt = peer_lane.receipts().next().expect("one terminal receipt");
    assert_eq!(peer_receipt.seq(), peer_seq);
    for receipt in [first, peer_receipt] {
        if publish {
            assert!(matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == target));
        } else {
            assert!(matches!(
                receipt.outcome(),
                Outcome::Rejected(Rejection::Aborted)
            ));
        }
    }
    assert!(lane.receipts().next().is_none());
    assert!(peer_lane.receipts().next().is_none());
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

#[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
pub(super) mod native {
    use kithara_command::{ChannelConfig, channel};
    use kithara_warp::{Pitch, Warp, WarpConfig, WarpControls};

    use super::*;
    use crate::{LaneSetup, WarpSource, mock::PacketRing};

    pub(crate) fn native_node() -> (Node, PcmReceiver, Sender<LaneProtocol>) {
        let spec = AudioSpec::stereo(NonZeroU32::new(8_000).expect("sample rate"));
        let pools = pools();
        let (sender, inbox) = channel(ChannelConfig::builder().targets(1).build());
        let config = WarpConfig::builder()
            .speed(0.6)
            .render_quantum_frames(NonZeroUsize::new(512).expect("worker quantum"))
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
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
    }

    #[kithara::test(tokio)]
    #[case::published(true)]
    #[case::owner_delayed(false)]
    async fn shared_native_keylock_admission_keeps_the_produced_prefix_and_refill(
        #[case] publish: bool,
    ) {
        let (mut owner, participants) =
            Publication::new(NonZeroUsize::new(2).expect("two native workers"));
        let mut fixtures = Vec::new();
        let mut target = None;
        for participant in participants {
            let (mut node, mut receiver, mut sender) = native_node();
            let prefix = capture(&mut node, &mut receiver, 1024);
            let latency =
                u64::try_from(node.engine_latency().get()).expect("native output latency");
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
        let (mut control, mut control_rx, _control_sender) = native_node();
        let control = capture(&mut control, &mut control_rx, through);
        let timed_control = if publish {
            let (mut reference, mut receiver, mut sender) = native_node();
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
}
