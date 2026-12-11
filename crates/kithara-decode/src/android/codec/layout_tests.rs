//! Native `MediaCodec` channel-layout conformance.
//!
//! These cases decode real fixtures through the platform decoder and assert the
//! actual channel signals against the reported roles, so a compile receipt or a
//! host mapping unit test cannot stand in for native output evidence.

use std::io::Cursor;

use kithara_android::media::QueueInput;
use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioSpec, ChannelLayout, Speakers};
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
use kithara_test_fixtures::signal::goertzel_magnitude;
use kithara_test_utils::kithara;

use super::{AndroidCodec, DrainState, consts};
use crate::{
    DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory,
    android::AndroidMediaExtractorDemuxer,
    codec::FrameCodec,
    demuxer::{DemuxOutcome, Demuxer, Frame, PacketMetadata},
    test_pools::{TestPools, pools},
};

const FIXTURE_RATE: u32 = 48_000;

#[kithara::test(platform = android)]
#[case::mono(include_bytes!("../../../tests/decode/fixtures/android-layout-1.aac").as_slice(), Speakers::FRONT_CENTER)]
#[case::stereo(include_bytes!("../../../tests/decode/fixtures/android-layout-2.aac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)]
#[case::surround_5_1(include_bytes!("../../../tests/decode/fixtures/android-layout-6.aac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT)]
#[case::surround_7_1(include_bytes!("../../../tests/decode/fixtures/android-layout-8.m4a").as_slice(), Speakers::all())]
fn channel_layout_mediacodec_roles_and_output_format_change(
    #[case] bytes: &[u8],
    #[case] roles: Speakers,
) {
    let expected = ChannelLayout::try_from(roles).unwrap();
    let (mut demuxer, format) = AndroidMediaExtractorDemuxer::open(
        Box::new(Cursor::new(bytes.to_vec())),
        AudioCodec::AacLc,
        None,
        None,
    )
    .expect("AAC extractor");
    let mut codec =
        AndroidCodec::open_with_format(demuxer.track_info(), &format).expect("MediaCodec open");
    let configured = codec.spec();
    let packets = read_packets(&mut demuxer);
    let pool = pools();
    let mut pcm = pool.get::<f32>();
    let expected_frames = u64::try_from(packets.len()).unwrap() * 1024;
    let mut frames = 0;
    let mut samples = Vec::new();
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
            .expect("decode AAC packet");
        samples.extend_from_slice(&pcm);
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
            .expect("drain AAC output");
        samples.extend_from_slice(&pcm);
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
    assert_eq!(frames, expected_frames, "MediaCodec AAC packet span");
    check_signals(&samples, usize::from(expected.channels()));
    assert_eq!(codec.spec().layout, expected);
    assert!(transitions > 0, "native output format must be observed");
    tracing::info!(
        configured = ?configured.layout,
        published = ?codec.spec().layout,
        transitions,
        "MediaCodec output-format conformance"
    );
}

#[kithara::test(platform = android)]
fn channel_layout_mediacodec_input_backpressure_keeps_output_roles() {
    let bytes = include_bytes!("../../../tests/decode/fixtures/android-layout-6.aac").as_slice();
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
        AudioCodec::AacLc,
        None,
        None,
    )
    .expect("AAC extractor");
    let mut codec =
        AndroidCodec::open_with_format(demuxer.track_info(), &format).expect("MediaCodec open");
    let packets = read_packets(&mut demuxer);
    let pool = pools();
    let mut pcm = pool.get::<f32>();
    let mut published = codec.spec();
    let mut transitions = 0;
    let mut samples = Vec::new();
    let mut blocked = false;
    let mut queued_frames = 0;
    for (index, (data, _)) in packets.iter().cycle().take(4096).enumerate() {
        let Some(mut input) = codec.codec.dequeue_input_buffer(100_000).unwrap() else {
            blocked = true;
            break;
        };
        assert!(
            data.len() <= input.data_mut().len(),
            "AAC packet must fit the native input buffer"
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
        queued_frames += 1024;
    }
    assert!(
        blocked,
        "native input pool must block until output is released"
    );
    let input = codec
        .await_input_buffer(&mut pcm)
        .expect("backpressure must drain native output instead of failing");
    let mut frames = 0;
    samples.extend_from_slice(&pcm);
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
        samples.extend_from_slice(&pcm);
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
    assert_eq!(
        frames, queued_frames,
        "backpressure must retain every frame"
    );
    check_signals(&samples, usize::from(expected.channels()));
    assert_eq!(codec.spec().layout, expected);
}

/// The FLAC fixtures are lossless and carry one constant level per channel,
/// so every frame proves the published roles against the decoded order.
#[kithara::test(platform = android)]
#[case::mono(include_bytes!("../../../tests/decode/fixtures/layout-1.flac").as_slice(), ChannelLayout::MONO)]
#[case::stereo(include_bytes!("../../../tests/decode/fixtures/layout-2.flac").as_slice(), ChannelLayout::STEREO)]
fn channel_layout_native_flac_preserves_defined_roles(
    #[case] bytes: &[u8],
    #[case] expected: ChannelLayout,
) {
    let media = MediaInfo::builder()
        .codec(AudioCodec::Flac)
        .container(ContainerFormat::Flac)
        .build();
    let config: DecoderConfig<NoResamplerBackend, TestPools> = DecoderConfig::builder()
        .backend(DecoderBackend::Android)
        .pools(pools())
        .build();
    let mut decoder =
        DecoderFactory::create_from_media_info(Cursor::new(bytes.to_vec()), &media, config)
            .expect("native FLAC decoder");
    let mut samples = Vec::new();
    loop {
        match decoder.next_chunk().expect("native FLAC PCM") {
            DecoderChunkOutcome::Chunk(chunk) => {
                assert_eq!(chunk.spec().layout, expected, "FLAC output roles");
                assert_eq!(chunk.spec().sample_rate.get(), FIXTURE_RATE);
                samples.extend_from_slice(&chunk.samples);
            }
            DecoderChunkOutcome::Advanced => continue,
            DecoderChunkOutcome::Eof => break,
            DecoderChunkOutcome::Pending(reason) => panic!("resident FLAC: {reason:?}"),
        }
    }
    let channels = usize::from(expected.channels());
    assert_eq!(samples.len() / channels, 12_000);
    check_levels(&samples, channels);
}

#[kithara::test(platform = android)]
fn channel_layout_flac_extractor_keeps_large_pcm_packets() {
    let bytes = include_bytes!("../../../tests/decode/fixtures/layout-8.flac");
    let (mut demuxer, _) = AndroidMediaExtractorDemuxer::open(
        Box::new(Cursor::new(bytes.to_vec())),
        AudioCodec::Flac,
        None,
        None,
    )
    .expect("FLAC extractor");
    let packets = read_packets(&mut demuxer);
    assert!(packets.iter().any(|(data, _)| data.len() > 64 * 1024));
    assert_eq!(
        packets
            .iter()
            .map(|(data, _)| data.len() / 16)
            .sum::<usize>(),
        12000
    );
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
    *frames += u64::try_from(pcm.len() / channels).unwrap();
}

fn check_signals(samples: &[f32], channels: usize) {
    let frequencies = &[160.0, 240.0, 320.0, 80.0, 400.0, 480.0, 560.0, 640.0][..channels];
    for (channel, &expected) in frequencies.iter().enumerate() {
        let plane: Vec<_> = samples
            .chunks_exact(channels)
            .skip(1024)
            .take(4096)
            .map(|frame| frame[channel])
            .collect();
        assert_eq!(plane.len(), 4096);
        let magnitude = goertzel_magnitude(&plane, expected, FIXTURE_RATE);
        assert!(magnitude > 0.01, "channel {channel}: missing {expected} Hz");
        for &other in frequencies {
            if other != expected {
                assert!(
                    magnitude > 4.0 * goertzel_magnitude(&plane, other, FIXTURE_RATE),
                    "channel {channel}: expected {expected} Hz vs {other} Hz"
                );
            }
        }
    }
}

/// Lossless fixtures hold the constant level `(channel + 1) / 32` in every
/// channel, exact in s16 and f32, so each frame pins the count and the order.
fn check_levels(pcm: &[f32], channels: usize) {
    for (frame, samples) in pcm.chunks_exact(channels).enumerate() {
        for (channel, &sample) in samples.iter().enumerate() {
            let level =
                f32::from(u16::try_from(channel + 1).expect("fixture channel fits u16")) / 32.0;
            assert_eq!(sample, level, "frame {frame}, channel {channel}");
        }
    }
}
