use std::num::NonZeroUsize;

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
const REPLACEMENTS: [f32; 4] = [1.25, 1.5, 0.75, 1.125];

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
/// only that voice's lane: the peer lane receives nothing, the owner keeps no
/// candidate or unapplied operation and regains its lane credit after every
/// round, and the audio callback renders both voices without allocating or
/// freeing. Applied operations of the selected segment stay as projection
/// history, one per applied edit, until the segment changes.
#[kithara::test]
fn plan_replacement_keeps_the_peer_lane_and_the_callback_untouched() {
    let _observer = tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
    let mut outputs = prepared_outputs();
    let credits = outputs
        .tracks
        .each_ref()
        .map(|track| track.lane.available());
    for (round, speed) in REPLACEMENTS.into_iter().enumerate() {
        let PreparedOutputs {
            mixer,
            dispatcher,
            tracks,
            _lanes: lanes,
        } = &mut outputs;
        let offset = i64::try_from(round * 32).expect("small round offset");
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
        assert_eq!(operations.len(), round + 1);
        assert!(operations.iter().all(|operation| operation.applied));
        mixer
            .ring
            .publish()
            .expect("published before the checked block");
        let (mut left, mut right) = ([0.0; 32], [0.0; 32]);
        assert_no_alloc::assert_no_alloc(|| {
            mixer
                .block_frames(now, [&mut left, &mut right])
                .expect("bounded real processing");
        });
        assert_eq!(left, [0.25; 32]);
        assert_eq!(right, left);
        assert!(mixer.ring.receipt().is_none());
    }
}

/// Adopting a new segment on one voice retires its stale reader packets
/// through the reverse ring, at most `recycle_per_block` per callback, with
/// their sample buffers intact, so the last free happens on the producer
/// side. The peer voice keeps its own packets in order and renders the same
/// samples bit for bit, and no callback allocates or frees.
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
        let before = retired.len();
        while let Some(packet) = edited.returned() {
            retired.push(identity(&packet));
        }
        assert!(retired.len() - before <= RECYCLE, "frame {at}");
        while let Some(packet) = peer.returned() {
            consumed.push(identity(&packet));
        }
    }
    assert!(retired.starts_with(&stale), "{retired:?} != {stale:?}");
    assert_eq!(consumed, peer_packets[..consumed.len()]);
    assert_eq!(consumed.len(), CHECKED_FRAMES / PACKET);
}
