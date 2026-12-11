use std::io::Cursor;

use kithara_decode::{DecodeError, DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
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

fn assert_invalid_data(bytes: Vec<u8>) {
    match DecoderFactory::create_with_probe(Cursor::new(bytes), None, config()) {
        Err(DecodeError::InvalidData { .. }) => {}
        Err(err) => panic!("expected InvalidData, got Err({err:?})"),
        Ok(_) => panic!("expected InvalidData, got Ok(decoder)"),
    }
}

#[kithara::test]
fn create_with_probe_rejects_fuzz_wav_fmt_overflow() {
    assert_invalid_data(FUZZ_WAV_FMT_OVERFLOW.to_vec());
}

#[kithara::test]
fn create_with_probe_rejects_zero_channel_wav() {
    assert_invalid_data(pcm_fmt_wav(0, 16, 2));
}

#[kithara::test]
fn create_with_probe_rejects_pcm_bits32_frame_overflow() {
    assert_invalid_data(pcm_fmt_wav(20_000, 32, 2));
}

#[kithara::test]
fn create_with_probe_rejects_extensible_frame_overflow() {
    assert_invalid_data(extensible_pcm_wav(40_000, 16, 0));
}

#[kithara::test]
fn create_with_probe_rejects_extensible_channel_mask_shift_overflow() {
    assert_invalid_data(extensible_pcm_wav(32, 16, 0));
    assert_invalid_data(extensible_pcm_wav(2, 16, 0x8000_0000));
}

#[kithara::test]
fn create_with_probe_rejects_invalid_pcm_bits() {
    assert_invalid_data(pcm_fmt_wav(2, 40, 8));
}

#[kithara::test]
fn create_with_probe_rejects_id3_prefixed_fuzz_wav_fmt_overflow() {
    assert_invalid_data(with_empty_id3(FUZZ_WAV_FMT_OVERFLOW));
}

#[kithara::test]
fn create_with_probe_accepts_valid_wav(tone_wav: &'static [u8]) {
    DecoderFactory::create_with_probe(Cursor::new(tone_wav), Some("wav"), config())
        .expect("valid PCM WAV opens");
}

#[kithara::test]
fn create_with_probe_accepts_id3_prefixed_valid_wav(tone_wav: &'static [u8]) {
    DecoderFactory::create_with_probe(Cursor::new(with_empty_id3(tone_wav)), None, config())
        .expect("ID3-prefixed PCM WAV opens");
}
