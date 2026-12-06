use std::num::NonZeroU64;

use kithara_command::{Outcome, Rejection};
use kithara_signal::AudioChunkInfo;
use kithara_sync::SpeedCurve;
use num_traits::ToPrimitive;

use super::*;

const ORIGIN: u64 = 10_000;
const RAMP: u64 = 64;

fn source_numerator(frame: u64, ramp: bool) -> u128 {
    let frame = u128::from(frame);
    let duration = u128::from(RAMP);
    let advance = if !ramp {
        2 * frame * 2 * duration
    } else if frame <= duration {
        frame * 2 * duration + frame * frame
    } else {
        (3 * duration / 2 + 2 * (frame - duration)) * 2 * duration
    };
    u128::from(ORIGIN) * 2 * duration + advance
}

fn assert_window(meta: AudioChunkInfo, ramp: bool, partition: usize) {
    let span = meta.source_span.expect("rendered source geometry");
    assert_eq!(meta.segment, SegmentId::FIRST);
    assert_eq!(meta.source_revision, 7);
    assert_eq!(span.render_revision(), meta.render_revision);
    assert_eq!(span.mapping_revision(), None);
    assert_eq!(span.output_frames(), u64::from(meta.frames));
    assert_eq!(Some(meta.timestamp), span.position_at(0));
    assert_eq!(
        Some(meta.end_timestamp),
        span.position_at(span.output_frames())
    );
    for first in (0..meta.frames).step_by(partition) {
        let last = (first + u32::try_from(partition).expect("small partition")).min(meta.frames);
        let view = span
            .for_output_range(u64::from(first)..u64::from(last))
            .expect("partial consumption view");
        for offset in 0..=view.output_frames() {
            let (numerator, denominator) = view.source_ratio_at(offset).expect("source position");
            let frame = meta.lane_frame + u64::from(first) + offset;
            assert_eq!(
                numerator * u128::from(2 * RAMP),
                source_numerator(frame, ramp) * denominator.get(),
                "the partial view keeps the integral at lane frame {frame}"
            );
        }
    }
}

#[kithara::test(tokio)]
#[case::constant_single_frames(false, 1)]
#[case::constant_jagged(false, 7)]
#[case::ramp_single_frames(true, 1)]
#[case::ramp_jagged(true, 7)]
async fn pending_pcm_protects_the_produced_frontier_before_admission(
    #[case] ramp: bool,
    #[case] partition: usize,
) {
    let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("rate"));
    let input = |start, frames| {
        let samples = (start..start + frames)
            .flat_map(|frame| {
                let sample = (f64::from(u32::try_from(frame).expect("fixture frame")) * 0.03)
                    .sin()
                    .to_f32()
                    .expect("bounded sample");
                [sample, -sample]
            })
            .collect::<Vec<_>>();
        let mut packet = chunk(spec, SegmentId::FIRST, start, ORIGIN + start, &samples);
        packet.meta.source_revision = 7;
        TrackStep::Produced(Fetch::data(packet))
    };
    let source = ScriptedSource::new([input(0, 128), input(128, 4096), input(4224, 4096)]);
    let (mut node, mut receiver, mut lane) = prepared_node(source, 1, 1).await;
    let curve = if ramp {
        SpeedCurve::Ramp {
            to: 2.0,
            frames: NonZeroU64::new(RAMP).expect("ramp duration"),
        }
    } else {
        SpeedCurve::Constant(2.0)
    };
    let original = lane
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![LaneCommand::SetSpeed(curve)],
            },
        )
        .expect("initial source law");
    for _ in 0..16 {
        if node.pending.is_some() {
            break;
        }
        assert!(matches!(
            node.tick(),
            TickResult::Progress | TickResult::Backpressured
        ));
    }
    let admitted = receiver.next_chunk_info().expect("full admitted port");
    assert_eq!(admitted.lane_frame, 0);
    assert_eq!(admitted.frames, if ramp { 64 } else { 128 });
    assert_window(admitted, ramp, partition);
    let receipt = lane.receipts().next().expect("initial receipt");
    assert_eq!(receipt.seq(), original);
    assert!(matches!(receipt.outcome(), Outcome::Applied { .. }));
    let pending = node
        .pending
        .as_ref()
        .expect("one produced packet behind the full port");
    let PcmPacket::Chunk(packet) = &pending.packet else {
        panic!("pending PCM");
    };
    let pending_meta = packet.meta;
    let samples = packet.samples.to_vec();
    let storage = packet.samples.as_ptr();
    let frontier = node.source.cursor();
    assert_eq!(pending_meta.lane_frame, u64::from(admitted.frames));
    assert!(pending_meta.frames > 1);
    assert_eq!(frontier.segment, admitted.segment);
    assert_eq!(
        frontier.frame,
        pending_meta.lane_frame + u64::from(pending_meta.frames)
    );
    assert_eq!(pending_meta.render_revision, admitted.render_revision);
    assert_window(pending_meta, ramp, partition);

    let overtaken = crate::LaneFrame {
        segment: frontier.segment,
        frame: pending_meta.lane_frame + 1,
    };
    assert!(overtaken.frame < frontier.frame);
    let late = lane
        .send(
            When::At(overtaken),
            Batch {
                basis: Vec::new(),
                commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(0.5))],
            },
        )
        .expect("late candidate fits the command queue");
    node.synchronize().expect("answer overtaken edit");
    let receipt = lane.receipts().next().expect("one terminal refusal");
    assert_eq!(receipt.seq(), late);
    assert!(matches!(
        receipt.outcome(),
        Outcome::Rejected(Rejection::Late)
    ));
    assert!(lane.receipts().next().is_none());
    assert_eq!(node.source.cursor(), frontier);
    assert_eq!(receiver.next_chunk_info(), Some(admitted));

    let accepted = lane
        .send(
            When::At(frontier),
            Batch {
                basis: Vec::new(),
                commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(3.0))],
            },
        )
        .expect("edit at the actual produced frontier");
    node.synchronize().expect("apply legal boundary");
    let receipt = lane.receipts().next().expect("boundary receipt");
    assert_eq!(receipt.seq(), accepted);
    assert!(matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == frontier));
    assert_eq!(node.tick(), TickResult::Backpressured);
    let pending = node.pending.as_ref().expect("immutable old-law packet");
    let PcmPacket::Chunk(packet) = &pending.packet else {
        panic!("pending PCM");
    };
    assert_eq!(packet.meta, pending_meta);
    assert_eq!(packet.samples.as_ptr(), storage);
    assert!(
        packet
            .samples
            .iter()
            .zip(&samples)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
    let Some(PcmPacket::Chunk(first)) = receiver.pop() else {
        panic!("admitted prefix");
    };
    assert_eq!(first.meta, admitted);
    assert_eq!(node.tick(), TickResult::Progress);
    let Some(PcmPacket::Chunk(held)) = receiver.pop() else {
        panic!("admitted pending packet");
    };
    assert_eq!(held.meta, pending_meta);
    assert_eq!(held.samples.as_ptr(), storage);
    for _ in 0..16 {
        if receiver.next_chunk_info().is_some() {
            break;
        }
        assert_eq!(node.tick(), TickResult::Progress);
    }
    let suffix = receiver.next_chunk_info().expect("new-law PCM");
    assert!(suffix.frames > 0);
    assert_eq!(suffix.lane_frame, frontier.frame);
    assert_eq!(suffix.segment, frontier.segment);
    assert_eq!(suffix.source_revision, 7);
    assert_ne!(suffix.render_revision, pending_meta.render_revision);
    let span = suffix.source_span.expect("new source law");
    assert_eq!(span.render_revision(), suffix.render_revision);
    let origin = pending_meta.source_span.expect("old law");
    let (end, end_scale) = origin
        .source_ratio_at(origin.output_frames())
        .expect("old endpoint");
    for frame in 0..=span.output_frames() {
        let (position, scale) = span.source_ratio_at(frame).expect("new position");
        assert_eq!(
            position * end_scale.get(),
            (end + u128::from(frame) * 3 * end_scale.get()) * scale.get()
        );
    }
    assert_eq!(first.meta, admitted);
    assert_eq!(held.meta, pending_meta);
}
