use std::{
    io::{Read, Seek, SeekFrom},
    num::NonZeroU16,
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_mpa::MpaReader;
use kithara_platform::sync::Arc;
use kithara_stream::ContainerFormat;
use symphonia::{
    core::{
        formats::{FormatOptions, FormatReader, probe::Hint, well_known::FORMAT_ID_WAVE},
        io::MediaSourceStream,
        meta::MetadataOptions,
    },
    default::formats::{AiffReader, FlacReader, IsoMp4Reader, OggReader, WavReader},
};

use super::super::{SymphoniaConfig, adapter::ReadSeekAdapter, codec::get_probe};
use crate::error::{DecodeError, DecodeResult};

pub(crate) struct ReaderBootstrap {
    pub(crate) byte_len_handle: Arc<AtomicU64>,
    pub(crate) byte_pos_handle: Arc<AtomicU64>,
    pub(crate) format_reader: Box<dyn FormatReader>,
    pub(crate) wav_block_align: Option<NonZeroU16>,
}

/// Create a format reader directly from a known container format.
///
/// Seek is disabled during reader construction for streaming-friendly
/// formats (all headers at the start) so readers that otherwise probe
/// the tail of the stream — `IsoMp4Reader` for fMP4, `WavReader` —
/// don't stall an HLS source. Seek is re-enabled unconditionally once
/// the reader is built so subsequent decode/seek operations work.
///
/// MPEG audio, MP4 and Ogg require seek during construction: MPEG estimates
/// duration from the source length and bitrate when no Xing/VBRI header exists.
/// Ogg reads the terminal
/// granule position to establish the track duration. MP4's `moov` atom lives at the tail of
/// the file, so the reader must seek to it during construction. This is
/// safe because standard-MP4 consumers pass a fully materialised source.
pub(crate) fn new_direct<R>(
    source: R,
    config: &SymphoniaConfig,
    container: ContainerFormat,
    format_opts: FormatOptions,
) -> DecodeResult<ReaderBootstrap>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let seek_enabled = matches!(
        container,
        ContainerFormat::MpegAudio | ContainerFormat::Mp4 | ContainerFormat::Ogg
    );
    let mut source: crate::traits::BoxedSource = Box::new(source);
    let origin = source.stream_position()?;
    let audio_start = crate::factory::skip_id3_tags(&mut source, origin)?;
    let start_time = if container == ContainerFormat::Adts {
        crate::factory::adts_source_start(config.byte_map.as_deref(), audio_start)?
    } else {
        kithara_platform::time::Duration::ZERO
    };
    let wav_block_align = if container == ContainerFormat::Wav {
        Some(crate::factory::sniff_wav_format(&mut source)?.1)
    } else {
        None
    };
    source.seek(SeekFrom::Start(audio_start))?;
    let mut adapter = ReadSeekAdapter::new(
        source,
        config.byte_len_handle.as_ref().map(Arc::clone),
        seek_enabled,
    );
    if let Some(control) = &config.reader_control {
        control.require_blocking();
        adapter = adapter.with_control(control.clone());
    }

    let byte_len_handle = adapter.byte_len_handle();
    let seek_enabled_handle = adapter.seek_enabled_handle();
    let byte_pos_handle = adapter.byte_pos_handle();

    let mss = MediaSourceStream::from(adapter);

    tracing::debug!(?container, "Creating format reader directly (no probe)");
    let format_reader = create_reader_for_container(mss, container, format_opts, start_time)?;

    seek_enabled_handle.store(true, Ordering::Release);
    tracing::debug!("Re-enabled seek after decoder initialization");

    Ok(ReaderBootstrap {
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
pub(crate) fn probe_with_seek<R>(
    source: R,
    config: &SymphoniaConfig,
    format_opts: FormatOptions,
    seek_enabled: bool,
) -> DecodeResult<ReaderBootstrap>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let mut source: crate::traits::BoxedSource = Box::new(source);
    let wav_block_align =
        if crate::factory::sniff_container_from_source(&mut source) == Some(ContainerFormat::Wav) {
            Some(crate::factory::sniff_wav_format(&mut source)?.1)
        } else {
            None
        };
    let mut adapter = ReadSeekAdapter::new(
        source,
        config.byte_len_handle.as_ref().map(Arc::clone),
        seek_enabled,
    );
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

    let meta_opts = MetadataOptions::default();

    tracing::debug!(hint = ?config.hint, seek_enabled, "Probing format");
    let format_reader = get_probe()
        .probe(&probe_hint, mss, format_opts, meta_opts)
        .map_err(DecodeError::backend)?;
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
    start_time: kithara_platform::time::Duration,
) -> DecodeResult<Box<dyn FormatReader>> {
    match container {
        ContainerFormat::Mp4 => {
            let mut hint = Hint::new();
            hint.with_extension("mp4");
            let meta_opts = MetadataOptions::default();
            let format_reader = get_probe()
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
            let reader = crate::factory::AdtsFraming::open(mss, start_time, format_opts)
                .map_err(DecodeError::backend)?;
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

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor};

    use kithara_test_fixtures::assets::signal_aac_saw_1s;
    use kithara_test_utils::kithara;

    use super::*;

    struct RetainedInput {
        bytes: Cursor<Vec<u8>>,
        start: u64,
    }

    impl Read for RetainedInput {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.bytes.position() < self.start {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "retired prefix read",
                ));
            }
            self.bytes.read(out)
        }
    }

    impl Seek for RetainedInput {
        fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
            let position = self.bytes.seek(target)?;
            if position < self.start {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "retired prefix seek",
                ));
            }
            Ok(position)
        }
    }

    #[kithara::test(native)]
    #[case::zero(0)]
    #[case::retained(17)]
    fn direct_symphonia_adts_preserves_origin_and_skips_id3_payload(#[case] origin: u64) {
        let asset = signal_aac_saw_1s();
        let bytes = asset.bytes();
        let length = (usize::from(bytes[3] & 3) << 11)
            | (usize::from(bytes[4]) << 3)
            | usize::from(bytes[5] >> 5);
        let frame = &bytes[..length];
        let size = u32::try_from(length).expect("frame length");
        let mut encoded = vec![0xaa; usize::try_from(origin).expect("origin")];
        encoded.extend_from_slice(frame);
        encoded.extend_from_slice(&[
            b'I',
            b'D',
            b'3',
            3,
            0,
            0,
            ((size >> 21) & 127) as u8,
            ((size >> 14) & 127) as u8,
            ((size >> 7) & 127) as u8,
            (size & 127) as u8,
        ]);
        encoded.extend_from_slice(frame);
        encoded.extend_from_slice(frame);
        let mut bytes = Cursor::new(encoded);
        bytes.set_position(origin);
        let mut opened = new_direct(
            RetainedInput {
                bytes,
                start: origin,
            },
            &SymphoniaConfig::default(),
            ContainerFormat::Adts,
            FormatOptions::default(),
        )
        .expect("retained ADTS reader");
        assert!(opened.byte_pos_handle.load(Ordering::Acquire) >= origin);
        for _ in 0..2 {
            assert!(
                opened
                    .format_reader
                    .next_packet()
                    .expect("audio access unit")
                    .is_some()
            );
        }
        assert!(
            opened
                .format_reader
                .next_packet()
                .expect("natural end")
                .is_none(),
            "AAC-looking bytes inside ID3 are not an audio access unit"
        );
    }
}
