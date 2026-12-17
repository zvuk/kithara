use std::{
    io::{Seek, SeekFrom},
    sync::atomic::AtomicU64,
};

use kithara_bufpool::HasPool;
use kithara_mpa::MpaReader;
use kithara_platform::sync::Arc;
use kithara_resampler::ResamplerBackend;
use kithara_stream::{AudioCodec, ContainerFormat};
use symphonia_core::{
    formats::FormatOptions,
    io::{MediaSourceStream, ReadBytes},
};

use super::{
    build::finish,
    probe::{skip_id3_tags, wav_data_range},
};
use crate::{
    DecodeError, DecodeResult, Decoder, DecoderConfig,
    gapless::scoped_probe,
    symphonia::{SymphoniaDemuxer, adapter::ReadSeekAdapter},
    traits::BoxedSource,
};

/// MPEG audio through the demuxer that rolls a packet read back when it meets bytes still in
/// flight, so a stalled read resumes at the same packet and a seek reads only from where it lands.
pub(super) fn build_mpeg_decoder<C>(
    mut source: BoxedSource,
    container: Option<ContainerFormat>,
    mut config: DecoderConfig<
        impl ResamplerBackend,
        impl HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    >,
    open_codec: impl FnOnce(&mut SymphoniaDemuxer) -> DecodeResult<C>,
) -> DecodeResult<Box<dyn Decoder>>
where
    C: crate::codec::FrameCodec + 'static,
{
    let wav = container == Some(ContainerFormat::Wav);
    let origin = if wav { source.stream_position()? } else { 0 };
    let control = super::origin::ensure_reader_control(&mut config.reader_control);
    let (mut source, hold) = super::origin::hold_contract_origin(source, origin, &control);
    let prepared = (|| -> DecodeResult<_> {
        let metadata = crate::metadata::extract(&mut *source, &config.pools)?;
        let audio_start = skip_id3_tags(&mut source, origin)?;
        let range = if wav {
            Some(wav_data_range(&mut source)?)
        } else {
            None
        };
        let gapless = if config.gapless {
            if let Some(range) = range.as_ref() {
                source.seek(SeekFrom::Start(range.start))?;
                crate::gapless::probe_at_cursor(
                    &mut *source,
                    AudioCodec::Mp3,
                    &config.pools,
                    range.end,
                )?
            } else {
                scoped_probe(&mut *source, AudioCodec::Mp3, &config.pools)?
            }
        } else {
            None
        };
        source.seek(SeekFrom::Start(0))?;
        Ok((audio_start, range, gapless, metadata))
    })();
    let (audio_start, range, gapless, metadata) = match prepared {
        Ok(prepared) => prepared,
        Err(err) => {
            source.seek(SeekFrom::Start(origin))?;
            hold.commit();
            return Err(err);
        }
    };
    if let Some(flag) = hold.restore_flag() {
        control.track_parser_restore(flag);
    }
    control.require_blocking();
    let adapter = ReadSeekAdapter::new(source, config.byte_len_handle.take(), true)?
        .with_control(control.clone());
    let byte_len_handle = adapter.byte_len_handle();
    let byte_pos_handle = adapter.byte_pos_handle();
    let demuxer_byte_len = range.as_ref().map_or_else(
        || Arc::clone(&byte_len_handle),
        |range| Arc::new(AtomicU64::new(range.end - range.start)),
    );
    let adapter = match range {
        Some(range) => adapter.with_range(range)?,
        None => adapter,
    };
    let mut stream = MediaSourceStream::from(adapter);
    if container != Some(ContainerFormat::Wav) {
        stream
            .ignore_bytes(audio_start)
            .map_err(DecodeError::backend)?;
    }
    let reader =
        MpaReader::try_new(stream, FormatOptions::default()).map_err(DecodeError::backend)?;
    let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
        Box::new(reader),
        Some(byte_pos_handle),
        config.byte_map.take(),
        None,
        control,
    )?;
    demuxer.metadata = metadata;
    demuxer.set_byte_len_handle(Some(demuxer_byte_len));
    demuxer.set_gapless(gapless);
    let codec = open_codec(&mut demuxer)?;
    config.byte_len_handle = Some(byte_len_handle);
    let decoder = finish(demuxer, codec, config)?;
    hold.commit();
    Ok(decoder)
}
