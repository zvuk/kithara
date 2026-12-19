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
    /// File extension hint (for example, "mp3", "aac").
    pub(crate) extension: Option<String>,
}

/// Resolve `(codec, container)` from a probe hint.
pub(crate) fn resolve_codec_container(
    hint: &ProbeHint,
) -> DecodeResult<(AudioCodec, Option<ContainerFormat>)> {
    Ok((probe_codec(hint)?, hint.container))
}

pub(crate) fn probe_source_hint<S: HasPool<u8>>(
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

pub(crate) fn sniff_wav_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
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
pub(crate) fn classic_wav_layout(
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
pub(crate) fn wav_container_end(source: &mut BoxedSource) -> DecodeResult<u64> {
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
pub(crate) fn sniff_ogg_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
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
pub(crate) fn sniff_caf_codec(source: &mut BoxedSource) -> DecodeResult<AudioCodec> {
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
pub(crate) fn probe_codec(hint: &ProbeHint) -> DecodeResult<AudioCodec> {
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
pub(crate) const fn codec_from_container(container: ContainerFormat) -> Option<AudioCodec> {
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
pub(crate) const fn audio_specific_config(header: [u8; 7]) -> DecodeResult<[u8; 2]> {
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
