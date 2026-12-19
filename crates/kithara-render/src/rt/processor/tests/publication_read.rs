use kithara_test_utils::test::usdt;

use super::*;

const PACKET: usize = 16;
const PEER_PACKETS: usize = 4;
const STALE: usize = 4;
const CHECKED: usize = 40;

/// One `copy_samples` call at the feeder read boundary: the segment of the
/// packet it read and the output and source ranges it copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Read {
    segment: u64,
    output: (u64, u64),
    source: (u64, u64),
}

fn ramp(index: usize) -> f32 {
    index.to_f32().expect("fixture index fits f32") / 1024.0
}

fn push(
    ring: &mut PacketRing,
    spec: AudioSpec,
    segment: SegmentId,
    index: usize,
    value: fn(usize) -> f32,
) -> u64 {
    let samples: Vec<f32> = (0..PACKET)
        .flat_map(|frame| {
            let sample = value(index * PACKET + frame);
            [sample, sample]
        })
        .collect();
    let lane = u64::try_from(index * PACKET).expect("fixture lane frame");
    let chunk = chunk(spec, segment, lane, lane, &samples);
    let pointer = u64::try_from(chunk.samples.as_ptr().addr()).expect("sample address fits probe");
    ring.push(PcmPacket::Chunk(Box::new(chunk)));
    pointer
}

fn reads(events: &[usdt::ProbeEvent], peer_buffers: &[u64]) -> Vec<Read> {
    events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.probe == "pcm_consumed")
        .map(|(index, event)| {
            let identity = events[index + 1..]
                .iter()
                .filter(|next| next.thread == event.thread)
                .find(|next| next.probe == "pcm_consumed_segment")
                .expect("read boundary names its segment");
            let segment = identity.field("segment").expect("read segment");
            let field = |name| event.field(name).expect("read boundary field");
            if segment == SegmentId::FIRST.get() {
                let frame = usize::try_from(field("output_start")).expect("fixture output frame");
                assert_eq!(
                    identity.field("sample_start"),
                    Some(
                        peer_buffers[frame / PACKET]
                            + u64::try_from(2 * (frame % PACKET) * size_of::<f32>())
                                .expect("sample byte offset")
                    )
                );
                assert_eq!(
                    identity.field("sample_offset"),
                    Some(u64::try_from(2 * (frame % PACKET)).expect("sample offset"))
                );
            }
            Read {
                segment,
                output: (field("output_start"), field("output_end")),
                source: (field("source_start"), field("source_end")),
            }
        })
        .collect()
}

/// Renders the peer voice alone or beside a voice that adopts a new segment
/// and retires its stale reader packets, and answers every read the feeder
/// made after the adoption.
fn reads_beside(edit: bool) -> Vec<Read> {
    let config = DeckMixerConfig::builder()
        .recycle_per_block(NonZeroUsize::new(1).expect("one recycle per block"))
        .build();
    let (mut mixer, mut ends) = mixer_with_config(config, 8);
    let spec = AudioSpec::stereo(shape().sample_rate);
    let (old, current) = (SegmentId::FIRST, SegmentId::FIRST.next());
    let mut peer = PacketRing::new(spec, Duration::from_secs(1), 8);
    let peer_buffers: Vec<_> = (0..PEER_PACKETS)
        .map(|index| push(&mut peer, spec, old, index, ramp))
        .collect();
    let mut edited = PacketRing::new(spec, Duration::from_secs(1), 8);
    for index in 0..STALE {
        push(&mut edited, spec, old, index, |_| 1.0);
    }
    let instant = Fade::Crossfade(crate::mock::envelope(
        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5)
            .expect("instant envelope"),
    ));
    let mut parts = Vec::new();
    let voices = [(B, &mut peer)]
        .into_iter()
        .chain(edit.then_some((A, &mut edited)));
    for (slot, ring) in voices {
        parts.push(DeckPart::Attach {
            item_id: kithara_events::TrackId::allocate(),
            slot,
            pcm: Box::new(ring.receiver.take().expect("fixture receiver")),
            segment: old,
        });
        parts.push(DeckPart::Start {
            slot,
            fade: instant,
        });
    }
    send(&mut ends, at(0), parts);
    render_frames(&mut mixer, 0, 1);
    drop(receipts(&mut ends));
    if edit {
        for index in 0..2 {
            push(&mut edited, spec, current, index, |_| 0.0);
        }
        send(
            &mut ends,
            at(1),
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
    }
    let trace = usdt::scope();
    for frame in 1..=CHECKED {
        render_frames(&mut mixer, frame, 1);
        drop(receipts(&mut ends));
        while edited.returned().is_some() {}
        while peer.returned().is_some() {}
    }
    reads(&trace.events(), &peer_buffers)
}

/// The feeder copies each output frame of the unaffected voice exactly once,
/// straight from the source range of its own pushed packet, and makes the
/// same reads whether or not a peer voice adopts a new segment and retires
/// its stale reader packets: no extra read, no staging, no reslice, and no
/// stale packet of the peer reaches the read boundary.
#[kithara::test]
fn stale_reader_retirement_leaves_the_unaffected_reads_unchanged() {
    let control = reads_beside(false);
    let old = SegmentId::FIRST.get();
    assert_eq!(control.len(), CHECKED, "one read per one-frame block");
    for (frame, read) in (1..).zip(&control) {
        assert_eq!(read.segment, old);
        assert_eq!(read.output, (frame, frame + 1));
    }
    assert!(
        control
            .windows(2)
            .all(|pair| pair[0].source.1 == pair[1].source.0)
    );
    let edited = reads_beside(true);
    let unaffected: Vec<_> = edited
        .iter()
        .filter(|read| read.segment == old)
        .copied()
        .collect();
    assert_eq!(unaffected, control);
    let adopted: Vec<_> = edited.iter().filter(|read| read.segment != old).collect();
    assert!(
        !adopted.is_empty(),
        "the edited voice reads its new segment"
    );
    assert!(
        adopted
            .iter()
            .all(|read| read.segment == SegmentId::FIRST.next().get())
    );
}
