use std::{io::Cursor, num::NonZeroU32};

use kithara_decode::{DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{ChannelLayout, Speakers};
#[cfg(feature = "fdk-aac")]
use kithara_test_fixtures::signal::goertzel_magnitude;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

#[cfg(feature = "symphonia")]
fn positioned_wav(mask: u32) -> Vec<u8> {
    let channels = u16::try_from(mask.count_ones()).expect("fixture mask count fits u16");
    let data_len = u32::from(channels) * 2 * 4096;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(60 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&40u32.to_le_bytes());
    wav.extend_from_slice(&0xfffeu16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&48_000u32.to_le_bytes());
    wav.extend_from_slice(&(48_000 * u32::from(channels) * 2).to_le_bytes());
    wav.extend_from_slice(&(channels * 2).to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(&22u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(&mask.to_le_bytes());
    wav.extend_from_slice(&[1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for _ in 0..4096 {
        for channel in 0..channels {
            wav.extend_from_slice(
                &((i16::try_from(channel).expect("fixture channel fits i16") + 1) * 1024)
                    .to_le_bytes(),
            );
        }
    }
    wav
}

#[cfg(feature = "symphonia")]
#[kithara::test]
#[case::mono(4, Speakers::FRONT_CENTER)]
#[case::stereo(3, Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)]
#[case::surround_5_1(0x3f, Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT)]
#[case::surround_7_1(0x63f, Speakers::all())]
fn channel_layout_symphonia_native_pcm(#[case] mask: u32, #[case] roles: Speakers) {
    let config: DecoderConfig<NoResamplerBackend, TestPools> = DecoderConfig::builder()
        .backend(DecoderBackend::Symphonia)
        .pools(pools())
        .build();
    let mut decoder =
        DecoderFactory::create_with_probe(Cursor::new(positioned_wav(mask)), Some("wav"), config)
            .unwrap();
    let chunk = match decoder.next_chunk().unwrap() {
        DecoderChunkOutcome::Chunk(chunk) => chunk,
        other => panic!("expected PCM: {other:?}"),
    };
    assert_eq!(chunk.spec().layout, ChannelLayout::try_from(roles).unwrap());
    assert_eq!(chunk.spec().sample_rate, NonZeroU32::new(48_000).unwrap());
    for frame in chunk
        .samples
        .chunks_exact(usize::from(chunk.spec().channels()))
    {
        for (channel, sample) in frame.iter().enumerate() {
            assert_eq!(
                *sample,
                f32::from(u16::try_from(channel + 1).unwrap()) / 32.0
            );
        }
    }
}

#[kithara::test(platform = apple)]
#[case::android_mono(platform = android, include_bytes!("fixtures/layout-1.flac").as_slice(), Speakers::FRONT_CENTER)]
#[case::android_stereo(platform = android, include_bytes!("fixtures/layout-2.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)]
#[case::android_surround_5_1(platform = android, include_bytes!("fixtures/layout-6.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT)]
#[case::android_surround_7_1(platform = android, include_bytes!("fixtures/layout-8.flac").as_slice(), Speakers::all())]
#[case::mono(include_bytes!("fixtures/layout-1.flac").as_slice(), Speakers::FRONT_CENTER)]
#[case::stereo(include_bytes!("fixtures/layout-2.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT)]
#[case::surround_5_1(include_bytes!("fixtures/layout-6.flac").as_slice(), Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER | Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT)]
#[case::surround_7_1(include_bytes!("fixtures/layout-8.flac").as_slice(), Speakers::all())]
fn channel_layout_native_flac(#[case] bytes: &[u8], #[case] roles: Speakers) {
    #[cfg(android_backend)]
    let backend = DecoderBackend::Android;
    #[cfg(not(android_backend))]
    let backend = DecoderBackend::Apple;
    let config: DecoderConfig<NoResamplerBackend, TestPools> = DecoderConfig::builder()
        .backend(backend)
        .pools(pools())
        .build();
    let mut decoder =
        DecoderFactory::create_with_probe(Cursor::new(bytes.to_vec()), Some("flac"), config)
            .unwrap();
    for pass in 0..2 {
        if pass != 0 {
            assert!(matches!(
                decoder
                    .seek(kithara_platform::time::Duration::ZERO)
                    .unwrap(),
                kithara_decode::DecoderSeekOutcome::Landed { .. }
            ));
        }
        let mut frames = 0;
        loop {
            match decoder.next_chunk().unwrap() {
                DecoderChunkOutcome::Chunk(chunk) => {
                    let expected = ChannelLayout::try_from(roles).unwrap();
                    assert_eq!(chunk.spec().channels(), expected.channels());
                    #[cfg(android_backend)]
                    if chunk.spec().layout.speakers().is_none() {
                        assert_eq!(
                            chunk.spec().layout,
                            ChannelLayout::unspecified(expected.channels())
                        );
                        tracing::info!(
                            channels = expected.channels(),
                            "MediaCodec output roles unavailable; positioned qualification pending"
                        );
                    } else {
                        assert_eq!(chunk.spec().layout, expected);
                    }
                    #[cfg(not(android_backend))]
                    assert_eq!(chunk.spec().layout, expected);
                    assert_eq!(decoder.spec(), chunk.spec());
                    assert_eq!(chunk.spec().sample_rate, NonZeroU32::new(48_000).unwrap());
                    for frame in chunk
                        .samples
                        .chunks_exact(usize::from(chunk.spec().channels()))
                    {
                        for (channel, sample) in frame.iter().enumerate() {
                            assert!(
                                (*sample - f32::from(u16::try_from(channel + 1).unwrap()) / 32.0)
                                    .abs()
                                    < 1e-6,
                                "channel {channel}: {sample}"
                            );
                        }
                        frames += 1;
                    }
                }
                DecoderChunkOutcome::Pending(_) => continue,
                DecoderChunkOutcome::Eof => break,
            }
        }
        assert_eq!(frames, 12000);
    }
}

#[cfg(feature = "fdk-aac")]
#[kithara::test]
fn channel_layout_fdk_native_aac_speaker_signals() {
    let config: DecoderConfig<NoResamplerBackend, TestPools> = DecoderConfig::builder()
        .backend(DecoderBackend::Symphonia)
        .pools(pools())
        .build();
    let mut decoder = DecoderFactory::create_with_probe(
        Cursor::new(include_bytes!("fixtures/layout-6.aac").to_vec()),
        Some("aac"),
        config,
    )
    .unwrap();
    let roles = Speakers::all() - Speakers::SIDE_LEFT - Speakers::SIDE_RIGHT;
    let layout = ChannelLayout::try_from(roles).unwrap();
    let mut samples = Vec::new();
    loop {
        match decoder.next_chunk().unwrap() {
            DecoderChunkOutcome::Chunk(chunk) => {
                assert_eq!(chunk.spec().layout, layout);
                assert_eq!(chunk.spec().sample_rate.get(), 48_000);
                samples.extend_from_slice(&chunk.samples);
            }
            DecoderChunkOutcome::Pending(_) => continue,
            DecoderChunkOutcome::Eof => break,
        }
    }
    let frequencies = [160.0, 240.0, 320.0, 80.0, 400.0, 480.0];
    assert!(samples.len() > 12000 * 6);
    for (channel, expected) in frequencies.into_iter().enumerate() {
        let plane: Vec<_> = samples
            .as_chunks::<6>()
            .0
            .iter()
            .skip(4096)
            .take(12000)
            .map(|frame| frame[channel])
            .collect();
        let magnitude = goertzel_magnitude(&plane, expected, 48_000);
        assert!(magnitude > 0.01);
        for other in frequencies {
            if other != expected {
                assert!(
                    magnitude > 4.0 * goertzel_magnitude(&plane, other, 48_000),
                    "channel {channel}: expected {expected} vs {other}"
                );
            }
        }
    }
}
