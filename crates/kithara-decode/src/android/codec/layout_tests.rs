//! Native `MediaCodec` channel-layout conformance.
//!
//! These cases decode real fixtures through the platform decoder and assert the
//! actual channel signals against the reported roles, so a compile receipt or a
//! host mapping unit test cannot stand in for native output evidence.

use std::io::Cursor;

use kithara_android::media::QueueInput;
use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, ChannelLayout, Speakers};
use kithara_stream::AudioCodec;
use kithara_test_utils::kithara;

use super::{AndroidCodec, DrainState, consts};
use crate::{
    android::AndroidMediaExtractorDemuxer,
    codec::FrameCodec,
    demuxer::{DemuxOutcome, Demuxer, Frame, PacketMetadata},
    test_pools::pools,
};

const FIXTURE_FRAMES: u64 = 12_000;
const FIXTURE_RATE: u32 = 48_000;

#[kithara::test(platform = android)]
#[case::mono(include_bytes!("../../../tests/decode/fixtures/layout-1.flac").as_slice(), Speakers::FRONT_CENTER)]
#[case::stereo(include_bytes!("../../../tests/decode/fixtures/layout-2.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)]
#[case::surround_5_1(include_bytes!("../../../tests/decode/fixtures/layout-6.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT)]
#[case::surround_7_1(include_bytes!("../../../tests/decode/fixtures/layout-8.flac").as_slice(), Speakers::all())]
fn channel_layout_mediacodec_roles_and_output_format_change(
    #[case] bytes: &[u8],
    #[case] roles: Speakers,
) {
    let expected = ChannelLayout::try_from(roles).unwrap();
    let (mut demuxer, format) = AndroidMediaExtractorDemuxer::open(
        Box::new(Cursor::new(bytes.to_vec())),
        AudioCodec::Flac,
        None,
        None,
    )
    .expect("FLAC extractor");
    let mut codec =
        AndroidCodec::open_with_format(demuxer.track_info(), &format).expect("MediaCodec open");
    let configured = codec.spec();
    let packets = read_packets(&mut demuxer);
    let pool = pools();
    let mut pcm = pool.get::<f32>();
    let mut frames = 0;
    let mut published = configured;
    let mut transitions = 0;
    for (data, pts) in &packets {
        codec
            .decode_frame(
                Frame {
                    data,
                    packet_desc: &[],
                    pts: *pts,
                    duration: Duration::ZERO,
                },
                PacketMetadata::default(),
                &mut pcm,
            )
            .expect("decode FLAC packet");
        check_output(
            &codec,
            &pcm,
            expected,
            &mut frames,
            &mut published,
            &mut transitions,
        );
    }
    for _ in 0..packets.len() + 1 {
        codec
            .decode_frame(
                Frame {
                    data: &[],
                    packet_desc: &[],
                    pts: Duration::ZERO,
                    duration: Duration::ZERO,
                },
                PacketMetadata::default(),
                &mut pcm,
            )
            .expect("drain FLAC output");
        check_output(
            &codec,
            &pcm,
            expected,
            &mut frames,
            &mut published,
            &mut transitions,
        );
        if matches!(codec.drain, DrainState::Finished) {
            break;
        }
    }
    assert!(
        matches!(codec.drain, DrainState::Finished),
        "MediaCodec must reach native EOS"
    );
    assert_eq!(frames, FIXTURE_FRAMES, "MediaCodec FLAC frame count");
    assert_eq!(codec.spec().layout, expected);
    tracing::info!(
        configured = ?configured.layout,
        published = ?codec.spec().layout,
        transitions,
        "MediaCodec output-format conformance"
    );
}

#[kithara::test(platform = android)]
fn channel_layout_mediacodec_input_backpressure_keeps_output_roles() {
    let bytes = include_bytes!("../../../tests/decode/fixtures/layout-6.flac").as_slice();
    let expected = ChannelLayout::try_from(
        Speakers::FRONT_LEFT
            | Speakers::FRONT_RIGHT
            | Speakers::FRONT_CENTER
            | Speakers::LFE
            | Speakers::BACK_LEFT
            | Speakers::BACK_RIGHT,
    )
    .unwrap();
    let (mut demuxer, format) = AndroidMediaExtractorDemuxer::open(
        Box::new(Cursor::new(bytes.to_vec())),
        AudioCodec::Flac,
        None,
        None,
    )
    .expect("FLAC extractor");
    let mut codec =
        AndroidCodec::open_with_format(demuxer.track_info(), &format).expect("MediaCodec open");
    let packets = read_packets(&mut demuxer);
    let pool = pools();
    let mut pcm = pool.get::<f32>();
    let mut published = codec.spec();
    let mut transitions = 0;
    let mut blocked = false;
    for (index, (data, _)) in packets.iter().cycle().take(4096).enumerate() {
        let Some(mut input) = codec.codec.dequeue_input_buffer(100_000).unwrap() else {
            blocked = true;
            break;
        };
        assert!(
            data.len() <= input.data_mut().len(),
            "FLAC packet must fit the native input buffer"
        );
        input.data_mut()[..data.len()].copy_from_slice(data);
        codec
            .codec
            .queue_input_buffer(QueueInput {
                index: input.index,
                size: data.len(),
                presentation_time_us: i64::try_from(index * 20_000).unwrap(),
                flags: 0,
            })
            .unwrap();
    }
    assert!(
        blocked,
        "native input pool must block until output is released"
    );
    let input = codec
        .await_input_buffer(&mut pcm)
        .expect("backpressure must drain native output instead of failing");
    let mut frames = 0;
    check_output(
        &codec,
        &pcm,
        expected,
        &mut frames,
        &mut published,
        &mut transitions,
    );
    codec
        .codec
        .queue_input_buffer(QueueInput {
            index: input.index,
            size: 0,
            presentation_time_us: 0,
            flags: kithara_android::media::sys::MEDIA_CODEC_BUFFER_FLAG_END_OF_STREAM,
        })
        .unwrap();
    codec.drain = DrainState::Draining;
    for _ in 0..packets.len() * 8 {
        pcm.clear();
        codec
            .read_output(&mut pcm, consts::DRAIN_DEQUEUE_TIMEOUT_US)
            .expect("drain after backpressure");
        check_output(
            &codec,
            &pcm,
            expected,
            &mut frames,
            &mut published,
            &mut transitions,
        );
        if matches!(codec.drain, DrainState::Finished) {
            break;
        }
    }
    assert!(
        matches!(codec.drain, DrainState::Finished),
        "backpressure must not strand native output"
    );
    assert!(frames > 0, "backpressure drain must deliver PCM");
    assert_eq!(codec.spec().layout, expected);
}

fn read_packets(demuxer: &mut AndroidMediaExtractorDemuxer) -> Vec<(Vec<u8>, Duration)> {
    let mut packets = Vec::new();
    loop {
        match demuxer.next_frame().expect("extractor packet") {
            DemuxOutcome::Frame(frame) => packets.push((frame.data.to_vec(), frame.pts)),
            DemuxOutcome::Eof => break,
            DemuxOutcome::Pending(reason) => panic!("complete fixture: {reason:?}"),
        }
    }
    assert!(!packets.is_empty(), "fixture must carry packets");
    packets
}

fn check_output(
    codec: &AndroidCodec,
    pcm: &SampleBuffer,
    expected: ChannelLayout,
    frames: &mut u64,
    published: &mut AudioSpec,
    transitions: &mut u32,
) {
    let spec = codec.spec();
    if *published != spec {
        *transitions += 1;
        *published = spec;
    }
    if pcm.is_empty() {
        return;
    }
    assert_eq!(
        spec.layout, expected,
        "MediaCodec PCM must carry the roles of its own output format"
    );
    assert_eq!(spec.sample_rate.get(), FIXTURE_RATE);
    let channels = usize::from(spec.channels());
    assert_eq!(pcm.len() % channels, 0, "PCM must be whole frames");
    for frame in pcm.chunks_exact(channels) {
        if *frames > 1024 && *frames + 1024 < FIXTURE_FRAMES {
            for (channel, sample) in frame.iter().enumerate() {
                let want = f32::from(u16::try_from(channel + 1).unwrap()) / 32.0;
                assert!(
                    (*sample - want).abs() < 0.0003,
                    "channel {channel}, frame {frames}: {sample} vs {want}"
                );
            }
        }
        *frames += 1;
    }
}
