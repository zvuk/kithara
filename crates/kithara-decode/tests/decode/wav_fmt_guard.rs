use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
};

#[cfg(any(feature = "symphonia", apple_backend))]
use kithara_decode::DecoderBackend;
use kithara_decode::{DecodeError, DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
#[cfg(any(feature = "symphonia", apple_backend))]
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
fn symphonia_rejects_bounded_riff_exhausted_before_data() {
    assert_invalid_data(&lagged_lists_then_overflow_fmt());
}

#[cfg(any(feature = "symphonia", apple_backend))]
#[kithara::test]
fn mpeg_wav_at_the_current_cursor_uses_that_payload() {
    let suffix = kithara_test_fixtures::assets::decoder_mp3_wave_plain()
        .bytes()
        .to_vec();
    let prefix = pcm_fmt_wav(1, 16, 2);
    let at = u64::try_from(prefix.len()).expect("WAV fits u64");
    let mut bytes = prefix;
    bytes.extend_from_slice(&suffix);
    let mut cursor = Cursor::new(bytes);
    cursor.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .build();
    let decoder = DecoderFactory::create_from_media_info(cursor, &media, config())
        .expect("MPEG WAV at the cursor opens");
    let reference = DecoderFactory::create_from_media_info(Cursor::new(suffix), &media, config())
        .expect("MPEG WAV");
    assert_eq!(decoder.spec().sample_rate, reference.spec().sample_rate);
    assert_eq!(decoder.spec().channels(), reference.spec().channels());
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn symphonia_pcm_opens_the_wav_at_the_current_cursor() {
    let suffix = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_1024()
        .bytes()
        .to_vec();
    let prefix = pcm_fmt_wav(1, 16, 2);
    let at = u64::try_from(prefix.len()).expect("WAV fits u64");
    let mut bytes = prefix;
    bytes.extend_from_slice(&suffix);
    let mut cursor = Cursor::new(bytes);
    cursor.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Pcm)
        .container(ContainerFormat::Wav)
        .build();
    let decoder_config = TestDecoderConfig::builder()
        .pools(pools())
        .backend(DecoderBackend::Symphonia)
        .build();
    let decoder = DecoderFactory::create_from_media_info(cursor, &media, decoder_config)
        .expect("PCM WAV at the cursor opens");
    assert_eq!(decoder.spec().channels(), 2);
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn mpeg_wav_gapless_comes_from_the_wav_at_the_cursor() {
    let first = lame_mpeg_wav(576, 100);
    let second = lame_mpeg_wav(100, 200);
    let at = u64::try_from(first.len()).expect("WAV fits u64");
    let mut bytes = first.clone();
    bytes.extend_from_slice(&second);
    let mut cursor = Cursor::new(bytes);
    cursor.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .build();
    let decoder_config = || {
        TestDecoderConfig::builder()
            .pools(pools())
            .backend(DecoderBackend::Symphonia)
            .build()
    };
    let selected = DecoderFactory::create_from_media_info(cursor, &media, decoder_config())
        .expect("MPEG WAV at the cursor opens");
    let suffix =
        DecoderFactory::create_from_media_info(Cursor::new(second), &media, decoder_config())
            .expect("suffix MPEG WAV");
    let prefix =
        DecoderFactory::create_from_media_info(Cursor::new(first), &media, decoder_config())
            .expect("prefix MPEG WAV");
    let selected_trim = selected
        .gapless_profile(None)
        .gapless()
        .expect("selected trim");
    let suffix_trim = suffix.gapless_profile(None).gapless().expect("suffix trim");
    let prefix_trim = prefix.gapless_profile(None).gapless().expect("prefix trim");
    assert_ne!(suffix_trim.leading_frames, prefix_trim.leading_frames);
    assert_eq!(selected_trim.leading_frames, suffix_trim.leading_frames);
}

#[cfg(feature = "symphonia")]
fn lame_mpeg_wav(enc_delay: u32, enc_padding: u32) -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[0] = 0xff;
    frame[1] = 0xfb;
    frame[2] = 0x90;
    frame[3] = 0x00;
    let tag_off = 36;
    frame[tag_off..tag_off + 4].copy_from_slice(b"Xing");
    frame[tag_off + 4..tag_off + 8].copy_from_slice(&0x0000_000f_u32.to_be_bytes());
    frame[tag_off + 8..tag_off + 12].copy_from_slice(&100_u32.to_be_bytes());
    frame[tag_off + 12..tag_off + 16].copy_from_slice(&38_400_u32.to_be_bytes());
    frame[tag_off + 116..tag_off + 120].copy_from_slice(&0_u32.to_be_bytes());
    let lame_off = tag_off + 120;
    frame[lame_off..lame_off + 4].copy_from_slice(b"LAME");
    let trim = (enc_delay << 12) | (enc_padding & 0xfff);
    frame[lame_off + 21] = u8::try_from((trim >> 16) & 0xff).expect("trim byte");
    frame[lame_off + 22] = u8::try_from((trim >> 8) & 0xff).expect("trim byte");
    frame[lame_off + 23] = u8::try_from(trim & 0xff).expect("trim byte");
    let data_len = u32::try_from(frame.len()).expect("frame fits u32");
    let size = 4 + 8 + 16 + 8 + data_len + data_len % 2;
    let mut wav = Vec::with_capacity(usize::try_from(size + 8).expect("wav fits"));
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&0x55_u16.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&44_100_u32.to_le_bytes());
    wav.extend_from_slice(&16_000_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&0_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&frame);
    if data_len % 2 == 1 {
        wav.push(0);
    }
    wav
}

#[cfg(feature = "symphonia")]
fn wav_around(frame: &[u8]) -> Vec<u8> {
    let data_len = u32::try_from(frame.len()).expect("frame fits u32");
    let size = 4 + 8 + 16 + 8 + data_len + data_len % 2;
    let mut wav = Vec::with_capacity(usize::try_from(size + 8).expect("wav fits"));
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&0x55_u16.to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&44_100_u32.to_le_bytes());
    wav.extend_from_slice(&16_000_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&0_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(frame);
    if data_len % 2 == 1 {
        wav.push(0);
    }
    wav
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn elementary_mp3_at_a_later_cursor_stays_on_the_first_stream() {
    let first = kithara_test_fixtures::assets::signal_profile_mp3_libmp3lame_44100_2ch()
        .bytes()
        .to_vec();
    let second = kithara_test_fixtures::assets::rhythm_mp3_deck_a_120bpm_48k()
        .bytes()
        .to_vec();
    let at = u64::try_from(first.len()).expect("frame fits u64");
    let mut bytes = first.clone();
    bytes.extend_from_slice(&second);
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::MpegAudio)
        .build();
    let open_at = |payload: Vec<u8>, cursor: u64, gapless: bool| {
        let mut source = Cursor::new(payload);
        source.seek(SeekFrom::Start(cursor)).expect("seek");
        let decoder_config = TestDecoderConfig::builder()
            .pools(pools())
            .backend(DecoderBackend::Symphonia)
            .gapless(gapless)
            .build();
        DecoderFactory::create_from_media_info(source, &media, decoder_config)
            .expect("elementary MP3 opens")
    };
    let first_rate = open_at(first.clone(), 0, true).spec().sample_rate;
    let second_rate = open_at(second, 0, true).spec().sample_rate;
    assert_ne!(first_rate, second_rate);
    for gapless in [true, false] {
        let selected = open_at(bytes.clone(), at, gapless);
        assert_eq!(selected.spec().sample_rate, first_rate);
        if gapless {
            let selected_trim = selected
                .gapless_profile(None)
                .gapless()
                .map(|info| info.leading_frames);
            let first_trim = open_at(first.clone(), 0, true)
                .gapless_profile(None)
                .gapless()
                .map(|info| info.leading_frames);
            assert_eq!(selected_trim, first_trim);
        }
    }
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn mpeg_wav_gapless_stops_at_the_data_chunk() {
    let frame = {
        let mut frame = vec![0u8; 104];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x10, 0x00]);
        frame[36..40].copy_from_slice(b"Xing");
        frame[40..44].copy_from_slice(&0x0000_000f_u32.to_be_bytes());
        frame
    };
    let wav = wav_around(&frame);
    let mut followed = wav.clone();
    let mut tail = vec![0u8; 52 + 24];
    tail[52..56].copy_from_slice(b"LAME");
    let trim = (1_000_u32 << 12) | 1;
    tail[73] = u8::try_from((trim >> 16) & 0xff).expect("trim byte");
    tail[74] = u8::try_from((trim >> 8) & 0xff).expect("trim byte");
    tail[75] = u8::try_from(trim & 0xff).expect("trim byte");
    followed.extend_from_slice(&tail);
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .build();
    let open = |bytes: Vec<u8>| {
        DecoderFactory::create_from_media_info(Cursor::new(bytes), &media, config())
            .expect("truncated MPEG WAV opens")
    };
    let alone = open(wav).gapless_profile(None).gapless();
    let joined = open(followed).gapless_profile(None).gapless();
    assert_eq!(
        joined.map(|info| info.leading_frames),
        alone.map(|info| info.leading_frames)
    );
}

#[cfg(feature = "symphonia")]
struct MarkedCursor {
    inner: Cursor<Vec<u8>>,
    reject: u64,
    landed: Arc<AtomicU64>,
}

#[cfg(feature = "symphonia")]
impl Read for MarkedCursor {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[cfg(feature = "symphonia")]
impl Seek for MarkedCursor {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if let SeekFrom::Start(offset) = pos
            && offset == self.reject
        {
            return Err(io::Error::other("rejected seek"));
        }
        let landed = self.inner.seek(pos)?;
        self.landed.store(landed, Ordering::Relaxed);
        Ok(landed)
    }
}

#[cfg(feature = "symphonia")]
impl Drop for MarkedCursor {
    fn drop(&mut self) {
        self.landed.store(self.inner.position(), Ordering::Relaxed);
    }
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn failed_mpeg_wav_open_restores_the_caller_cursor() {
    let wav = lame_mpeg_wav(576, 100);
    let at = 16_u64;
    let mut bytes = vec![0_u8; usize::try_from(at).expect("prefix fits")];
    bytes.extend_from_slice(&wav);
    let data_at = at + 44;
    let landed = Arc::new(AtomicU64::new(u64::MAX));
    let mut source = MarkedCursor {
        inner: Cursor::new(bytes),
        reject: data_at,
        landed: Arc::clone(&landed),
    };
    source.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .build();
    let opened = DecoderFactory::create_from_media_info(source, &media, config());
    assert!(opened.is_err());
    assert_eq!(landed.load(Ordering::Relaxed), at);
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn failed_mpeg_wav_open_after_the_data_seek_restores_the_caller_cursor() {
    let wav = wav_around(&[]);
    let at = 16_u64;
    let mut bytes = vec![0_u8; usize::try_from(at).expect("prefix fits")];
    bytes.extend_from_slice(&wav);
    let landed = Arc::new(AtomicU64::new(u64::MAX));
    let mut source = MarkedCursor {
        inner: Cursor::new(bytes),
        reject: u64::MAX,
        landed: Arc::clone(&landed),
    };
    source.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .build();
    let decoder_config = TestDecoderConfig::builder()
        .pools(pools())
        .gapless(false)
        .build();
    let opened = DecoderFactory::create_from_media_info(source, &media, decoder_config);
    assert!(opened.is_err());
    assert_eq!(landed.load(Ordering::Relaxed), at);
}

#[cfg(feature = "symphonia")]
struct LengthRestore {
    inner: Cursor<Vec<u8>>,
    fail_next_start: bool,
    landed: Arc<AtomicU64>,
}

#[cfg(feature = "symphonia")]
impl Read for LengthRestore {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[cfg(feature = "symphonia")]
impl Seek for LengthRestore {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if matches!(pos, SeekFrom::End(0)) {
            self.fail_next_start = true;
            let landed = self.inner.seek(pos)?;
            self.landed.store(landed, Ordering::Relaxed);
            return Ok(landed);
        }
        if matches!(pos, SeekFrom::Start(_)) && self.fail_next_start {
            self.fail_next_start = false;
            return Err(io::Error::other("length restore failed"));
        }
        let landed = self.inner.seek(pos)?;
        self.landed.store(landed, Ordering::Relaxed);
        Ok(landed)
    }
}

#[cfg(feature = "symphonia")]
impl Drop for LengthRestore {
    fn drop(&mut self) {
        self.landed.store(self.inner.position(), Ordering::Relaxed);
    }
}

#[cfg(feature = "symphonia")]
#[kithara::test]
fn failed_length_restore_rejects_the_mpeg_wav_open() {
    let landed = Arc::new(AtomicU64::new(u64::MAX));
    let source = LengthRestore {
        inner: Cursor::new(lame_mpeg_wav(576, 100)),
        fail_next_start: false,
        landed: Arc::clone(&landed),
    };
    let media = MediaInfo::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .build();
    let decoder_config = TestDecoderConfig::builder()
        .pools(pools())
        .gapless(false)
        .build();
    let opened = DecoderFactory::create_from_media_info(source, &media, decoder_config);
    assert!(opened.is_err());
    assert_eq!(landed.load(Ordering::Relaxed), 0);
}

#[cfg(apple_backend)]
#[kithara::test(platform = apple)]
fn apple_flac_at_a_later_cursor_stays_on_the_first_stream() {
    let first = kithara_test_fixtures::assets::signal_profile_flac_flac_44100_2ch_16bit()
        .bytes()
        .to_vec();
    let second = kithara_test_fixtures::assets::signal_profile_flac_flac_48000_2ch_16bit()
        .bytes()
        .to_vec();
    let at = u64::try_from(first.len()).expect("flac fits u64");
    let mut bytes = first.clone();
    bytes.extend_from_slice(&second);
    let media = MediaInfo::builder()
        .codec(AudioCodec::Flac)
        .container(ContainerFormat::Flac)
        .build();
    let open_at = |payload: Vec<u8>, cursor: u64, gapless: bool| {
        let mut source = Cursor::new(payload);
        source.seek(SeekFrom::Start(cursor)).expect("seek");
        let decoder_config = TestDecoderConfig::builder()
            .pools(pools())
            .backend(DecoderBackend::Apple)
            .gapless(gapless)
            .build();
        DecoderFactory::create_from_media_info(source, &media, decoder_config)
            .expect("elementary FLAC opens")
    };
    let first_rate = open_at(first, 0, false).spec().sample_rate;
    let second_rate = open_at(second, 0, false).spec().sample_rate;
    assert_ne!(first_rate, second_rate);
    for gapless in [true, false] {
        let selected = open_at(bytes.clone(), at, gapless);
        assert_eq!(selected.spec().sample_rate, first_rate);
    }
}

#[cfg(apple_backend)]
#[kithara::test(platform = apple)]
fn apple_opens_the_wav_at_the_current_cursor() {
    let mono = pcm_fmt_wav(1, 16, 2);
    let mut stereo = pcm_fmt_wav(2, 16, 4);
    stereo[28..32].copy_from_slice(&(44_100_u32 * 4).to_le_bytes());
    let at = u64::try_from(mono.len()).expect("WAV fits u64");
    let mut bytes = mono;
    bytes.extend_from_slice(&stereo);
    let mut cursor = Cursor::new(bytes);
    cursor.seek(SeekFrom::Start(at)).expect("seek");
    let media = MediaInfo::builder()
        .codec(AudioCodec::Pcm)
        .container(ContainerFormat::Wav)
        .build();
    let decoder = DecoderFactory::create_from_media_info(cursor, &media, config())
        .expect("WAV at the cursor opens");
    assert_eq!(decoder.spec().channels(), 2);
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
fn lagged_lists_then_overflow_fmt() -> Vec<u8> {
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
    let mut consumed = 0_u64;
    let mut pos = 0_usize;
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
        }
    }
    let mut body = chunks;
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16_u32.to_le_bytes());
    body.extend_from_slice(&overflow);
    let mut wav = b"RIFF".to_vec();
    let riff_size = u32::try_from(consumed + 28).expect("WAV fits u32");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(&body);
    wav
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

#[cfg(any(feature = "symphonia", apple_backend))]
struct SecondStart {
    inner: Cursor<Vec<u8>>,
    at: u64,
    seen: Arc<AtomicU32>,
}

#[cfg(any(feature = "symphonia", apple_backend))]
impl Read for SecondStart {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[cfg(any(feature = "symphonia", apple_backend))]
impl Seek for SecondStart {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if let SeekFrom::Start(offset) = pos
            && offset == self.at
        {
            let seen = self.seen.fetch_add(1, Ordering::Relaxed) + 1;
            if seen == 2 {
                return Err(io::Error::other("restore seek"));
            }
        }
        self.inner.seek(pos)
    }
}

#[cfg(any(feature = "symphonia", apple_backend))]
#[kithara::test]
fn failed_container_restore_rejects_pcm_without_a_container(tone_wav: &'static [u8]) {
    let at = u64::try_from(tone_wav.len()).expect("wav fits u64");
    let mut bytes = tone_wav.to_vec();
    bytes.extend_from_slice(tone_wav);
    let media = MediaInfo::builder().codec(AudioCodec::Pcm).build();
    let seen = Arc::new(AtomicU32::new(0));
    let mut source = SecondStart {
        inner: Cursor::new(bytes),
        at,
        seen: Arc::clone(&seen),
    };
    source
        .seek(SeekFrom::Start(at))
        .expect("cursor at the second wav");
    seen.store(0, Ordering::Relaxed);
    let opened = DecoderFactory::create_from_media_info(source, &media, config());
    assert!(
        opened.is_err(),
        "a failed sniff restore must fail the open (start seeks at the cursor: {})",
        seen.load(Ordering::Relaxed)
    );
}

#[cfg(any(feature = "symphonia", apple_backend))]
#[kithara::test]
fn elementary_adts_at_a_later_cursor_stays_on_the_first_stream() {
    let first: &[u8] =
        include_bytes!("../../../kithara-test-fixtures/seeds/encoded-media/adts_aac_valid.aac");
    let second: &[u8] = include_bytes!("fixtures/layout-6.aac");
    let at = u64::try_from(first.len()).expect("adts fits u64");
    let mut bytes = first.to_vec();
    bytes.extend_from_slice(second);
    let media = MediaInfo::builder()
        .codec(AudioCodec::AacLc)
        .container(ContainerFormat::Adts)
        .build();
    let open_at = |payload: Vec<u8>, cursor: u64, gapless: bool| {
        let mut source = Cursor::new(payload);
        source.seek(SeekFrom::Start(cursor)).expect("seek");
        let decoder_config = TestDecoderConfig::builder()
            .pools(pools())
            .gapless(gapless)
            .build();
        DecoderFactory::create_from_media_info(source, &media, decoder_config).expect("ADTS opens")
    };
    let first_rate = open_at(first.to_vec(), 0, true).spec().sample_rate;
    let second_rate = open_at(second.to_vec(), 0, true).spec().sample_rate;
    assert_ne!(first_rate, second_rate);
    for gapless in [true, false] {
        let selected = open_at(bytes.clone(), at, gapless);
        assert_eq!(selected.spec().sample_rate, first_rate);
    }
}
