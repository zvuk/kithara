#![forbid(unsafe_code)]

use std::io::Cursor;

use kithara_decode::{DecoderChunkOutcome, DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioSpec};
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
use kithara_test_fixtures::{
    assets::signal_mp3_saw_2s,
    fixtures::{tone_mp3, tone_wav},
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

type TestDecoderConfig = DecoderConfig<NoResamplerBackend, TestPools>;

fn test_config() -> TestDecoderConfig {
    TestDecoderConfig::builder().pools(pools()).build()
}

#[kithara::fixture]
fn short_mp3() -> &'static [u8] {
    signal_mp3_saw_2s().bytes()
}

#[kithara::fixture]
fn wav_media_info() -> MediaInfo {
    MediaInfo::builder().container(ContainerFormat::Wav).build()
}

#[kithara::fixture]
fn mp3_media_info() -> MediaInfo {
    MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::MpegAudio)
        .build()
}

#[kithara::test(platform = all)]
#[case::wav(true, "wav")]
#[case::mp3(false, "mp3")]
fn decode_with_probe(
    #[case] use_wav: bool,
    #[case] ext: &str,
    tone_wav: &'static [u8],
    tone_mp3: &'static [u8],
) {
    let data = if use_wav { tone_wav } else { tone_mp3 };
    let reader = Cursor::new(data);

    let mut decoder = DecoderFactory::create_with_probe(reader, Some(ext), test_config()).unwrap();
    let spec = decoder.spec();

    assert!(spec.sample_rate.get() > 0);
    assert!(spec.channels() > 0);

    let outcome = decoder.next_chunk().unwrap();
    assert!(matches!(outcome, DecoderChunkOutcome::Chunk(_)));

    let chunk = AudioChunk::try_from(outcome).unwrap();
    assert!(!chunk.samples.is_empty());
}

#[kithara::test(platform = all)]
#[case::wav(true, "wav")]
#[case::mp3(false, "mp3")]
fn decode_complete(
    #[case] use_wav: bool,
    #[case] ext: &str,
    tone_wav: &'static [u8],
    short_mp3: &'static [u8],
) {
    let data = if use_wav { tone_wav } else { short_mp3 };
    let reader = Cursor::new(data);

    let mut decoder = DecoderFactory::create_with_probe(reader, Some(ext), test_config()).unwrap();

    let mut total_samples = 0;
    let mut chunk_count = 0;

    while let Ok(DecoderChunkOutcome::Chunk(chunk)) = decoder.next_chunk() {
        total_samples += chunk.samples.len();
        chunk_count += 1;
    }

    assert!(total_samples > 0, "Should decode some samples");
    assert!(chunk_count > 0, "Should have at least one chunk");
}

#[kithara::test(platform = all)]
#[case::wav(true)]
#[case::mp3(false)]
fn from_media_info(
    wav_media_info: MediaInfo,
    mp3_media_info: MediaInfo,
    #[case] use_wav: bool,
    tone_wav: &'static [u8],
    tone_mp3: &'static [u8],
) {
    let (data, info) = if use_wav {
        (tone_wav, &wav_media_info)
    } else {
        (tone_mp3, &mp3_media_info)
    };
    let reader = Cursor::new(data);

    let mut decoder = DecoderFactory::create_from_media_info(reader, info, test_config()).unwrap();
    let spec = decoder.spec();

    assert!(spec.sample_rate.get() > 0);
    assert!(spec.channels() > 0);

    let outcome = decoder.next_chunk().unwrap();
    assert!(matches!(outcome, DecoderChunkOutcome::Chunk(_)));
}

/// Acceptable spec for a probed generated `{wav,mp3}` body.
fn assert_spec(spec: AudioSpec, ext: &str) {
    match ext {
        "wav" => {
            assert_eq!(spec.sample_rate.get(), 44100);
            assert_eq!(spec.channels(), 2);
        }
        "mp3" => {
            assert!(
                [44100, 48000, 22050].contains(&spec.sample_rate.get()),
                "Unexpected MP3 sample rate: {}",
                spec.sample_rate
            );
            assert!(spec.channels() == 1 || spec.channels() == 2);
        }
        other => panic!("unhandled format: {other}"),
    }
}

#[kithara::test(platform = all)]
#[case::wav("wav")]
#[case::mp3("mp3")]
fn spec_properties(#[case] ext: &str, tone_wav: &'static [u8], tone_mp3: &'static [u8]) {
    let data = if ext == "wav" { tone_wav } else { tone_mp3 };
    let reader = Cursor::new(data);

    let decoder = DecoderFactory::create_with_probe(reader, Some(ext), test_config()).unwrap();
    assert_spec(decoder.spec(), ext);
}

#[kithara::test(platform = default)]
#[case::invalid(vec![0u8; 100])]
#[case::empty(vec![])]
fn invalid_data_fails(#[case] data: Vec<u8>) {
    let reader = Cursor::new(data);
    let result = DecoderFactory::create_with_probe(reader, Some("wav"), test_config());
    assert!(result.is_err());
}

#[kithara::test(platform = all)]
fn truncated_data_handles_gracefully(tone_wav: &'static [u8]) {
    let truncated: Vec<u8> = tone_wav.iter().take(1000).copied().collect();
    let reader = Cursor::new(truncated);

    let decoder_result = DecoderFactory::create_with_probe(reader, Some("wav"), test_config());

    if let Ok(mut decoder) = decoder_result {
        let _ = decoder.next_chunk();
    }
}

#[kithara::test(platform = all)]
fn chunk_has_valid_samples(tone_wav: &'static [u8]) {
    let reader = Cursor::new(tone_wav);

    let mut decoder =
        DecoderFactory::create_with_probe(reader, Some("wav"), test_config()).unwrap();
    let spec = decoder.spec();

    let chunk = AudioChunk::try_from(decoder.next_chunk().unwrap()).unwrap();

    for sample in chunk.samples.iter() {
        assert!(
            sample.is_finite(),
            "Sample should be finite, got: {}",
            sample
        );
        assert!(
            *sample >= -1.5 && *sample <= 1.5,
            "Sample out of range: {}",
            sample
        );
    }

    assert_eq!(
        chunk.samples.len() % spec.channels() as usize,
        0,
        "Sample count should be multiple of channels"
    );
}

#[kithara::test(platform = all)]
fn multiple_chunks_consistent(tone_mp3: &'static [u8]) {
    let reader = Cursor::new(tone_mp3);

    let mut decoder =
        DecoderFactory::create_with_probe(reader, Some("mp3"), test_config()).unwrap();
    let spec = decoder.spec();

    let mut prev_len = None;
    let mut chunk_count = 0;

    while let Ok(DecoderChunkOutcome::Chunk(chunk)) = decoder.next_chunk() {
        chunk_count += 1;

        assert_eq!(chunk.samples.len() % spec.channels() as usize, 0);

        if chunk_count > 3
            && let Some(prev) = prev_len
        {
            let len = chunk.samples.len();
            assert!(
                len.saturating_mul(100) >= prev && len <= prev.saturating_mul(100),
                "Chunk size varies extremely: {len} vs {prev}"
            );
        }
        prev_len = Some(chunk.samples.len());

        if chunk_count > 100 {
            break;
        }
    }
}

#[kithara::test(platform = all)]
fn consecutive_chunks_differ(tone_wav: &'static [u8]) {
    let reader = Cursor::new(tone_wav);

    let mut decoder =
        DecoderFactory::create_with_probe(reader, Some("wav"), test_config()).unwrap();

    let first_chunk = AudioChunk::try_from(decoder.next_chunk().unwrap()).unwrap();
    let second_chunk = AudioChunk::try_from(decoder.next_chunk().unwrap()).unwrap();

    if first_chunk.samples.len() > 10 && second_chunk.samples.len() > 10 {
        let differs = first_chunk
            .samples
            .iter()
            .zip(second_chunk.samples.iter())
            .any(|(a, b)| (a - b).abs() > f32::EPSILON);
        assert!(differs, "Consecutive chunks should have different samples");
    }
}
