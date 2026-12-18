use std::{
    io::{Read, Seek, SeekFrom},
    num::NonZeroU16,
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_mpa::MpaReader;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::ContainerFormat;
use symphonia::{
    core::{
        formats::{FormatOptions, FormatReader, probe::Hint, well_known::FORMAT_ID_WAVE},
        io::MediaSourceStream,
    },
    default::formats::{AiffReader, FlacReader, IsoMp4Reader, OggReader, WavReader},
};

use super::super::{
    SymphoniaConfig,
    adapter::ReadSeekAdapter,
    codec::{get_probe, get_probe_without_wave},
    error::from_symphonia,
};
use crate::error::{DecodeError, DecodeResult};

pub(crate) struct ReaderBootstrap {
    pub(crate) metadata: crate::TrackMetadata,
    pub(crate) byte_len_handle: Arc<AtomicU64>,
    pub(crate) byte_pos_handle: Arc<AtomicU64>,
    pub(crate) format_reader: Box<dyn FormatReader>,
    pub(crate) wav_block_align: Option<NonZeroU16>,
}

/// Create a format reader directly from a known container format.
///
/// Seek is disabled while a streaming-friendly reader is built, because its
/// headers are at the start. `IsoMp4Reader` (fMP4) and `WavReader` would
/// otherwise probe the tail and stall an HLS source. Seek is re-enabled
/// unconditionally once the reader is built, so later decode and seek work.
/// MPEG audio, MP4, and Ogg still require seek during construction: MPEG
/// estimates duration from the source length and bitrate with no Xing/VBRI
/// header, Ogg reads the terminal granule to establish the track duration, and
/// MP4 must seek to the `moov` atom at the tail. That seek is safe because
/// standard-MP4 consumers pass a fully materialised source.
pub(crate) fn new_direct<R, S: HasPool<u8>>(
    source: R,
    config: &SymphoniaConfig,
    container: ContainerFormat,
    format_opts: FormatOptions,
    pools: &PoolRegion<S>,
) -> DecodeResult<ReaderBootstrap>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let seek_enabled = matches!(
        container,
        ContainerFormat::MpegAudio | ContainerFormat::Mp4 | ContainerFormat::Ogg
    );
    let mut source: crate::traits::BoxedSource = Box::new(source);
    let metadata = crate::metadata::extract(&mut *source, pools)?;
    let origin = source.stream_position()?;
    let audio_start = crate::probe::skip_id3_tags(&mut source, origin)?;
    let start_time = if container == ContainerFormat::Adts {
        crate::symphonia::adts::source_start(config.byte_map.as_deref(), audio_start)?
    } else {
        Duration::ZERO
    };
    let wav_block_align = if container == ContainerFormat::Wav {
        Some(crate::probe::sniff_wav_format(&mut source)?.1)
    } else {
        None
    };
    source.seek(SeekFrom::Start(audio_start))?;
    let mut adapter = ReadSeekAdapter::new(
        source,
        config.byte_len_handle.as_ref().map(Arc::clone),
        seek_enabled,
    )?;
    if let Some(control) = &config.reader_control {
        control.require_blocking();
        adapter = adapter.with_control(control.clone());
    }
    if container == ContainerFormat::Ogg {
        adapter.resolve_byte_len()?;
    }

    let byte_len_handle = adapter.byte_len_handle();
    let seek_enabled_handle = adapter.seek_enabled_handle();
    let byte_pos_handle = adapter.byte_pos_handle();

    let mss = MediaSourceStream::from(adapter);

    tracing::debug!(?container, "Creating format reader directly (no probe)");
    let segment_source = config.byte_map.clone().map(|map| (map, audio_start));
    let format_reader =
        create_reader_for_container(mss, container, format_opts, start_time, segment_source)?;

    seek_enabled_handle.store(true, Ordering::Release);
    tracing::debug!("Re-enabled seek after decoder initialization");

    Ok(ReaderBootstrap {
        metadata,
        byte_len_handle,
        byte_pos_handle,
        format_reader,
        wav_block_align,
    })
}

/// Create a format reader via Symphonia's probe mechanism.
///
/// When `seek_enabled` is false, seek is disabled during probe to avoid
/// readers seeking to end to validate file size (e.g. WAV over HLS after
/// an ABR switch). Seek is re-enabled after probe succeeds.
pub(crate) fn probe_with_seek<R, S: HasPool<u8>>(
    source: R,
    config: &SymphoniaConfig,
    format_opts: FormatOptions,
    seek_enabled: bool,
    pools: &PoolRegion<S>,
) -> DecodeResult<ReaderBootstrap>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let mut source: crate::traits::BoxedSource = Box::new(source);
    let metadata = crate::metadata::extract(&mut *source, pools)?;
    let wav_block_align =
        if crate::probe::sniff_container_from_source(&mut source)? == Some(ContainerFormat::Wav) {
            Some(crate::probe::sniff_wav_format(&mut source)?.1)
        } else {
            None
        };
    let mut adapter = ReadSeekAdapter::new(
        source,
        config.byte_len_handle.as_ref().map(Arc::clone),
        seek_enabled,
    )?;
    if let Some(control) = &config.reader_control {
        control.require_blocking();
        adapter = adapter.with_control(control.clone());
    }

    let byte_len_handle = adapter.byte_len_handle();
    let seek_enabled_handle = adapter.seek_enabled_handle();
    let byte_pos_handle = adapter.byte_pos_handle();

    let mss = MediaSourceStream::from(adapter);

    let mut probe_hint = Hint::new();
    if let Some(ref ext) = config.hint {
        probe_hint.with_extension(ext);
    }

    let meta_opts = crate::metadata::options();

    tracing::debug!(hint = ?config.hint, seek_enabled, "Probing format");
    let format_reader = if wav_block_align.is_none() {
        get_probe_without_wave()
    } else {
        get_probe()
    }
    .probe(&probe_hint, mss, format_opts, meta_opts)
    .map_err(from_symphonia)?;
    let wav_block_align = match (format_reader.format_info().format, wav_block_align) {
        (FORMAT_ID_WAVE, Some(align)) => Some(align),
        (FORMAT_ID_WAVE, None) => {
            return Err(DecodeError::InvalidData {
                detail: "selected WAV reader has no header block alignment",
            });
        }
        (_, _) => None,
    };

    if !seek_enabled {
        seek_enabled_handle.store(true, Ordering::Release);
        tracing::debug!("Re-enabled seek after probe");
    }

    Ok(ReaderBootstrap {
        metadata,
        byte_len_handle,
        byte_pos_handle,
        format_reader,
        wav_block_align,
    })
}

/// Create a format reader directly for a known container format.
fn create_reader_for_container(
    mss: MediaSourceStream<'static>,
    container: ContainerFormat,
    format_opts: FormatOptions,
    start_time: Duration,
    segment_source: Option<(Arc<dyn kithara_stream::ByteMap>, u64)>,
) -> DecodeResult<Box<dyn FormatReader>> {
    match container {
        ContainerFormat::Mp4 => {
            let mut hint = Hint::new();
            hint.with_extension("mp4");
            let meta_opts = crate::metadata::options();
            let format_reader = get_probe_without_wave()
                .probe(&hint, mss, format_opts, meta_opts)
                .map_err(DecodeError::backend)?;
            Ok(format_reader)
        }
        ContainerFormat::Fmp4 => {
            let reader = IsoMp4Reader::try_new(mss, format_opts).map_err(DecodeError::backend)?;
            Ok(Box::new(reader))
        }
        ContainerFormat::MpegAudio => {
            let reader = MpaReader::try_new(mss, format_opts).map_err(DecodeError::backend)?;
            Ok(Box::new(reader))
        }
        ContainerFormat::Adts => {
            let reader = crate::symphonia::adts::AdtsFraming::open(mss, start_time, format_opts)
                .map_err(DecodeError::backend)?
                .with_source(segment_source);
            Ok(Box::new(reader))
        }
        ContainerFormat::Flac => {
            let reader = FlacReader::try_new(mss, format_opts).map_err(DecodeError::backend)?;
            Ok(Box::new(reader))
        }
        ContainerFormat::Wav => {
            let reader = WavReader::try_new(mss, format_opts).map_err(DecodeError::backend)?;
            Ok(Box::new(reader))
        }
        ContainerFormat::Aiff => {
            let reader = AiffReader::try_new(mss, format_opts).map_err(DecodeError::backend)?;
            Ok(Box::new(reader))
        }
        ContainerFormat::Ogg => {
            let reader = OggReader::try_new(mss, format_opts).map_err(DecodeError::backend)?;
            Ok(Box::new(reader))
        }
        ContainerFormat::MpegTs | ContainerFormat::Ape => {
            Err(DecodeError::UnsupportedContainer { container })
        }
        ContainerFormat::Caf => {
            tracing::warn!("CAF container - falling back to probe");
            Err(DecodeError::UnsupportedContainer { container })
        }
        ContainerFormat::Mkv => {
            tracing::warn!("MKV container - falling back to probe");
            Err(DecodeError::UnsupportedContainer { container })
        }
    }
}
