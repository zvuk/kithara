use std::io::Cursor;

use kithara::{
    decode::{DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory},
    platform::{time::Duration, tokio::task::spawn_blocking},
    signal::AudioChunk,
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::PackagedSignal,
};
use kithara_test_fixtures::{
    SignalAsset,
    fixtures::tone_mp3,
    signal::{SignalDirection, detect_direction},
};
use reqwest::Client;

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), hang_timeout_secs(1))]
#[case(SignalAsset::MP3_SAW_1S, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::FLAC_SAW_1S, "audio/flac", Some(44100); cfg(not(android)))]
#[case(SignalAsset::AAC_SAW_1S, "audio/aac", None; cfg(not(android)))]
#[case(SignalAsset::M4A_SAW_1S, "audio/mp4", None; cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_192000_2CH_16BIT,
    "audio/flac",
    Some(1152000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_192000_2CH_24BIT,
    "audio/flac",
    Some(1152000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_22050_1CH_16BIT,
    "audio/flac",
    Some(132300); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_22050_2CH_16BIT,
    "audio/flac",
    Some(132300); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_44100_2CH_16BIT,
    "audio/flac",
    Some(264600); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_44100_2CH_24BIT,
    "audio/flac",
    Some(264600); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_48000_2CH_16BIT,
    "audio/flac",
    Some(288000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_48000_2CH_24BIT,
    "audio/flac",
    Some(288000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_88200_2CH_24BIT,
    "audio/flac",
    Some(529200); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_96000_2CH_16BIT,
    "audio/flac",
    Some(576000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_FLAC_FLAC_96000_2CH_24BIT,
    "audio/flac",
    Some(576000); cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_11025_1CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_22050_1CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_32000_2CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_44100_1CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_44100_2CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_48000_1CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_MP3_LIBMP3LAME_48000_2CH, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_M4A_AAC_44100_2CH, "audio/mp4", None; cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_M4A_ALAC_44100_2CH_16BIT,
    "audio/mp4",
    Some(264600); cfg(not(android)))]
#[case(SignalAsset::PROFILE_OGG_VORBIS_44100_2CH, "audio/ogg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_OPUS_LIBOPUS_48000_2CH, "audio/ogg", None; cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_AIFF_PCM_S16BE_44100_2CH_16BIT,
    "audio/aiff",
    Some(264600); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_WAV_PCM_F32LE_192000_2CH_32BIT,
    "audio/wav",
    Some(1152000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_WAV_PCM_S16LE_192000_2CH_16BIT,
    "audio/wav",
    Some(1152000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_WAV_PCM_S16LE_44100_2CH_16BIT,
    "audio/wav",
    Some(264600); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_WAV_PCM_S24LE_44100_2CH_24BIT,
    "audio/wav",
    Some(264600); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_WAV_PCM_S32LE_192000_2CH_32BIT,
    "audio/wav",
    Some(1152000); cfg(not(android)))]
#[case(
    SignalAsset::PROFILE_APE_MULTIFRAME_44100_2CH_16BIT,
    "audio/ape",
    Some(132300); cfg(not(android)))]
#[case(SignalAsset::PROFILE_TAGGED_FLAC_ID3, "audio/flac", Some(264600); cfg(not(android)))]
#[case(SignalAsset::PROFILE_TAGGED_MP3_ID3, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_TAGGED_WAVE_MP3_ID3, "audio/mpeg", None; cfg(not(android)))]
#[case(SignalAsset::PROFILE_ALAC_SILENCE_TAIL, "audio/mp4", Some(264600); cfg(not(android)))]
#[case::android_1(platform = android, SignalAsset::MP3_SAW_1S, "audio/mpeg", None)]
#[case::android_2(platform = android, SignalAsset::FLAC_SAW_1S, "audio/flac", Some(44100))]
#[case::android_3(platform = android, SignalAsset::AAC_SAW_1S, "audio/aac", None)]
#[case::android_4(platform = android, SignalAsset::M4A_SAW_1S, "audio/mp4", None)]
#[case::android_5(platform = android, SignalAsset::PROFILE_FLAC_FLAC_192000_2CH_16BIT,
    "audio/flac",
    Some(1152000))]
#[case::android_6(platform = android, SignalAsset::PROFILE_FLAC_FLAC_192000_2CH_24BIT,
    "audio/flac",
    Some(1152000))]
#[case::android_7(platform = android, SignalAsset::PROFILE_FLAC_FLAC_22050_1CH_16BIT,
    "audio/flac",
    Some(132300))]
#[case::android_8(platform = android, SignalAsset::PROFILE_FLAC_FLAC_22050_2CH_16BIT,
    "audio/flac",
    Some(132300))]
#[case::android_9(platform = android, SignalAsset::PROFILE_FLAC_FLAC_44100_2CH_16BIT,
    "audio/flac",
    Some(264600))]
#[case::android_10(platform = android, SignalAsset::PROFILE_FLAC_FLAC_44100_2CH_24BIT,
    "audio/flac",
    Some(264600))]
#[case::android_11(platform = android, SignalAsset::PROFILE_FLAC_FLAC_48000_2CH_16BIT,
    "audio/flac",
    Some(288000))]
#[case::android_12(platform = android, SignalAsset::PROFILE_FLAC_FLAC_48000_2CH_24BIT,
    "audio/flac",
    Some(288000))]
#[case::android_13(platform = android, SignalAsset::PROFILE_FLAC_FLAC_88200_2CH_24BIT,
    "audio/flac",
    Some(529200))]
#[case::android_14(platform = android, SignalAsset::PROFILE_FLAC_FLAC_96000_2CH_16BIT,
    "audio/flac",
    Some(576000))]
#[case::android_15(platform = android, SignalAsset::PROFILE_FLAC_FLAC_96000_2CH_24BIT,
    "audio/flac",
    Some(576000))]
#[case::android_16(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_11025_1CH, "audio/mpeg", None)]
#[case::android_17(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_22050_1CH, "audio/mpeg", None)]
#[case::android_18(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_32000_2CH, "audio/mpeg", None)]
#[case::android_19(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_44100_1CH, "audio/mpeg", None)]
#[case::android_20(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_44100_2CH, "audio/mpeg", None)]
#[case::android_21(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_48000_1CH, "audio/mpeg", None)]
#[case::android_22(platform = android, SignalAsset::PROFILE_MP3_LIBMP3LAME_48000_2CH, "audio/mpeg", None)]
#[case::android_23(platform = android, SignalAsset::PROFILE_M4A_AAC_44100_2CH, "audio/mp4", None)]
#[case::android_24(platform = android, SignalAsset::PROFILE_M4A_ALAC_44100_2CH_16BIT,
    "audio/mp4",
    Some(264600))]
#[case::android_25(platform = android, SignalAsset::PROFILE_OGG_VORBIS_44100_2CH, "audio/ogg", None)]
#[case::android_26(platform = android, SignalAsset::PROFILE_OPUS_LIBOPUS_48000_2CH, "audio/ogg", None)]
#[case::android_27(platform = android, SignalAsset::PROFILE_AIFF_PCM_S16BE_44100_2CH_16BIT,
    "audio/aiff",
    Some(264600))]
#[case::android_28(platform = android, SignalAsset::PROFILE_WAV_PCM_F32LE_192000_2CH_32BIT,
    "audio/wav",
    Some(1152000))]
#[case::android_29(platform = android, SignalAsset::PROFILE_WAV_PCM_S16LE_192000_2CH_16BIT,
    "audio/wav",
    Some(1152000))]
#[case::android_30(platform = android, SignalAsset::PROFILE_WAV_PCM_S16LE_44100_2CH_16BIT,
    "audio/wav",
    Some(264600))]
#[case::android_31(platform = android, SignalAsset::PROFILE_WAV_PCM_S24LE_44100_2CH_24BIT,
    "audio/wav",
    Some(264600))]
#[case::android_32(platform = android, SignalAsset::PROFILE_WAV_PCM_S32LE_192000_2CH_32BIT,
    "audio/wav",
    Some(1152000))]
#[case::android_33(platform = android, SignalAsset::PROFILE_APE_MULTIFRAME_44100_2CH_16BIT,
    "audio/ape",
    Some(132300))]
#[case::android_34(platform = android, SignalAsset::PROFILE_TAGGED_FLAC_ID3, "audio/flac", Some(264600))]
#[case::android_35(platform = android, SignalAsset::PROFILE_TAGGED_MP3_ID3, "audio/mpeg", None)]
#[case::android_36(platform = android, SignalAsset::PROFILE_TAGGED_WAVE_MP3_ID3, "audio/mpeg", None)]
#[case::android_37(platform = android, SignalAsset::PROFILE_ALAC_SILENCE_TAIL, "audio/mp4", Some(264600))]
async fn test_signal_server_encoded_formats_are_decodable(
    #[case] asset: SignalAsset,
    #[case] content_type: &str,
    #[case] expected_frames: Option<usize>,
    #[future(awt)] server: TestServerHelper,
) {
    let client = Client::new();
    let ext = asset.ext();

    let response = client
        .get(server.signal(asset))
        .send()
        .await
        .unwrap_or_else(|error| panic!("Failed to fetch /signal encoded fixture: {error}"));

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        content_type
    );

    let bytes = response.bytes().await.unwrap();
    assert!(!bytes.is_empty());

    spawn_blocking(move || {
        let result = DecoderFactory::create_with_probe(
            Cursor::new(bytes.to_vec()),
            Some(ext),
            DecoderConfig::<kithara::resampler::NoResamplerBackend, TestPools>::builder()
                .pools(pools())
                .build(),
        );
        let Some(mut decoder) =
            kithara_integration_tests::fixtures::assert_fixture_open(asset, result)
        else {
            return;
        };

        let mut frames = 0;
        let mut nonzero = false;
        loop {
            let chunk = match decoder.next_chunk().unwrap() {
                DecoderChunkOutcome::Chunk(chunk) => chunk,
                DecoderChunkOutcome::Eof => break,
                DecoderChunkOutcome::Pending(reason) => {
                    panic!("in-memory fixture must not stall: {reason:?}")
                }
            };
            assert!(!chunk.samples.is_empty());
            assert!(chunk.samples.iter().all(|sample| sample.is_finite()));
            nonzero |= chunk.samples.iter().any(|sample| sample.abs() > 0.01);
            frames += chunk.frames();
        }
        assert!(frames > 0);
        if let Some(expected) = expected_frames {
            assert_eq!(frames, expected, "{} must decode every frame", asset.name());
        }
        assert!(
            nonzero,
            "{} must contain its synthetic signal",
            asset.name()
        );
    })
    .await
    .expect("raw decoder task completes");
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), hang_timeout_secs(1))]
#[case(SignalAsset::AAC_SAW_1S, "audio/aac"; cfg(not(android)))]
#[case(SignalAsset::FLAC_SAW_1S, "audio/flac"; cfg(not(android)))]
#[case::android_1(platform = android, SignalAsset::AAC_SAW_1S, "audio/aac")]
#[case::android_2(platform = android, SignalAsset::FLAC_SAW_1S, "audio/flac")]
async fn test_signal_server_aac_and_flac_roundtrip_produce_expected_pcm(
    #[case] asset: SignalAsset,
    #[case] content_type: &str,
    #[future(awt)] server: TestServerHelper,
) {
    let client = Client::new();
    let ext = asset.ext();
    let name = asset.name();

    let response = client
        .get(server.signal(asset))
        .send()
        .await
        .unwrap_or_else(|error| panic!("Failed to fetch /signal round-trip fixture: {error}"));

    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        content_type
    );

    let bytes = response.bytes().await.unwrap();
    spawn_blocking(move || {
        let mut decoder = DecoderFactory::create_with_probe(
            Cursor::new(bytes.to_vec()),
            Some(ext),
            DecoderConfig::<kithara::resampler::NoResamplerBackend, TestPools>::builder()
                .pools(pools())
                .build(),
        )
        .unwrap_or_else(|error| panic!("probe {name} decode failed: {error}"));

        let pcm_spec = decoder.spec();
        assert_eq!(pcm_spec.sample_rate.get(), 44_100);
        assert_eq!(pcm_spec.channels, 2);

        let mut total_frames = 0usize;
        let mut ascending_chunks = 0usize;
        for chunk_idx in 0..8 {
            let outcome = decoder.next_chunk().unwrap_or_else(|error| {
                panic!("decode chunk {chunk_idx} failed for {name}: {error}")
            });
            let Ok(chunk) = AudioChunk::try_from(outcome) else {
                break;
            };
            assert_eq!(chunk.spec().sample_rate.get(), 44_100);
            assert_eq!(chunk.spec().channels, 2);
            assert_valid_pcm_samples(&chunk.samples, format!("{name} chunk {chunk_idx}").as_str());
            total_frames += chunk.frames();
            if detect_direction(&chunk.samples, chunk.spec().channels as usize)
                == SignalDirection::Ascending
            {
                ascending_chunks += 1;
            }
        }

        assert!(
            total_frames >= 4096,
            "{name} should decode a meaningful amount of PCM, got {total_frames} frames"
        );
        assert!(
            ascending_chunks > 0,
            "{name} round-trip should preserve the sawtooth direction"
        );
    })
    .await
    .expect("raw decoder task completes");
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), hang_timeout_secs(1))]
#[case::aac("aac", AudioCodec::AacLc)]
#[case::flac("flac", AudioCodec::Flac)]
async fn test_packaged_hls_aac_and_flac_roundtrip_decode_descending_saw(
    #[case] label: &str,
    #[case] codec: AudioCodec,
    #[future(awt)] server: TestServerHelper,
) {
    let builder = match codec {
        AudioCodec::AacLc => HlsFixtureBuilder::new()
            .variant_count(1)
            .segments_per_variant(4)
            .segment_duration_secs(1.0)
            .packaged_audio_signal_aac_lc(44_100, 2, PackagedSignal::SawtoothDescending),
        AudioCodec::Flac => HlsFixtureBuilder::new()
            .variant_count(1)
            .segments_per_variant(4)
            .segment_duration_secs(1.0)
            .packaged_audio_signal_flac(44_100, 2, PackagedSignal::SawtoothDescending),
        other => panic!("unsupported packaged codec case: {other:?}"),
    };
    let created = server
        .create_hls(builder)
        .await
        .unwrap_or_else(|error| panic!("create packaged {label} fixture: {error}"));

    let client = Client::new();
    let init = client
        .get(created.init_url(0))
        .send()
        .await
        .unwrap_or_else(|error| panic!("fetch packaged {label} init: {error}"))
        .bytes()
        .await
        .unwrap();
    let media_playlist = client
        .get(created.media_url(0))
        .send()
        .await
        .unwrap_or_else(|error| panic!("fetch packaged {label} media playlist: {error}"))
        .text()
        .await
        .unwrap();
    let segment_paths = media_playlist
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect::<Vec<_>>();
    assert!(
        !segment_paths.is_empty(),
        "packaged {label} media playlist must list at least one segment"
    );
    assert!(
        segment_paths.len() > 1,
        "packaged {label} media playlist should expose multiple segments, got {segment_paths:?}"
    );

    let mut segment_lengths = Vec::with_capacity(segment_paths.len());
    let mut mp4_bytes = Vec::with_capacity(init.len() + 16_384 * segment_paths.len());
    mp4_bytes.extend_from_slice(&init);
    for segment_path in segment_paths {
        let segment_url = created
            .media_url(0)
            .join(segment_path)
            .unwrap_or_else(|error| {
                panic!("join packaged {label} segment url {segment_path}: {error}")
            });
        let segment_response = client
            .get(segment_url)
            .send()
            .await
            .unwrap_or_else(|error| {
                panic!("fetch packaged {label} segment {segment_path}: {error}")
            });
        assert_eq!(
            segment_response.status(),
            200,
            "packaged {label} segment {segment_path} should return 200"
        );
        let segment = segment_response.bytes().await.unwrap();
        assert!(
            !segment.is_empty(),
            "packaged {label} segment {segment_path} must not be empty"
        );
        segment_lengths.push((segment_path.to_string(), segment.len()));
        mp4_bytes.extend_from_slice(&segment);
    }

    let samples = kithara_integration_tests::pcm_oracle::decode(&mp4_bytes)
        .await
        .unwrap_or_else(|error| panic!("packaged {label}: {error:#}"));
    assert_valid_pcm_samples(&samples, &format!("packaged {label} decoded PCM"));

    assert!(
        samples.len() >= 4096,
        "packaged {label} fragment should decode a meaningful amount of PCM, got {} samples",
        samples.len()
    );
    assert!(
        contains_direction_window(&samples, 2, SignalDirection::Descending),
        "packaged {label} fragment should preserve descending sawtooth PCM after round-trip"
    );
}

// Decoder backend × codec matrix.
//
// `DecoderBackend::{Apple,Android,Symphonia}` variants are cfg-gated in
// kithara-decode, so each backend's cases live behind a matching
// `cfg_attr` predicate. The fn argument type stays `DecoderBackend`
// (no string indirection) — only the cases whose backend variant is
// compiled into this binary stay active.
//
// `tests/Cargo.toml` arranges the target.cfg dependency rows so that:
//   - Symphonia is always on (kithara-decode/symphonia in [dependencies]),
//   - Apple is on for `target_os = "macos" | "ios"`,
//   - Android is on for `target_os = "android"`.
#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), hang_timeout_secs(1))]
#[case::aac_lc_symphonia("aac_lc_symphonia", AudioCodec::AacLc, DecoderBackend::Symphonia, aac_fragment().await; cfg(not(android)))]
#[case::aac_lc_symphonia_product_android(platform = android, "aac_lc_symphonia", AudioCodec::AacLc, DecoderBackend::default(), aac_fragment().await)]
#[case::aac_he_v2_symphonia("aac_he_v2_symphonia", AudioCodec::AacHeV2, DecoderBackend::Symphonia, he_fragment().await; cfg(not(android)))]
#[case::aac_he_v2_symphonia_product_android(platform = android, "aac_he_v2_symphonia", AudioCodec::AacHeV2, DecoderBackend::default(), he_fragment().await)]
#[case::flac_symphonia("flac_symphonia", AudioCodec::Flac, DecoderBackend::Symphonia, flac_fragment().await; cfg(not(android)))]
#[case::flac_symphonia_product_android(platform = android, "flac_symphonia", AudioCodec::Flac, DecoderBackend::default(), flac_fragment().await)]
#[case::aac_lc_apple(platform = apple, "aac_lc_apple", AudioCodec::AacLc, DecoderBackend::Apple, aac_fragment().await)]
#[case::aac_he_v2_apple(platform = apple, "aac_he_v2_apple", AudioCodec::AacHeV2, DecoderBackend::Apple, he_fragment().await)]
#[case::flac_apple(platform = apple, "flac_apple", AudioCodec::Flac, DecoderBackend::Apple, flac_fragment().await)]
#[case::aac_lc_android(platform = android, "aac_lc_android", AudioCodec::AacLc, DecoderBackend::Android, aac_fragment().await)]
#[case::aac_he_v2_android(platform = android, "aac_he_v2_android", AudioCodec::AacHeV2, DecoderBackend::Android, he_fragment().await)]
#[case::flac_android(platform = android, "flac_android", AudioCodec::Flac, DecoderBackend::Android, flac_fragment().await)]
async fn test_packaged_hls_concat_bytes_work_with_decoder_factory_direct_fmp4(
    #[case] label: &str,
    #[case] codec: AudioCodec,
    #[case] backend: DecoderBackend,
    #[case] input: (TestServerHelper, Vec<u8>),
) {
    let (_server, bytes) = input;
    let label = label.to_owned();
    spawn_blocking(move || run_packaged_fmp4_decoder_check(&label, codec, backend, bytes))
        .await
        .expect("raw fMP4 decoder task completes");
}

async fn fmp4_input(codec: AudioCodec) -> (TestServerHelper, Vec<u8>) {
    let label = "decoder fixture";
    let server = TestServerHelper::new().await;
    let builder = match codec {
        AudioCodec::AacLc => HlsFixtureBuilder::new()
            .variant_count(1)
            .segments_per_variant(8)
            .segment_duration_secs(0.5)
            .packaged_audio_aac_lc(44_100, 2),
        AudioCodec::AacHeV2 => HlsFixtureBuilder::new()
            .variant_count(1)
            .segments_per_variant(8)
            .segment_duration_secs(0.5)
            .packaged_audio_aac_he_v2(44_100, 2),
        AudioCodec::Flac => HlsFixtureBuilder::new()
            .variant_count(1)
            .segments_per_variant(8)
            .segment_duration_secs(0.5)
            .packaged_audio_flac(44_100, 2),
        other => panic!("unsupported packaged codec case: {other:?}"),
    };
    let created = server
        .create_hls(builder)
        .await
        .unwrap_or_else(|error| panic!("create packaged {label} fixture: {error}"));

    let client = Client::new();
    let init = client
        .get(created.init_url(0))
        .send()
        .await
        .unwrap_or_else(|error| panic!("fetch packaged {label} init: {error}"))
        .bytes()
        .await
        .expect("read packaged init body");
    let segment = client
        .get(created.segment_url(0, 0))
        .send()
        .await
        .unwrap_or_else(|error| panic!("fetch packaged {label} segment: {error}"))
        .bytes()
        .await
        .expect("read packaged segment body");

    let mut mp4_bytes = Vec::with_capacity(init.len() + segment.len());
    mp4_bytes.extend_from_slice(&init);
    mp4_bytes.extend_from_slice(&segment);

    (server, mp4_bytes)
}

fn run_packaged_fmp4_decoder_check(
    label: &str,
    codec: AudioCodec,
    backend: DecoderBackend,
    mp4_bytes: Vec<u8>,
) {
    let media_info = MediaInfo::builder()
        .codec(codec)
        .container(ContainerFormat::Fmp4)
        .sample_rate(44_100)
        .channels(2)
        .build();
    let box_tags = scan_top_level_box_tags(&mp4_bytes);
    let box_summaries = scan_top_level_box_summaries(&mp4_bytes);
    assert!(
        box_tags.starts_with(&["ftyp".to_string(), "moov".to_string()]),
        "packaged {label} bytes must start with ftyp/moov, got {box_summaries:?}"
    );
    assert!(
        box_tags.iter().any(|tag| tag == "moof"),
        "packaged {label} bytes must contain moof, got {box_summaries:?}"
    );
    assert!(
        box_tags.iter().any(|tag| tag == "mdat"),
        "packaged {label} bytes must contain mdat, got {box_summaries:?}"
    );
    let config = || {
        DecoderConfig::<kithara::resampler::NoResamplerBackend, TestPools>::builder()
            .pools(pools())
            .backend(backend)
            .build()
    };
    let mut direct_decoder = DecoderFactory::create_from_media_info(
        Cursor::new(mp4_bytes.clone()),
        &media_info,
        config(),
    )
    .unwrap_or_else(|error| panic!("create decoder from packaged {label} fmp4: {error}"));

    let direct_chunk = direct_decoder
        .next_chunk()
        .unwrap_or_else(|error| panic!("decode first direct chunk for packaged {label}: {error}"));
    let total_len = mp4_bytes.len();
    let mut probe_decoder =
        DecoderFactory::create_with_probe(Cursor::new(mp4_bytes), Some("m4a"), config())
            .unwrap_or_else(|error| panic!("probe packaged {label} fmp4 decode failed: {error}"));
    let probe_chunk = probe_decoder
        .next_chunk()
        .unwrap_or_else(|error| panic!("decode first probe chunk for packaged {label}: {error}"));

    let chunk = AudioChunk::try_from(direct_chunk).unwrap_or_else(|_| {
        if matches!(probe_chunk, DecoderChunkOutcome::Chunk(_)) {
            panic!(
                "packaged {label} direct fmp4 decoder returned EOF, but probe-based decoder produced PCM; total_len={}, boxes={box_summaries:?}",
                total_len
            );
        }
        panic!(
            "packaged {label} decoder returned EOF on concat init+segment in both direct and probe modes; total_len={}, boxes={box_summaries:?}",
            total_len
        );
    });

    assert!(
        !chunk.samples.is_empty(),
        "packaged {label} decoder must produce PCM on concat init+segment"
    );
    assert_eq!(chunk.spec().sample_rate.get(), 44_100);
    assert_eq!(chunk.spec().channels, 2);
}

#[kithara::test]
fn embedded_mp3_contains_data(tone_mp3: &'static [u8]) {
    assert!(!tone_mp3.is_empty());
}

fn assert_valid_pcm_samples(samples: &[f32], context: &str) {
    assert!(
        !samples.is_empty(),
        "{context}: decoded PCM chunk must not be empty"
    );
    assert!(
        samples
            .iter()
            .all(|sample| sample.is_finite() && sample.abs() <= 1.25),
        "{context}: decoded PCM contains invalid sample values"
    );
    assert!(
        samples.iter().any(|sample| sample.abs() > 0.01),
        "{context}: decoded PCM unexpectedly looks silent"
    );
}

fn contains_direction_window(samples: &[f32], channels: usize, expected: SignalDirection) -> bool {
    let frames = samples.len() / channels;
    if frames < 16 {
        return false;
    }

    let window_frames = 2048.min(frames);
    let step_frames = (window_frames / 2).max(1);
    let mut start_frame = 0usize;
    while start_frame + window_frames <= frames {
        let start = start_frame * channels;
        let end = (start_frame + window_frames) * channels;
        if detect_direction(&samples[start..end], channels) == expected {
            return true;
        }
        start_frame += step_frames;
    }
    false
}

fn scan_top_level_box_tags(bytes: &[u8]) -> Vec<String> {
    scan_top_level_box_summaries(bytes)
        .into_iter()
        .map(|summary| summary.tag)
        .collect()
}

#[derive(Debug)]
struct BoxSummary {
    tag: String,
}

fn scan_top_level_box_summaries(bytes: &[u8]) -> Vec<BoxSummary> {
    let mut summaries = Vec::new();
    let mut offset = 0usize;
    while offset + 8 <= bytes.len() {
        let size = u32::from_be_bytes(
            bytes[offset..offset + 4]
                .try_into()
                .expect("four-byte MP4 box size"),
        ) as usize;
        let tag = String::from_utf8_lossy(&bytes[offset + 4..offset + 8]).to_string();
        summaries.push(BoxSummary { tag });
        if size < 8 {
            break;
        }
        offset = offset.saturating_add(size);
    }
    summaries
}

#[kithara::fixture]
async fn server() -> TestServerHelper {
    TestServerHelper::new().await
}

#[kithara::fixture]
async fn aac_fragment() -> (TestServerHelper, Vec<u8>) {
    fmp4_input(AudioCodec::AacLc).await
}

#[kithara::fixture]
async fn he_fragment() -> (TestServerHelper, Vec<u8>) {
    fmp4_input(AudioCodec::AacHeV2).await
}

#[kithara::fixture]
async fn flac_fragment() -> (TestServerHelper, Vec<u8>) {
    fmp4_input(AudioCodec::Flac).await
}
