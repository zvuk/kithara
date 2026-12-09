use std::io::Cursor;

use kithara_apple::audio_toolbox::{AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT, pod_to_vec};
use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;
use kithara_signal::{ChannelLayout, Speakers};
use kithara_stream::{AudioCodec, ContainerFormat};
use kithara_test_utils::kithara;

use super::{AppleCodec, build_pcm_output_format};
use crate::{
    apple::demuxer::{AppleAudioFileDemuxer, SourceOpenMode},
    codec::FrameCodec,
    demuxer::{DemuxOutcome, Demuxer, Frame, PacketMetadata, TrackInfo},
    test_pools::pools,
};

#[kithara::test(platform = apple)]
#[case::mono(include_bytes!("../../../tests/decode/fixtures/layout-1.flac").as_slice(), Speakers::FRONT_CENTER)]
#[case::stereo(include_bytes!("../../../tests/decode/fixtures/layout-2.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)]
#[case::surround_5_1(include_bytes!("../../../tests/decode/fixtures/layout-6.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT)]
#[case::surround_7_1(include_bytes!("../../../tests/decode/fixtures/layout-8.flac").as_slice(), Speakers::all())]
fn channel_layout_native_flac_src_and_reset(#[case] bytes: &[u8], #[case] roles: Speakers) {
    for rate in [48_000, 44_100] {
        let mut demuxer = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(Cursor::new(bytes.to_vec())),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Complete,
        )
        .unwrap();
        let track = demuxer.track_info().clone();
        let mut codec = AppleCodec::open_with_config(&track, false, Some(rate)).unwrap();
        let expected_layout = ChannelLayout::try_from(roles).unwrap();
        let pool = pools();
        let mut pcm = pool.get::<f32>();
        let mut packets = Vec::new();
        loop {
            match demuxer.next_frame().unwrap() {
                DemuxOutcome::Frame(frame) => packets.push((
                    frame.data.to_vec(),
                    frame.packet_desc.to_vec(),
                    frame.pts,
                    frame.duration,
                )),
                DemuxOutcome::Eof => break,
                DemuxOutcome::Pending(reason) => panic!("complete fixture: {reason:?}"),
            }
        }
        for pass in 0..2 {
            if pass != 0 {
                codec.flush().unwrap();
            }
            let mut frames = 0;
            for (data, desc, pts, duration) in &packets {
                codec
                    .decode_frame(
                        Frame {
                            data,
                            packet_desc: desc,
                            pts: *pts,
                            duration: *duration,
                        },
                        PacketMetadata::default(),
                        &mut pcm,
                    )
                    .unwrap();
                check_pcm(&pcm, &codec, expected_layout, rate, &mut frames);
            }
            if rate != 48_000 {
                loop {
                    let frames_out = codec.drain_eof(&mut pcm).unwrap();
                    check_pcm(&pcm, &codec, expected_layout, rate, &mut frames);
                    if frames_out == 0 {
                        break;
                    }
                }
            }
            assert_eq!(
                frames,
                u64::from(rate) / 4,
                "native rate {rate}, pass {pass}"
            );
        }
    }
}

#[kithara::test(platform = apple)]
fn channel_layout_aac_declaration_is_stable_across_fill() {
    let mut demuxer = AppleAudioFileDemuxer::open_for_with_mode(
        Box::new(Cursor::new(
            include_bytes!("../../../tests/decode/fixtures/layout-6.aac").to_vec(),
        )),
        AudioCodec::AacLc,
        Some(ContainerFormat::Adts),
        SourceOpenMode::Complete,
    )
    .unwrap();
    let mut codec = AppleCodec::open_with_config(demuxer.track_info(), false, None).unwrap();
    assert_eq!(
        codec.converter.output_channel_labels(6).unwrap().unwrap(),
        [1, 2, 3, 4, 5, 6]
    );
    let pool = pools();
    let mut pcm = pool.get::<f32>();
    let mut frames = 0;
    for _ in 0..8 {
        let DemuxOutcome::Frame(frame) = demuxer.next_frame().unwrap() else {
            panic!("AAC packet")
        };
        frames += codec
            .decode_frame(frame, PacketMetadata::default(), &mut pcm)
            .unwrap()
            .frames;
        assert_eq!(
            codec.converter.output_channel_labels(6).unwrap().unwrap(),
            [1, 2, 3, 4, 5, 6]
        );
    }
    assert!(frames > 0);
}

fn check_pcm(
    pcm: &SampleBuffer,
    codec: &AppleCodec,
    layout: ChannelLayout,
    rate: u32,
    frames: &mut u64,
) {
    assert_eq!(codec.spec().layout, layout);
    assert_eq!(codec.spec().sample_rate.get(), rate);
    let channels = usize::from(layout.channels());
    for frame in pcm.chunks_exact(channels) {
        assert!(frame.iter().all(|sample| sample.is_finite()));
        if *frames > 1024 && *frames + 1024 < u64::from(rate) / 4 {
            for (channel, sample) in frame.iter().enumerate() {
                let expected =
                    f32::from(u16::try_from(channel + 1).expect("fixture channel fits u16")) / 32.0;
                assert!(
                    (*sample - expected).abs() < 0.0003,
                    "native channel {channel}, frame {frames}: {sample} vs {expected}"
                );
            }
        }
        *frames += 1;
    }
}

#[kithara::test(platform = apple)]
fn channel_layout_native_same_count_transition_and_permutation() {
    let asbd = build_pcm_output_format(48_000, 2, None);
    let track = TrackInfo {
        packet_tick: Duration::ZERO,
        codec: AudioCodec::Pcm,
        channels: 2,
        sample_rate: 48_000,
        duration: None,
        gapless: None,
        extra_data: pod_to_vec(&asbd),
    };
    let mut codec = AppleCodec::open_with_config(&track, false, None).unwrap();
    assert_eq!(codec.spec().layout, ChannelLayout::unspecified(2));
    let pool = pools();
    let mut pcm = pool.get::<f32>();
    let side = ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap();
    for (index, (words, input, layout)) in [
        (
            vec![0xffff0002_u32, 0, 0],
            [0.25_f32, 0.5],
            ChannelLayout::unspecified(2),
        ),
        (
            vec![0, 0, 2, 2, 0, 0, 0, 0, 1, 0, 0, 0, 0],
            [0.5, 0.25],
            ChannelLayout::STEREO,
        ),
        (
            vec![0, 0, 2, 11, 0, 0, 0, 0, 10, 0, 0, 0, 0],
            [0.25, 0.5],
            side,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let metadata: Vec<u8> = words.into_iter().flat_map(u32::to_ne_bytes).collect();
        assert_eq!(
            codec
                .converter
                .set_property_bytes(AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT, &metadata),
            0
        );
        let data: Vec<u8> = input.into_iter().flat_map(f32::to_ne_bytes).collect();
        codec
            .decode_frame(
                Frame {
                    data: &data,
                    packet_desc: &[],
                    pts: Duration::from_micros(u64::try_from(index).unwrap() * 21),
                    duration: Duration::from_micros(21),
                },
                PacketMetadata::default(),
                &mut pcm,
            )
            .unwrap();
        assert_eq!(codec.spec().layout, layout);
        assert_eq!(&pcm[..], &[0.25, 0.5]);
    }
}
