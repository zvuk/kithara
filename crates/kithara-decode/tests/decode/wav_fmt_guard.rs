use std::io::{Cursor, Seek, SeekFrom};

#[cfg(feature = "symphonia")]
use kithara_decode::DecoderBackend;
use kithara_decode::{DecodeError, DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
#[cfg(feature = "symphonia")]
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
use kithara_test_fixtures::fixtures::tone_wav;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

type TestDecoderConfig = DecoderConfig<NoResamplerBackend, TestPools>;

fn config() -> TestDecoderConfig {
    TestDecoderConfig::builder().pools(pools()).build()
}

const FUZZ_WAV_FMT_OVERFLOW: &[u8] = &[
    0x52, 0x49, 0x46, 0x46, 0x24, 0x10, 0x00, 0x00, 0x57, 0x41, 0x56, 0x45, 0x66, 0x6d, 0x74, 0x20,
    0x10, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00,
    0x02, 0x00, 0x10, 0x00, 0x64, 0x61, 0x74, 0x61, 0xf0, 0xff, 0xff, 0xff,
];

const FUZZ_WAV_FMT_OVERFLOW_BC697B0B: &[u8] =
    include_bytes!("fixtures/crash-bc697b0bc1b9fafc81729c958dc27804330b4963");

fn pcm_fmt_wav(channels: u16, bits_per_sample: u16, block_align: u16) -> Vec<u8> {
    let mut wav = Vec::with_capacity(44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&36_u32.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&44_100_u32.to_le_bytes());
    wav.extend_from_slice(&88_200_u32.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&0_u32.to_le_bytes());
    wav
}

fn extensible_pcm_wav(channels: u16, bits_per_sample: u16, channel_mask: u32) -> Vec<u8> {
    let bytes_per_sample = bits_per_sample / 8;
    let block_align = channels.saturating_mul(bytes_per_sample).max(1);
    let mut fmt = vec![0; 40];
    fmt[..2].copy_from_slice(&0xfffe_u16.to_le_bytes());
    fmt[2..4].copy_from_slice(&channels.to_le_bytes());
    fmt[4..8].copy_from_slice(&44_100_u32.to_le_bytes());
    fmt[8..12].copy_from_slice(&88_200_u32.to_le_bytes());
    fmt[12..14].copy_from_slice(&block_align.to_le_bytes());
    fmt[14..16].copy_from_slice(&bits_per_sample.to_le_bytes());
    fmt[16..18].copy_from_slice(&22_u16.to_le_bytes());
    fmt[18..20].copy_from_slice(&bits_per_sample.to_le_bytes());
    fmt[20..24].copy_from_slice(&channel_mask.to_le_bytes());
    fmt[24..28].copy_from_slice(&1_u32.to_le_bytes());
    fmt[28..].copy_from_slice(&[0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&0_u32.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&40_u32.to_le_bytes());
    wav.extend_from_slice(&fmt);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&0_u32.to_le_bytes());
    let riff_size = u32::try_from(wav.len().saturating_sub(8)).expect("WAV fits u32");
    wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
    wav
}

fn with_empty_id3(payload: &[u8]) -> Vec<u8> {
    let mut out = b"ID3\x04\0\0\0\0\0\0".to_vec();
    out.extend_from_slice(payload);
    out
}

fn configs() -> Vec<TestDecoderConfig> {
    let mut configs = vec![config()];
    #[cfg(feature = "symphonia")]
    configs.push(
        TestDecoderConfig::builder()
            .pools(pools())
            .backend(DecoderBackend::Symphonia)
            .build(),
    );
    configs
}

fn assert_invalid_data(bytes: &[u8]) {
    for decoder_config in configs() {
        match DecoderFactory::create_with_probe(Cursor::new(bytes.to_owned()), None, decoder_config)
        {
            Err(DecodeError::InvalidData { .. }) => {}
            Err(err) => panic!("expected InvalidData, got Err({err:?})"),
            Ok(_) => panic!("expected InvalidData, got Ok(decoder)"),
        }
    }
}

fn riff_wave(body: &[u8]) -> Vec<u8> {
    let mut wav = b"RIFF".to_vec();
    let riff_size = u32::try_from(body.len().saturating_add(4)).expect("WAV fits u32");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(body);
    wav
}

fn chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::from(id);
    let size = u32::try_from(payload.len()).expect("chunk fits u32");
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    out
}

fn duplicate_fmt_wav() -> Vec<u8> {
    let mut valid = Vec::with_capacity(16);
    valid.extend_from_slice(&1_u16.to_le_bytes());
    valid.extend_from_slice(&1_u16.to_le_bytes());
    valid.extend_from_slice(&44_100_u32.to_le_bytes());
    valid.extend_from_slice(&88_200_u32.to_le_bytes());
    valid.extend_from_slice(&2_u16.to_le_bytes());
    valid.extend_from_slice(&16_u16.to_le_bytes());
    let overflow = [
        0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00, 0x10,
        0x00,
    ];
    let mut body = chunk(*b"fmt ", &valid);
    body.extend_from_slice(&chunk(*b"fmt ", &overflow));
    body.extend_from_slice(&chunk(*b"data", &[]));
    riff_wave(&body)
}

fn oversized_extensible_fmt_wav() -> Vec<u8> {
    let mut fmt = vec![0; 64];
    fmt[..2].copy_from_slice(&0xfffe_u16.to_le_bytes());
    fmt[2..4].copy_from_slice(&2_u16.to_le_bytes());
    fmt[4..8].copy_from_slice(&44_100_u32.to_le_bytes());
    fmt[12..14].copy_from_slice(&4_u16.to_le_bytes());
    fmt[14..16].copy_from_slice(&16_u16.to_le_bytes());
    fmt[16..18].copy_from_slice(&22_u16.to_le_bytes());
    fmt[18..20].copy_from_slice(&16_u16.to_le_bytes());
    fmt[20..24].copy_from_slice(&3_u32.to_le_bytes());
    fmt[24..28].copy_from_slice(&1_u32.to_le_bytes());
    fmt[28..40].copy_from_slice(&[0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    fmt[40..44].copy_from_slice(b"fmt ");
    fmt[44..48].copy_from_slice(&16_u32.to_le_bytes());
    fmt[48..64].copy_from_slice(&[
        0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00, 0x10,
        0x00,
    ]);
    let mut body = chunk(*b"fmt ", &fmt);
    body.extend_from_slice(&chunk(*b"data", &[]));
    riff_wave(&body)
}

#[kithara::test]
fn create_with_probe_rejects_fuzz_wav_fmt_overflow() {
    assert_invalid_data(FUZZ_WAV_FMT_OVERFLOW);
}

#[kithara::test]
fn create_with_probe_rejects_fuzz_wav_bc697b0bc1b9() {
    assert_invalid_data(FUZZ_WAV_FMT_OVERFLOW_BC697B0B);
}

#[kithara::test]
fn create_with_probe_rejects_zero_channel_wav() {
    assert_invalid_data(&pcm_fmt_wav(0, 16, 2));
}

#[kithara::test]
fn create_with_probe_rejects_pcm_bits32_frame_overflow() {
    assert_invalid_data(&pcm_fmt_wav(20_000, 32, 2));
}

#[kithara::test]
fn create_with_probe_rejects_extensible_frame_overflow() {
    assert_invalid_data(&extensible_pcm_wav(40_000, 16, 0));
}

#[kithara::test]
fn create_with_probe_rejects_extensible_channel_mask_shift_overflow() {
    assert_invalid_data(&extensible_pcm_wav(32, 16, 0));
    assert_invalid_data(&extensible_pcm_wav(2, 16, 0x8000_0000));
}

#[kithara::test]
fn create_with_probe_rejects_invalid_pcm_bits() {
    assert_invalid_data(&pcm_fmt_wav(2, 40, 8));
}

#[kithara::test]
fn create_with_probe_rejects_id3_prefixed_fuzz_wav_fmt_overflow() {
    assert_invalid_data(&with_empty_id3(FUZZ_WAV_FMT_OVERFLOW));
}

#[kithara::test]
fn create_with_probe_rejects_duplicate_fmt_chunk() {
    assert_invalid_data(&duplicate_fmt_wav());
}

#[kithara::test]
fn create_with_probe_rejects_oversized_extensible_fmt() {
    assert_invalid_data(&oversized_extensible_fmt_wav());
}

#[cfg(feature = "symphonia")]
fn assert_symphonia_refuses(bytes: Vec<u8>, media: &MediaInfo) {
    let decoder_config = TestDecoderConfig::builder()
        .pools(pools())
        .backend(DecoderBackend::Symphonia)
        .build();
    match DecoderFactory::create_from_media_info(Cursor::new(bytes), media, decoder_config) {
        Err(_) => {}
        Ok(_) => panic!("expected open to fail, got Ok(decoder)"),
    }
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn symphonia_probe_refuses_wav_hidden_behind_leading_junk() {
    let mut bytes = b"APETAGEX".to_vec();
    bytes.extend_from_slice(FUZZ_WAV_FMT_OVERFLOW);
    let media = MediaInfo::builder().codec(AudioCodec::AacLc).build();
    assert_symphonia_refuses(bytes, &media);
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn symphonia_rejects_fmt_hidden_by_odd_list_pad() {
    assert_invalid_data(&odd_list_desynced_fmt());
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn symphonia_rejects_overflow_wav_at_nonzero_cursor() {
    let valid = pcm_fmt_wav(1, 16, 2);
    let mut bytes = valid.clone();
    let at = u64::try_from(bytes.len()).expect("WAV fits u64");
    bytes.extend(pcm_fmt_wav(0x8001, 16, 2));
    let mut cursor = Cursor::new(bytes);
    cursor.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Pcm)
        .container(ContainerFormat::Wav)
        .build();
    let decoder_config = TestDecoderConfig::builder()
        .pools(pools())
        .backend(DecoderBackend::Symphonia)
        .gapless(false)
        .build();
    match DecoderFactory::create_from_media_info(cursor, &media, decoder_config) {
        Err(DecodeError::InvalidData { .. }) => {}
        Err(err) => panic!("expected InvalidData, got Err({err:?})"),
        Ok(_) => panic!("expected InvalidData, got Ok(decoder)"),
    }
}

#[cfg(feature = "symphonia")]
fn odd_list_desynced_fmt() -> Vec<u8> {
    let payload = &pcm_fmt_wav(1, 16, 2)[20..36];
    let overflow = [
        0x01, 0x00, 0x01, 0x80, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00, 0x10,
        0x00,
    ];
    let mut shifted = vec![b'X'];
    shifted.extend_from_slice(b"fmt ");
    shifted.extend_from_slice(&16_u32.to_le_bytes());
    shifted.extend_from_slice(&overflow);
    let skip = 8 + 0x1020;
    if shifted.len() < skip {
        shifted.resize(skip, 0);
    }
    shifted.extend_from_slice(b"data");
    shifted.extend_from_slice(&0_u32.to_le_bytes());
    let mut body = chunk(*b"fmt ", payload);
    body.extend_from_slice(&chunk(*b"LIST", b"adtlZ"));
    body.extend_from_slice(&shifted);
    riff_wave(&body)
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn symphonia_mp4_probe_refuses_embedded_wav() {
    let media = MediaInfo::builder()
        .codec(AudioCodec::AacLc)
        .container(ContainerFormat::Mp4)
        .build();
    assert_symphonia_refuses(FUZZ_WAV_FMT_OVERFLOW.to_vec(), &media);
}

#[kithara::test]
fn create_with_probe_accepts_valid_wav(tone_wav: &'static [u8]) {
    for decoder_config in configs() {
        DecoderFactory::create_with_probe(Cursor::new(tone_wav), Some("wav"), decoder_config)
            .expect("valid PCM WAV opens");
    }
}

#[kithara::test]
fn create_with_probe_accepts_id3_prefixed_valid_wav(tone_wav: &'static [u8]) {
    for decoder_config in configs() {
        DecoderFactory::create_with_probe(
            Cursor::new(with_empty_id3(tone_wav)),
            None,
            decoder_config,
        )
        .expect("ID3-prefixed PCM WAV opens");
    }
}
