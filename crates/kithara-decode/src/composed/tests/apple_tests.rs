use std::io::Cursor;

use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::{AudioCodec, SegmentDescriptor};
use kithara_test_fixtures::{
    asset::Asset,
    assets::{he_aac_v1, he_aac_v2},
};
use kithara_test_utils::kithara;

use super::{ComposedDecoder, DecoderRuntime};
use crate::{
    Decoder, DecoderChunkOutcome, DecoderSeekOutcome,
    apple::AppleCodec,
    codec::FrameCodec,
    demuxer::Demuxer,
    fmp4::{
        Fmp4SegmentDemuxer,
        parsing::{parse_init, parse_segment_frames},
        test_layout::FakeSegmented,
    },
    test_pools::pools,
};

#[kithara::test(platform = apple)]
#[case::he_v1(he_aac_v1(), AudioCodec::AacHe)]
#[case::he_v2(he_aac_v2(), AudioCodec::AacHeV2)]
fn native_he_aac_warmup_keeps_the_composed_timeline_across_reset(
    #[case] asset: Asset,
    #[case] expected_codec: AudioCodec,
) {
    let bytes = asset.bytes();
    let region = pools();
    let init = parse_init(bytes, &region).expect("HE-AAC init");
    let mp4 = re_mp4::Mp4::read_bytes(bytes).expect("HE-AAC file");
    let start = mp4.moofs.first().expect("HE-AAC fragment").start;
    let packets = parse_segment_frames(&init, bytes).expect("HE-AAC packets");
    let first = packets.first().expect("first packet").decode_time;
    let last = packets.last().expect("last packet");
    let segment = SegmentDescriptor::builder()
        .byte_range(start..u64::try_from(bytes.len()).expect("file size"))
        .decode_time(init.time_at(first))
        .duration(init.time_at(last.decode_time - first + u64::from(last.duration)))
        .segment_index(0)
        .variant_index(0)
        .build();
    let layout = Arc::new(FakeSegmented::new(0..start, vec![segment]));
    let source = Box::new(Cursor::new(bytes));
    let demuxer = Fmp4SegmentDemuxer::open(source, layout, region, None).expect("HE-AAC demuxer");
    let codec =
        AppleCodec::open_with_config(demuxer.track_info(), true, None).expect("HE-AAC converter");
    assert_eq!(codec.decoded_codec(), Some(expected_codec));
    assert_eq!(codec.native_sample_rate(), Some(codec.spec().sample_rate));
    assert_eq!(
        codec.spec().sample_rate.get(),
        demuxer.track_info().sample_rate
    );
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    for rewind in [false, true] {
        if rewind {
            assert!(matches!(
                decoder.seek(Duration::ZERO).expect("rewind HE-AAC"),
                DecoderSeekOutcome::Landed { .. }
            ));
        }
        let mut expected_offset = None;
        for _ in 0..4 {
            let DecoderChunkOutcome::Chunk(chunk) = decoder.next_chunk().expect("HE-AAC output")
            else {
                panic!("expected HE-AAC PCM");
            };
            assert!(chunk.frames() > 0);
            if let Some(expected) = expected_offset {
                assert_eq!(chunk.meta.frame_offset, expected);
            }
            expected_offset = Some(chunk.meta.frame_offset + u64::from(chunk.meta.frames));
            assert_eq!(decoder.timeline_gap_frames(), 0);
        }
    }
}
