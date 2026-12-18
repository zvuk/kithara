use super::{
    core::{AudioSpec, NonZeroU32, chunk, kithara},
    *,
};

fn origin_chunk(
    spec: AudioSpec,
    lane_frame: u64,
    origin_ms: u64,
    samples: &[f32],
) -> kithara_signal::AudioChunk {
    let mut pcm = chunk(
        spec,
        SegmentId::FIRST,
        lane_frame,
        origin_ms + 500 + lane_frame,
        samples,
    );
    pcm.meta.media_origin = Some(Duration::from_millis(origin_ms));
    pcm.meta.visible_origin = Some(Duration::from_millis(origin_ms + 10));
    pcm
}

#[kithara::test]
#[case::descending(717, 0)]
#[case::ascending(0, 717)]
fn musical_origin_follows_consumed_pcm_instead_of_the_next_producer_packet(
    #[case] old_origin: u64,
    #[case] next_origin: u64,
) {
    use crate::worker::packet_tests::PacketRing;
    let spec = AudioSpec::stereo(NonZeroU32::new(1_000).expect("millisecond clock"));
    let mut ring = PacketRing::new(spec, Duration::from_secs(2), 4);
    let old = origin_chunk(spec, 0, old_origin, &[0.25; 8]);
    let next = origin_chunk(spec, 4, next_origin, &[0.75; 8]);
    ring.push(PcmPacket::Chunk(Box::new(old)));
    ring.push(PcmPacket::Chunk(Box::new(next)));
    let mut resource = PlayerResource::new(Box::new(ring.receiver.take().expect("receiver")));
    let prepared = resource.next_chunk_info().expect("admitted preload packet");
    assert_eq!(
        prepared.media_origin,
        Some(Duration::from_millis(old_origin))
    );
    assert_eq!(
        prepared.visible_origin,
        Some(Duration::from_millis(old_origin + 10))
    );
    assert_eq!(
        resource.media_origin(),
        Some(Duration::from_millis(old_origin))
    );
    assert_eq!(
        resource.visible_origin(),
        Some(Duration::from_millis(old_origin + 10))
    );
    assert_eq!(
        resource.position().and_then(|span| span.position_at(0)),
        Some(Duration::from_millis(old_origin + 500))
    );
    assert!(
        resource.mark(SessionFrame::new(0)).is_none(),
        "prepared geometry does not claim an output presentation"
    );
    let mut budget = 8;
    resource.refresh_mark(&mut budget);
    assert_eq!(
        resource.media_origin(),
        Some(Duration::from_millis(old_origin))
    );
    let mut left = [0.0; 1];
    let mut right = [0.0; 1];
    resource.read(None, &mut [&mut left, &mut right], 0..1, &mut budget);
    assert_eq!(left, [0.25]);
    assert_eq!(right, left);
    assert_eq!(
        resource.receiver.as_ref().media_origin(),
        Some(Duration::from_millis(next_origin)),
    );
    let prepared = resource.next_chunk_info().expect("next admitted packet");
    assert_eq!(
        prepared.media_origin,
        Some(Duration::from_millis(next_origin))
    );
    assert_eq!(
        prepared.visible_origin,
        Some(Duration::from_millis(next_origin + 10))
    );
    assert_eq!(
        resource.media_origin(),
        Some(Duration::from_millis(old_origin))
    );
    assert_eq!(
        resource
            .mark(SessionFrame::new(1))
            .expect("old mark")
            .position,
        Duration::from_millis(old_origin + 501),
    );

    let mut left = [0.0; 4];
    let mut right = [0.0; 4];
    resource.read(None, &mut [&mut left, &mut right], 0..4, &mut budget);
    assert_eq!(left, [0.25, 0.25, 0.25, 0.75]);
    assert_eq!(right, left);
    assert_eq!(
        resource.media_origin(),
        Some(Duration::from_millis(next_origin))
    );
    assert_eq!(
        resource
            .mark(SessionFrame::new(5))
            .expect("new mark")
            .position,
        Duration::from_millis(next_origin + 505),
    );
    resource.select_segment(SegmentId::FIRST.next());
    assert_eq!(
        resource.media_origin(),
        Some(Duration::from_millis(next_origin)),
        "media zero remains a same-track fact while replacement PCM is pending"
    );
    assert_eq!(resource.source_info(), None);
    assert_eq!(resource.visible_origin(), None);
    assert!(
        resource.mark(SessionFrame::new(5)).is_none(),
        "the previous source span cannot be presented as the new segment"
    );
}
