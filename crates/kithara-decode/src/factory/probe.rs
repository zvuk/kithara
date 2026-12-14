use std::{
    io::{self, Read, Seek, SeekFrom},
    num::NonZeroU16,
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo, id3v2_tag_len};

use crate::{
    error::{DecodeError, DecodeResult},
    mp4::{codec_from_mp4_fourcc, sniff_mp4_codec, sniff_mp4_fragmented},
    traits::BoxedSource,
};

/// Hints for codec probing.
#[derive(Debug, Clone, Default)]
pub(crate) struct ProbeHint {
    /// Known codec (the highest priority).
    pub(crate) codec: Option<AudioCodec>,
    /// Container format hint.
    pub(crate) container: Option<ContainerFormat>,
    /// File extension hint (e.g., "mp3", "aac").
    pub(crate) extension: Option<String>,
}

/// Resolve `(codec, container)` from a probe hint.
pub(super) fn resolve_codec_container(
    hint: &ProbeHint,
) -> DecodeResult<(AudioCodec, Option<ContainerFormat>)> {
    Ok((probe_codec(hint)?, hint.container))
}

pub(super) fn probe_source_hint<S: HasPool<u8>>(
    source: &mut BoxedSource,
    hint: &ProbeHint,
    pools: &PoolRegion<S>,
) -> DecodeResult<ProbeHint> {
    let mut hint = hint.clone();
    if hint.container.is_none() {
        hint.container = sniff_container_from_source(source)?;
    }
    if hint.codec.is_none()
        && matches!(
            hint.container,
            Some(ContainerFormat::Mp4 | ContainerFormat::Fmp4)
        )
    {
        hint.codec = sniff_mp4_codec(&mut **source, pools)?.and_then(codec_from_mp4_fourcc);
    }
    if hint.codec.is_none() && hint.container == Some(ContainerFormat::Ogg) {
        hint.codec = Some(sniff_ogg_codec(source)?);
    }
    if hint.codec.is_none() && hint.container == Some(ContainerFormat::Caf) {
        hint.codec = Some(sniff_caf_codec(source)?);
    }
    if hint.container == Some(ContainerFormat::Wav) {
        hint.codec = Some(sniff_wav_codec(source)?);
    }
    Ok(hint)
}

/// Position the encoded input at its first audio/container byte.
pub(crate) fn skip_id3_tags(source: &mut BoxedSource, origin: u64) -> DecodeResult<u64> {
    let mut offset = origin;
    loop {
        source.seek(SeekFrom::Start(offset))?;
        let mut prefix = [0; 10];
        source.read_exact(&mut prefix)?;
        if !prefix.starts_with(b"ID3") {
            source.seek(SeekFrom::Start(offset))?;
            return Ok(offset);
        }
        let len = id3v2_tag_len(&prefix).ok_or(DecodeError::InvalidData {
            detail: "invalid ID3v2 header",
        })?;
        offset = offset.checked_add(len).ok_or(DecodeError::InvalidData {
            detail: "ID3v2 extent overflow",
        })?;
    }
}

pub(super) fn sniff_wav_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
    sniff_wav_format(source).map(|(codec, _)| codec)
}

pub(crate) fn sniff_wav_format(source: &mut BoxedSource) -> DecodeResult<(AudioCodec, NonZeroU16)> {
    let position = source.stream_position()?;
    let result = read_wav_format(source);
    source.seek(SeekFrom::Start(position))?;
    result
}

fn read_wav_format(source: &mut BoxedSource) -> DecodeResult<(AudioCodec, NonZeroU16)> {
    let origin = source.stream_position()?;
    let end = wave_extent(source, origin)?;
    let mut found = None;
    let mut saw_data = false;
    while source
        .stream_position()?
        .checked_add(8)
        .is_some_and(|next| next <= end)
    {
        let mut header = [0; 8];
        source.read_exact(&mut header)?;
        let size = u32::from_le_bytes(
            header[4..]
                .try_into()
                .map_err(|_| DecodeError::ProbeFailed)?,
        );
        let start = source.stream_position()?;
        let chunk_end = bounded_wav_chunk_end(start, size, end)?;
        if &header[..4] == b"data" {
            saw_data = true;
            break;
        }
        if &header[..4] == b"fmt " {
            read_wav_fmt_chunk(source, u64::from(size), &mut found)?;
        }
        let Some(next) = wav_chunk_next(&header[..4], size, chunk_end, end) else {
            break;
        };
        source.seek(SeekFrom::Start(next))?;
    }
    let found = found.ok_or(DecodeError::InvalidData {
        detail: "WAV is missing a fmt chunk",
    })?;
    if !saw_data {
        return Err(DecodeError::InvalidData {
            detail: "WAV is missing a data chunk",
        });
    }
    Ok(found)
}

fn bounded_wav_chunk_end(start: u64, size: u32, end: u64) -> DecodeResult<u64> {
    start
        .checked_add(u64::from(size))
        .filter(|chunk_end| *chunk_end <= end)
        .ok_or(DecodeError::ProbeFailed)
}

fn wav_chunk_next(id: &[u8], size: u32, chunk_end: u64, end: u64) -> Option<u64> {
    let odd = u64::from(!size.is_multiple_of(2));
    let align = if id == b"LIST" {
        odd.saturating_mul(2)
    } else {
        odd
    };
    chunk_end.checked_add(align).filter(|next| *next <= end)
}

fn read_wav_fmt_chunk(
    source: &mut BoxedSource,
    size: u64,
    found: &mut Option<(AudioCodec, NonZeroU16)>,
) -> DecodeResult<()> {
    if found.is_some() {
        return Err(DecodeError::InvalidData {
            detail: "WAV contains a duplicate fmt chunk",
        });
    }
    *found = Some(read_fmt_payload(source, size)?);
    Ok(())
}

fn read_fmt_payload(source: &mut BoxedSource, size: u64) -> DecodeResult<(AudioCodec, NonZeroU16)> {
    if size < 16 {
        return Err(DecodeError::ProbeFailed);
    }
    let mut fmt = [0; 40];
    let len = usize::try_from(size.min(fmt.len() as u64)).map_err(|_| DecodeError::ProbeFailed)?;
    source.read_exact(&mut fmt[..len])?;
    let block_align = NonZeroU16::new(u16::from_le_bytes([fmt[12], fmt[13]])).ok_or(
        DecodeError::InvalidData {
            detail: "WAV block alignment is zero",
        },
    )?;
    let num_channels = u16::from_le_bytes([fmt[2], fmt[3]]);
    let bits_per_sample = u16::from_le_bytes([fmt[14], fmt[15]]);
    validate_wav_fmt_layout(num_channels, bits_per_sample)?;
    let outer_tag = u16::from_le_bytes([fmt[0], fmt[1]]);
    validate_wav_fmt_cb_size(outer_tag, size, &fmt)?;
    let tag = if outer_tag == 0xfffe {
        if size < 40
            || u16::from_le_bytes([fmt[16], fmt[17]]) < 22
            || fmt[26..40] != [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
        {
            return Err(DecodeError::ProbeFailed);
        }
        let channel_mask = u32::from_le_bytes([fmt[20], fmt[21], fmt[22], fmt[23]]);
        validate_wav_extensible_channel_mask(num_channels, channel_mask)?;
        u16::from_le_bytes([fmt[24], fmt[25]])
    } else {
        outer_tag
    };
    validate_wav_fmt_bits(tag, bits_per_sample)?;
    let codec = match tag {
        1 | 3 | 6 | 7 => AudioCodec::Pcm,
        0x55 => AudioCodec::Mp3,
        2 | 0x11 => AudioCodec::Adpcm,
        _ => return Err(DecodeError::ProbeFailed),
    };
    Ok((codec, block_align))
}

fn validate_wav_fmt_cb_size(tag: u16, size: u64, fmt: &[u8; 40]) -> DecodeResult<()> {
    if matches!(tag, 2 | 0x11) && size < 18 {
        return Err(DecodeError::InvalidData {
            detail: "WAV adpcm fmt chunk is missing its extension",
        });
    }
    if matches!(tag, 2 | 6 | 7 | 0x11 | 0xfffe) && size >= 18 {
        let cb_size = u16::from_le_bytes([fmt[16], fmt[17]]);
        if u64::from(cb_size) + 18 != size {
            return Err(DecodeError::InvalidData {
                detail: "WAV fmt extension length does not match chunk size",
            });
        }
    }
    Ok(())
}

fn validate_wav_fmt_layout(num_channels: u16, bits_per_sample: u16) -> DecodeResult<()> {
    if num_channels == 0 {
        return Err(DecodeError::InvalidData {
            detail: "WAV channel count is zero",
        });
    }
    if !bits_per_sample.is_multiple_of(8) {
        return Ok(());
    }
    let bytes_per_sample = bits_per_sample / 8;
    if bytes_per_sample == 0 {
        return Ok(());
    }
    num_channels
        .checked_mul(bytes_per_sample)
        .map(|_| ())
        .ok_or(DecodeError::InvalidData {
            detail: "WAV fmt frame size overflows",
        })
}

fn validate_wav_extensible_channel_mask(num_channels: u16, channel_mask: u32) -> DecodeResult<()> {
    if num_channels > 32 {
        return Err(DecodeError::InvalidData {
            detail: "WAV extensible channel count exceeds mask width",
        });
    }
    let channels = u32::from(num_channels);
    let ones = channel_mask.count_ones();
    if channels > ones {
        let channel_diff = channels - ones;
        if channel_diff >= 32 || channel_mask & 0x8000_0000 != 0 {
            return Err(DecodeError::InvalidData {
                detail: "WAV extensible channel mask cannot be repaired",
            });
        }
    }
    Ok(())
}

fn validate_wav_fmt_bits(tag: u16, bits_per_sample: u16) -> DecodeResult<()> {
    let ok = match tag {
        1 => matches!(bits_per_sample, 8 | 16 | 24 | 32),
        3 => matches!(bits_per_sample, 32 | 64),
        2 | 0x11 => bits_per_sample == 4,
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        Err(DecodeError::InvalidData {
            detail: "WAV bits per sample is invalid for format",
        })
    }
}

/// Classic WAVE mono/stereo defines speaker order; extensible declarations keep their own mask.
#[cfg(apple_backend)]
pub(super) fn classic_wav_layout(
    source: &mut BoxedSource,
    container: Option<ContainerFormat>,
) -> DecodeResult<Option<kithara_signal::ChannelLayout>> {
    if container != Some(ContainerFormat::Wav) {
        return Ok(None);
    }
    let position = source.stream_position()?;
    let layout = (|| {
        let range = wav_chunk_range(source, *b"fmt ")?;
        if range.end - range.start < 16 {
            return Err(DecodeError::ProbeFailed);
        }
        let mut fields = [0; 4];
        source.read_exact(&mut fields)?;
        let format = u16::from_le_bytes([fields[0], fields[1]]);
        let channels = u16::from_le_bytes([fields[2], fields[3]]);
        Ok(match (format, channels) {
            (1 | 3, 1) => Some(kithara_signal::ChannelLayout::MONO),
            (1 | 3, 2) => Some(kithara_signal::ChannelLayout::STEREO),
            _ => None,
        })
    })();
    source.seek(SeekFrom::Start(position))?;
    layout
}

pub(crate) fn wav_data_range(source: &mut BoxedSource) -> DecodeResult<std::ops::Range<u64>> {
    wav_chunk_range(source, *b"data")
}

#[cfg(apple_backend)]
pub(super) fn wav_container_end(source: &mut BoxedSource) -> DecodeResult<u64> {
    let origin = source.stream_position()?;
    let end = wave_extent(source, origin);
    source.seek(SeekFrom::Start(origin))?;
    end
}

fn wave_extent(source: &mut BoxedSource, origin: u64) -> DecodeResult<u64> {
    let origin = skip_id3_tags(source, origin)?;
    let mut header = [0; 12];
    source.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Err(DecodeError::ProbeFailed);
    }
    let size = u32::from_le_bytes(
        header[4..8]
            .try_into()
            .map_err(|_| DecodeError::ProbeFailed)?,
    );
    if size < 4 {
        return Err(DecodeError::ProbeFailed);
    }
    if size == u32::MAX {
        return Ok(u64::MAX);
    }
    origin
        .checked_add(u64::from(size))
        .and_then(|end| end.checked_add(8))
        .ok_or(DecodeError::ProbeFailed)
}

/// Locate a RIFF chunk without crossing the declared container extent.
fn wav_chunk_range(source: &mut BoxedSource, id: [u8; 4]) -> DecodeResult<std::ops::Range<u64>> {
    let origin = source.stream_position()?;
    let end = wave_extent(source, origin)?;
    while source
        .stream_position()?
        .checked_add(8)
        .is_some_and(|next| next <= end)
    {
        let mut chunk = [0; 8];
        source.read_exact(&mut chunk)?;
        let size = u32::from_le_bytes(
            chunk[4..]
                .try_into()
                .map_err(|_| DecodeError::ProbeFailed)?,
        );
        let start = source.stream_position()?;
        let chunk_end = bounded_wav_chunk_end(start, size, end)?;
        if chunk[..4] == id {
            return Ok(start..chunk_end);
        }
        let next = chunk_end
            .checked_add(u64::from(size % 2))
            .filter(|next| *next <= end)
            .ok_or(DecodeError::ProbeFailed)?;
        source.seek(SeekFrom::Start(next))?;
    }
    Err(DecodeError::ProbeFailed)
}

/// Read the identification packet at the beginning of an Ogg stream.
pub(super) fn sniff_ogg_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
    let position = source.stream_position()?;
    let result = read_ogg_codec(source);
    source.seek(SeekFrom::Start(position))?;
    result
}

fn read_ogg_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
    source.seek(SeekFrom::Start(0))?;
    let mut header = [0; 27];
    source.read_exact(&mut header)?;
    if &header[..4] != b"OggS" || header[4] != 0 || header[5] & 3 != 2 {
        return Err(DecodeError::ProbeFailed);
    }
    let segments = usize::from(header[26]);
    let mut lacing = [0; 255];
    source.read_exact(&mut lacing[..segments])?;
    if segments == 0 || lacing[0] < 8 {
        return Err(DecodeError::ProbeFailed);
    }
    let mut packet = [0; 8];
    source.read_exact(&mut packet)?;
    match &packet {
        b"OpusHead" => Ok(AudioCodec::Opus),
        [1, b'v', b'o', b'r', b'b', b'i', b's', ..] => Ok(AudioCodec::Vorbis),
        _ => Err(DecodeError::ProbeFailed),
    }
}

/// CAF's description chunk identifies the codec independently of the extension.
pub(super) fn sniff_caf_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
    let position = source.stream_position()?;
    let result = read_caf_codec(source);
    source.seek(SeekFrom::Start(position))?;
    result
}

fn read_caf_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
    source.seek(SeekFrom::Start(0))?;
    let mut header = [0; 8];
    source.read_exact(&mut header)?;
    if &header[..4] != b"caff" || header[4..6] != [0, 1] {
        return Err(DecodeError::ProbeFailed);
    }
    loop {
        let mut chunk = [0; 12];
        source.read_exact(&mut chunk)?;
        let size = i64::from_be_bytes(
            chunk[4..12]
                .try_into()
                .map_err(|_| DecodeError::ProbeFailed)?,
        );
        if size < 0 {
            return Err(DecodeError::ProbeFailed);
        }
        if &chunk[..4] == b"desc" {
            if size != 32 {
                return Err(DecodeError::ProbeFailed);
            }
            let mut description = [0; 32];
            source.read_exact(&mut description)?;
            return match &description[8..12] {
                b"alac" => Ok(AudioCodec::Alac),
                b"lpcm" => Ok(AudioCodec::Pcm),
                _ => Err(DecodeError::ProbeFailed),
            };
        }
        source.seek(SeekFrom::Current(size))?;
    }
}

/// Byte sniff for inputs that arrive without container metadata.
/// An unrecognized prefix is `Ok(None)`. A failed seek back to the entry
/// position fails the open.
pub(crate) fn sniff_container_from_source(
    source: &mut BoxedSource,
) -> DecodeResult<Option<ContainerFormat>> {
    let Ok(position) = source.stream_position() else {
        return Ok(None);
    };
    let container = read_container_from_source(source)?;
    source.seek(SeekFrom::Start(position))?;
    Ok(container)
}

fn read_container_from_source(source: &mut BoxedSource) -> io::Result<Option<ContainerFormat>> {
    const PREFIX_LEN: usize = 12;

    let Some(origin) = source.stream_position().ok() else {
        return Ok(None);
    };
    if source.seek(SeekFrom::Start(origin)).is_err() {
        return Ok(None);
    }

    let mut prefix = [0; PREFIX_LEN];
    let Some(mut read) = read_container_prefix(source, &mut prefix) else {
        return Ok(None);
    };
    while prefix[..read].starts_with(b"ID3") {
        let Some(skip) = id3v2_tag_len(&prefix[..read]) else {
            return Ok(None);
        };
        let Some(read_len) = u64::try_from(read).ok() else {
            return Ok(None);
        };
        let Some(offset) = source
            .stream_position()
            .ok()
            .and_then(|pos| pos.checked_sub(read_len))
            .and_then(|pos| pos.checked_add(skip))
        else {
            return Ok(None);
        };
        if source.seek(SeekFrom::Start(offset)).is_err() {
            return Ok(None);
        }
        let Some(next) = read_container_prefix(source, &mut prefix) else {
            return Ok(None);
        };
        read = next;
    }
    source.seek(SeekFrom::Start(origin))?;
    Ok(sniff_container_from_prefix(&prefix[..read], source))
}

fn read_container_prefix(source: &mut BoxedSource, prefix: &mut [u8]) -> Option<usize> {
    let mut read = 0;
    while read < prefix.len() {
        let len = source.read(&mut prefix[read..]).ok()?;
        if len == 0 {
            break;
        }
        read += len;
    }
    Some(read)
}

fn sniff_container_from_prefix(prefix: &[u8], source: &mut BoxedSource) -> Option<ContainerFormat> {
    if is_mp4_prefix(prefix) {
        return sniff_mp4_fragmented(&mut **source).map(|fragmented| {
            if fragmented {
                ContainerFormat::Fmp4
            } else {
                ContainerFormat::Mp4
            }
        });
    }
    MediaInfo::try_from(prefix)
        .ok()
        .and_then(|info| info.container)
}

fn is_mp4_prefix(prefix: &[u8]) -> bool {
    prefix
        .get(4..8)
        .is_some_and(|kind| kind == b"ftyp" || kind == b"styp")
}

/// Probe codec from hints.
///
/// Priority:
/// 1. Direct codec hint
/// 2. Extension mapping
/// 3. Container format hint (can suggest likely codec)
pub(super) fn probe_codec(hint: &ProbeHint) -> DecodeResult<AudioCodec> {
    hint.codec
        .or_else(|| {
            hint.extension
                .as_ref()
                .and_then(|ext| AudioCodec::parse_extension(ext))
        })
        .or_else(|| hint.container.and_then(codec_from_container))
        .ok_or(DecodeError::ProbeFailed)
}

/// Infer likely codec from container format.
pub(super) const fn codec_from_container(container: ContainerFormat) -> Option<AudioCodec> {
    match container {
        ContainerFormat::MpegAudio => Some(AudioCodec::Mp3),
        ContainerFormat::Adts | ContainerFormat::MpegTs => Some(AudioCodec::AacLc),
        ContainerFormat::Flac => Some(AudioCodec::Flac),
        ContainerFormat::Ape => Some(AudioCodec::Ape),
        ContainerFormat::Aiff => Some(AudioCodec::Pcm),
        ContainerFormat::Wav
        | ContainerFormat::Mkv
        | ContainerFormat::Mp4
        | ContainerFormat::Fmp4
        | ContainerFormat::Ogg
        | ContainerFormat::Caf => None,
    }
}

#[cfg(any(
    apple_backend,
    android_backend,
    feature = "symphonia",
    all(test, feature = "android", feature = "symphonia")
))]
pub(super) const fn audio_specific_config(header: [u8; 7]) -> DecodeResult<[u8; 2]> {
    let sync = u16::from_be_bytes([header[0], header[1]]);
    let frequency = (header[2] >> 2) & 0x0f;
    if sync & 0xfff6 != 0xfff0 || frequency >= 13 {
        return Err(DecodeError::InvalidData {
            detail: "invalid ADTS configuration header",
        });
    }
    let object_type = (header[2] >> 6) + 1;
    let channels = ((header[2] & 1) << 2) | (header[3] >> 6);
    Ok([
        (object_type << 3) | (frequency >> 1),
        (frequency << 7) | (channels << 3),
    ])
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::io::{self, Cursor, Seek, SeekFrom};

    use kithara_test_fixtures::unit_fixtures::{aac_init, aac_segment};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{mp4::codec_from_mp4_fourcc, traits::BoxedSource};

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
            0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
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
            0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
        ]);
        let mut body = chunk(*b"fmt ", &fmt);
        body.extend_from_slice(&chunk(*b"data", &[]));
        riff_wave(&body)
    }

    const FUZZ_WAV_FMT_OVERFLOW: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x24, 0x10, 0x00, 0x00, 0x57, 0x41, 0x56, 0x45, 0x66, 0x6d, 0x74,
        0x20, 0x10, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0xdb, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58,
        0x01, 0x00, 0x02, 0x00, 0x10, 0x00, 0x64, 0x61, 0x74, 0x61, 0xf0, 0xff, 0xff, 0xff,
    ];

    const FUZZ_WAV_FMT_OVERFLOW_BC697B0B: &[u8] = include_bytes!(
        "../../tests/decode/fixtures/crash-bc697b0bc1b9fafc81729c958dc27804330b4963"
    );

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
            0x01, 0x00, 0x01, 0x80, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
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
            0x01, 0x00, 0x01, 0x80, 0x44, 0xac, 0x00, 0x00, 0x88, 0x58, 0x01, 0x00, 0x02, 0x00,
            0x10, 0x00,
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
}
