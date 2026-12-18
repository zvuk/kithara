use std::io::{self, Cursor, Read, Seek, SeekFrom};

use kithara_stream::{AudioCodec, ContainerFormat};
use kithara_test_fixtures::unit_fixtures::{aac_init, aac_segment};
use kithara_test_utils::kithara;

use super::sniff::*;
use crate::{error::DecodeError, mp4::codec_from_mp4_fourcc, traits::BoxedSource};

#[cfg(apple_backend)]
#[kithara::test(platform = apple)]
fn classic_wav_layout_preserves_explicit_and_unestablished_declarations() {
    use kithara_signal::ChannelLayout;

    let stereo = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_1024().bytes();
    let mut mono = stereo.to_vec();
    mono[22..24].copy_from_slice(&1_u16.to_le_bytes());
    mono[28..32].copy_from_slice(&(44_100_u32 * 4).to_le_bytes());
    mono[32..34].copy_from_slice(&4_u16.to_le_bytes());
    let extensible = include_bytes!("../../tests/decode/fixtures/layout-2.wav").to_vec();
    let mut unspecified = extensible.clone();
    unspecified[40..44].fill(0);
    for (bytes, expected) in [
        (stereo.to_vec(), Some(ChannelLayout::STEREO)),
        (mono.clone(), Some(ChannelLayout::MONO)),
        (extensible, None),
        (unspecified, None),
    ] {
        let mut source: BoxedSource = Box::new(Cursor::new(bytes));
        assert_eq!(
            classic_wav_layout(&mut source, Some(ContainerFormat::Wav)).unwrap(),
            expected
        );
        assert_eq!(source.stream_position().unwrap(), 0);
    }
    let mut source: BoxedSource = Box::new(Cursor::new(stereo.to_vec()));
    source.seek(SeekFrom::Start(7)).unwrap();
    assert!(classic_wav_layout(&mut source, Some(ContainerFormat::Wav)).is_err());
    assert_eq!(source.stream_position().unwrap(), 7);
    let at = u64::try_from(stereo.len()).unwrap();
    let mut joined = stereo.to_vec();
    joined.extend_from_slice(&mono);
    let mut source: BoxedSource = Box::new(Cursor::new(joined));
    source.seek(SeekFrom::Start(at)).unwrap();
    assert_eq!(
        classic_wav_layout(&mut source, Some(ContainerFormat::Wav)).unwrap(),
        Some(ChannelLayout::MONO)
    );
    assert_eq!(source.stream_position().unwrap(), at);
}

struct ShortSource(Cursor<Vec<u8>>);

impl Read for ShortSource {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let len = out.len().min(3);
        self.0.read(&mut out[..len])
    }
}

impl Seek for ShortSource {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}

#[kithara::test]
fn container_probe_collects_short_signature_reads() {
    let bytes = b"RIFF\x04\0\0\0WAVE".to_vec();
    let mut source: BoxedSource = Box::new(ShortSource(Cursor::new(bytes.clone())));
    assert_eq!(
        sniff_container_from_source(&mut source).expect("container sniff"),
        Some(ContainerFormat::Wav)
    );
    assert_eq!(source.stream_position().expect("position restored"), 0);
    let mut source: BoxedSource = Box::new(ShortSource(Cursor::new(bytes)));
    source.seek(SeekFrom::Start(3)).expect("caller position");
    assert_eq!(
        sniff_container_from_source(&mut source).expect("container sniff"),
        None
    );
    assert_eq!(source.stream_position().expect("position restored"), 3);
}

#[kithara::test]
#[case(b"ID3\x04\0\0\x80\0\0\0".as_slice(), None)]
#[case(b"ID3\x04\0\0\0\0\0\0fLaC".as_slice(), Some(ContainerFormat::Flac))]
fn container_probe_restores_position_after_tagged_input(
    #[case] bytes: &[u8],
    #[case] expected: Option<ContainerFormat>,
) {
    let mut source: BoxedSource = Box::new(Cursor::new(bytes.to_vec()));
    assert_eq!(
        sniff_container_from_source(&mut source).expect("container sniff"),
        expected
    );
    assert_eq!(source.stream_position().expect("caller position"), 0);
    source
        .seek(SeekFrom::Start(3))
        .expect("set caller position");
    let _ = sniff_container_from_source(&mut source).expect("container sniff");
    assert_eq!(source.stream_position().expect("caller position"), 3);
}

#[kithara::test]
fn sniff_container_reads_the_wav_at_the_cursor() {
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&4_u32.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    let mut bytes = b"not-a-container".to_vec();
    let at = u64::try_from(bytes.len()).unwrap();
    bytes.extend_from_slice(&wav);
    let mut source: BoxedSource = Box::new(Cursor::new(bytes));
    assert_eq!(
        sniff_container_from_source(&mut source).expect("container sniff"),
        None
    );
    source.seek(SeekFrom::Start(at)).unwrap();
    assert_eq!(
        sniff_container_from_source(&mut source).expect("container sniff"),
        Some(ContainerFormat::Wav)
    );
    assert_eq!(source.stream_position().unwrap(), at);
}

#[kithara::test]
fn sniff_container_detects_hls_fmp4_init_and_segment(aac_init: Vec<u8>, aac_segment: Vec<u8>) {
    let mut init_source: BoxedSource = Box::new(Cursor::new(aac_init));
    assert_eq!(
        sniff_container_from_source(&mut init_source).expect("container sniff"),
        Some(ContainerFormat::Fmp4)
    );
    assert_eq!(init_source.stream_position().expect("source position"), 0);

    let mut segment_source: BoxedSource = Box::new(Cursor::new(aac_segment));
    assert_eq!(
        sniff_container_from_source(&mut segment_source).expect("container sniff"),
        Some(ContainerFormat::Fmp4)
    );
    assert_eq!(
        segment_source.stream_position().expect("source position"),
        0
    );
}

#[kithara::test]
#[case::pcm(1, true, Some(AudioCodec::Pcm))]
#[case::float(3, true, Some(AudioCodec::Pcm))]
#[case::mpeg(0x55, true, Some(AudioCodec::Mp3))]
#[case::unsupported(0x1234, true, None)]
#[case::foreign_guid(1, false, None)]
fn extensible_wave_codec_comes_from_its_subformat(
    #[case] tag: u32,
    #[case] standard_guid: bool,
    #[case] expected: Option<AudioCodec>,
) {
    let mut fmt = vec![0; 40];
    fmt[..2].copy_from_slice(&0xfffe_u16.to_le_bytes());
    fmt[2..4].copy_from_slice(&2_u16.to_le_bytes());
    fmt[12..14].copy_from_slice(&8_u16.to_le_bytes());
    fmt[14..16].copy_from_slice(&32_u16.to_le_bytes());
    fmt[16..18].copy_from_slice(&22_u16.to_le_bytes());
    fmt[18..20].copy_from_slice(&32_u16.to_le_bytes());
    fmt[20..24].copy_from_slice(&3_u32.to_le_bytes());
    fmt[24..28].copy_from_slice(&tag.to_le_bytes());
    fmt[28..].copy_from_slice(&[0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    if !standard_guid {
        fmt[39] = 0;
    }
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&60_u32.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&40_u32.to_le_bytes());
    wav.extend_from_slice(&fmt);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&0_u32.to_le_bytes());
    let mut source: BoxedSource = Box::new(Cursor::new(wav));
    assert_eq!(sniff_wav_codec(&mut source).ok(), expected);
    assert_eq!(source.stream_position().expect("position restored"), 0);
}

#[kithara::test]
fn test_probe_from_direct_codec() {
    let hint = ProbeHint {
        codec: Some(AudioCodec::Vorbis),
        ..Default::default()
    };
    let codec = probe_codec(&hint).expect("BUG: should probe successfully");
    assert_eq!(codec, AudioCodec::Vorbis);
}

#[kithara::test]
#[case(*b"mp4a", Some(AudioCodec::AacLc))]
#[case(*b"fLaC", Some(AudioCodec::Flac))]
#[case(*b"alac", Some(AudioCodec::Alac))]
#[case(*b"avc1", None)]
fn test_codec_from_mp4_fourcc(#[case] fourcc: [u8; 4], #[case] expected: Option<AudioCodec>) {
    assert_eq!(codec_from_mp4_fourcc(fourcc), expected);
}

#[kithara::test]
#[case("mp3", AudioCodec::Mp3)]
#[case("aac", AudioCodec::AacLc)]
#[case("flac", AudioCodec::Flac)]
#[case("opus", AudioCodec::Opus)]
#[case("MP3", AudioCodec::Mp3)]
fn test_probe_from_extension(#[case] extension: &str, #[case] expected: AudioCodec) {
    let hint = ProbeHint {
        extension: Some(extension.into()),
        ..Default::default()
    };
    let codec = probe_codec(&hint).expect("BUG: should probe successfully");
    assert_eq!(codec, expected);
}

#[kithara::test]
#[case(ContainerFormat::MpegAudio, AudioCodec::Mp3)]
fn test_probe_from_container(#[case] container: ContainerFormat, #[case] expected: AudioCodec) {
    let hint = ProbeHint {
        container: Some(container),
        ..Default::default()
    };
    let codec = probe_codec(&hint).expect("BUG: should probe successfully");
    assert_eq!(codec, expected);
}

#[kithara::test]
#[case::codec_over_extension(ProbeHint { codec: Some(AudioCodec::Flac), extension: Some("mp3".into()), ..Default::default() }, AudioCodec::Flac)]
#[case::extension_over_container(ProbeHint { extension: Some("flac".into()), container: Some(ContainerFormat::MpegAudio), ..Default::default() }, AudioCodec::Flac)]
fn test_probe_priority(#[case] hint: ProbeHint, #[case] expected: AudioCodec) {
    let codec = probe_codec(&hint).expect("BUG: should probe successfully");
    assert_eq!(codec, expected);
}

#[kithara::test]
#[case(ProbeHint { container: Some(ContainerFormat::Mp4), ..Default::default() })]
#[case(ProbeHint { container: Some(ContainerFormat::Ogg), ..Default::default() })]
#[case(ProbeHint { container: Some(ContainerFormat::Wav), ..Default::default() })]
#[case(ProbeHint::default())]
#[case(ProbeHint { extension: Some("xyz".into()), ..Default::default() })]
#[case(ProbeHint { container: Some(ContainerFormat::Mkv), ..Default::default() })]
fn test_probe_fails_for_insufficient_hints(#[case] hint: ProbeHint) {
    let result = probe_codec(&hint);
    assert!(matches!(result, Err(DecodeError::ProbeFailed)));
}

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

fn riff_wave(body: &[u8]) -> Vec<u8> {
    let mut wav = b"RIFF".to_vec();
    let payload_len = body.len().saturating_add(4);
    let riff_size = u32::try_from(payload_len).expect("WAV fits u32");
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
    let valid = {
        let mut fmt = Vec::with_capacity(16);
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&1_u16.to_le_bytes());
        fmt.extend_from_slice(&44_100_u32.to_le_bytes());
        fmt.extend_from_slice(&88_200_u32.to_le_bytes());
        fmt.extend_from_slice(&2_u16.to_le_bytes());
        fmt.extend_from_slice(&16_u16.to_le_bytes());
        fmt
    };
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

const FUZZ_WAV_FMT_OVERFLOW: &[u8] = &[
    0x52, 0x49, 0x46, 0x46, 0x24, 0x10, 0x00, 0x00, 0x57, 0x41, 0x56, 0x45, 0x66, 0x6d, 0x74, 0x20,
    0x10, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00,
    0x02, 0x00, 0x10, 0x00, 0x64, 0x61, 0x74, 0x61, 0xf0, 0xff, 0xff, 0xff,
];

const FUZZ_WAV_FMT_OVERFLOW_BC697B0B: &[u8] =
    include_bytes!("../../tests/decode/fixtures/crash-bc697b0bc1b9fafc81729c958dc27804330b4963");

#[kithara::test]
fn sniff_wav_format_rejects_overflow_fmt() {
    for bytes in [
        FUZZ_WAV_FMT_OVERFLOW.to_vec(),
        FUZZ_WAV_FMT_OVERFLOW_BC697B0B.to_vec(),
        pcm_fmt_wav(0, 16, 2),
        pcm_fmt_wav(20_000, 32, 2),
        extensible_pcm_wav(40_000, 16, 0),
        extensible_pcm_wav(32, 16, 0),
        extensible_pcm_wav(2, 16, 0x8000_0000),
        pcm_fmt_wav(2, 40, 8),
        duplicate_fmt_wav(),
        oversized_extensible_fmt_wav(),
    ] {
        let mut source: BoxedSource = Box::new(Cursor::new(bytes));
        assert!(matches!(
            sniff_wav_format(&mut source),
            Err(DecodeError::InvalidData { .. })
        ));
    }
}

#[kithara::test]
fn sniff_wav_format_accepts_valid_pcm() {
    let bytes = kithara_test_fixtures::fixtures::tone_wav();
    let mut source: BoxedSource = Box::new(Cursor::new(bytes.to_vec()));
    let (codec, align) = sniff_wav_format(&mut source).expect("valid PCM WAV");
    assert_eq!(codec, AudioCodec::Pcm);
    assert!(align.get() > 0);
}

#[kithara::test]
fn sniff_wav_format_rejects_fmt_hidden_by_odd_list_pad() {
    let mut source: BoxedSource = Box::new(Cursor::new(odd_list_desynced_fmt()));
    assert!(matches!(
        sniff_wav_format(&mut source),
        Err(DecodeError::InvalidData { .. })
    ));
}

#[kithara::test]
fn sniff_wav_format_rejects_overflow_at_the_current_cursor() {
    let valid = pcm_fmt_wav(1, 16, 2);
    let mut bytes = valid.clone();
    let at = u64::try_from(bytes.len()).expect("WAV fits u64");
    bytes.extend(pcm_fmt_wav(0x8001, 16, 2));
    let mut cursor = Cursor::new(bytes);
    cursor.seek(SeekFrom::Start(at)).expect("seek");
    let mut source: BoxedSource = Box::new(cursor);
    assert!(matches!(
        sniff_wav_format(&mut source),
        Err(DecodeError::InvalidData { .. })
    ));
}

#[kithara::test]
fn sniff_wav_format_accepts_even_list_before_data() {
    let payload = &pcm_fmt_wav(1, 16, 2)[20..36];
    let mut body = chunk(*b"fmt ", payload);
    body.extend_from_slice(&chunk(*b"LIST", b"adtl"));
    body.extend_from_slice(&chunk(*b"data", b""));
    let mut source: BoxedSource = Box::new(Cursor::new(riff_wave(&body)));
    let (codec, align) = sniff_wav_format(&mut source).expect("LIST before data");
    assert_eq!(codec, AudioCodec::Pcm);
    assert_eq!(align.get(), 2);
}

#[kithara::test]
fn sniff_wav_format_rejects_bounded_riff_exhausted_before_data() {
    let (wav, chunks) = lagged_lists_then_overflow_fmt();
    let (consumed, lag, pos) = list_reader_budget(&chunks);
    let parent_len = consumed + 24;
    assert_eq!(pos, chunks.len());
    assert!(lag >= 17);
    assert!(parent_len - consumed >= 24);
    let header_at = 12 + chunks.len();
    assert!(header_at + 8 > 12 + usize::try_from(parent_len).expect("parent fits usize"));
    let mut source: BoxedSource = Box::new(Cursor::new(wav));
    assert!(matches!(
        sniff_wav_format(&mut source),
        Err(DecodeError::InvalidData {
            detail: "WAV is missing a data chunk",
        })
    ));
}

#[kithara::test]
fn sniff_wav_format_accepts_unknown_length_stream() {
    let payload = &pcm_fmt_wav(1, 16, 2)[20..36];
    let mut body = chunk(*b"fmt ", payload);
    body.extend_from_slice(b"data");
    body.extend_from_slice(&u32::MAX.to_le_bytes());
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&u32::MAX.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(&body);
    let mut source: BoxedSource = Box::new(Cursor::new(wav));
    let (codec, align) = sniff_wav_format(&mut source).expect("streaming WAV");
    assert_eq!(codec, AudioCodec::Pcm);
    assert_eq!(align.get(), 2);
}

fn lagged_lists_then_overflow_fmt() -> (Vec<u8>, Vec<u8>) {
    let payload = &pcm_fmt_wav(1, 16, 2)[20..36];
    let overflow = [
        0x01, 0x00, 0x01, 0x80, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00, 0x10,
        0x00,
    ];
    let mut chunks = chunk(*b"fmt ", payload);
    for _ in 0..17 {
        chunks.extend_from_slice(&chunk(*b"LIST", b"adtlZ"));
        chunks.push(b'X');
    }
    let (consumed, _, _) = list_reader_budget(&chunks);
    let parent_len = consumed + 24;
    let mut body = chunks.clone();
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16_u32.to_le_bytes());
    body.extend_from_slice(&overflow);
    let mut wav = b"RIFF".to_vec();
    let riff_size = u32::try_from(parent_len + 4).expect("WAV fits u32");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(&body);
    (wav, chunks)
}

fn list_reader_budget(chunks: &[u8]) -> (u64, u64, usize) {
    let mut pos = 0_usize;
    let mut consumed = 0_u64;
    let mut lag = 0_u64;
    while pos < chunks.len() {
        if !consumed.is_multiple_of(2) {
            pos += 1;
            consumed += 1;
        }
        if pos + 8 > chunks.len() {
            break;
        }
        let tag = &chunks[pos..pos + 4];
        let size = u32::from_le_bytes(
            chunks[pos + 4..pos + 8]
                .try_into()
                .expect("chunk size is 4 bytes"),
        );
        pos += 8;
        consumed += 8;
        let size_u = u64::from(size);
        pos += usize::try_from(size_u).expect("chunk fits usize");
        consumed += size_u;
        if tag == b"LIST" && size >= 4 && !(size - 4).is_multiple_of(2) {
            pos += 1;
            lag += 1;
        }
    }
    (consumed, lag, pos)
}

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
