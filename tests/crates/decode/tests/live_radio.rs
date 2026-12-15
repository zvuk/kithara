#![cfg(not(any(target_arch = "wasm32", target_os = "android")))]

use std::num::NonZeroU32;

use ::kithara::{
    audio::ReadOutcome,
    decode::DecoderBackend,
    platform::time::{self, Duration},
    play::Resource,
    stream::{AudioCodec, ContainerFormat},
    worker::Wake,
};
use kithara_integration_tests::{bufpool_ext::pools, hls_fixture::live::LiveRadio};
use kithara_test_utils::kithara;

#[kithara::test(tokio, multi_thread, timeout(Long))]
#[case::adts_symphonia(platform = not(android), AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Symphonia)]
#[case::adts_apple(platform = apple, AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Apple)]
#[case::ts_lc_symphonia(platform = not(android), AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_lc_apple(platform = apple, AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_he_symphonia(platform = not(android), AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_he_apple(platform = apple, AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_hev2_symphonia(platform = not(android), AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_hev2_apple(platform = apple, AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Apple)]
async fn radio_keeps_producing_pcm_after_the_first_live_window(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
    #[case] backend: DecoderBackend,
) {
    let radio = LiveRadio::with_codec(false, codec, container).await;
    let pools = pools();
    let mut config = radio.resource_config(backend, pools.clone());
    config.set_host_sample_rate(NonZeroU32::new(48_000).expect("host rate"));
    let mut resource = Resource::open(config, Wake::default(), pools)
        .await
        .expect("live radio resource");
    assert_eq!(resource.spec().sample_rate.get(), 48_000);
    assert_eq!(resource.duration(), None);
    let mut peak = 0.0_f32;
    let mut buffer = [0.0_f32; 4096];
    for first in 0..6 {
        radio.advance(first);
        let target = Duration::from_secs(first as u64 + 2);
        while resource.position() < target {
            match resource.read(&mut buffer).expect("radio PCM") {
                ReadOutcome::Frames { .. } => {
                    for sample in buffer {
                        assert!(sample.is_finite());
                        peak = peak.max(sample.abs());
                    }
                }
                ReadOutcome::Pending { .. } => time::sleep(Duration::from_millis(5)).await,
                ReadOutcome::Eof { .. } => panic!("a live window is not the end of radio"),
            }
        }
    }
    assert!(peak > 0.1, "radio decoded authored audio");
    assert!(resource.position() >= Duration::from_secs(7));
    assert_eq!(resource.duration(), None);
}

#[kithara::test(native)]
#[case::adts_sw(platform = not(android), kithara_test_fixtures::assets::radio_adts_lc(), AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Symphonia)]
#[case::ts_lc_sw(platform = not(android), kithara_test_fixtures::assets::radio_mpegts_lc(), AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_he_sw(platform = not(android), kithara_test_fixtures::assets::radio_mpegts_he(), AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_hev2_sw(platform = not(android), kithara_test_fixtures::assets::radio_mpegts_hev2(), AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::adts_apple(platform = apple, kithara_test_fixtures::assets::radio_adts_lc(), AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Apple)]
#[case::ts_lc_apple(platform = apple, kithara_test_fixtures::assets::radio_mpegts_lc(), AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_he_apple(platform = apple, kithara_test_fixtures::assets::radio_mpegts_he(), AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_hev2_apple(platform = apple, kithara_test_fixtures::assets::radio_mpegts_hev2(), AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::http_mp3_sw(platform = not(android), kithara_test_fixtures::assets::radio_mp3_stereo(), AudioCodec::Mp3, ContainerFormat::MpegAudio, DecoderBackend::Symphonia)]
#[case::http_mp3_apple(platform = apple, kithara_test_fixtures::assets::radio_mp3_stereo(), AudioCodec::Mp3, ContainerFormat::MpegAudio, DecoderBackend::Apple)]
fn radio_profile_matches_prepared_pcm(
    #[case] asset: kithara_test_fixtures::asset::Asset,
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
    #[case] backend: DecoderBackend,
) {
    use std::io::Cursor;

    use ::kithara::{
        decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory},
        platform::thread,
        stream::MediaInfo,
    };
    use kithara_test_fixtures::{reference, signal::rms};
    let reference = reference::audio(&asset).expect("build-decoded radio PCM");
    let config: DecoderConfig<
        ::kithara::resampler::NoResamplerBackend,
        kithara_integration_tests::bufpool_ext::TestPools,
    > = DecoderConfig::builder()
        .backend(backend)
        .gapless(false)
        .pools(pools())
        .build();
    let mut decoder = DecoderFactory::create_from_media_info(
        Cursor::new(asset.bytes().to_vec()),
        &MediaInfo::builder()
            .codec(codec)
            .container(container)
            .build(),
        config,
    )
    .expect("radio decoder");
    let mut pcm = Vec::new();
    loop {
        match decoder.next_chunk().expect("radio PCM") {
            DecoderChunkOutcome::Chunk(chunk) => pcm.extend_from_slice(&chunk.samples),
            DecoderChunkOutcome::Pending(_) => thread::sleep(Duration::from_millis(1)),
            DecoderChunkOutcome::Advanced => continue,
            DecoderChunkOutcome::Eof => break,
        }
    }
    let spec = decoder.spec();
    assert_eq!(
        (spec.sample_rate.get(), spec.channels()),
        (reference.sample_rate, reference.channels)
    );
    assert!(!pcm.is_empty() && pcm.iter().all(|sample| sample.is_finite()));
    let skip = 8192 * usize::from(spec.channels());
    let window = 8000 * usize::from(spec.channels());
    assert!(pcm.len() >= skip + window && reference.samples.len() >= skip + window);
    // Eighty tone periods after priming and before final padding.
    let candidate = rms(&pcm[skip..skip + window]);
    let expected = rms(&reference.samples[skip..skip + window]);
    assert!(expected > 0.1);
    assert!(
        (candidate - expected).abs() < 0.01,
        "radio RMS {candidate} differs from independent PCM {expected}"
    );
}
