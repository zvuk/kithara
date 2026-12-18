use std::io::Seek;

use kithara_bufpool::HasPool;
use kithara_resampler::ResamplerBackend;
use kithara_stream::ReaderControl;
use symphonia_core::{
    formats::FormatOptions,
    io::{MediaSourceStream, MediaSourceStreamOptions},
};

use super::source::TransportAudio;
use crate::{
    DecodeError, DecodeResult, Decoder, DecoderConfig,
    codec::FrameCodec,
    demuxer::{Demuxer, TrackInfo},
    symphonia::{SymphoniaDemuxer, adapter::ReadSeekAdapter},
    traits::BoxedSource,
};

pub(in crate::factory) fn build_transport_decoder<C>(
    mut source: BoxedSource,
    mut config: DecoderConfig<
        impl ResamplerBackend,
        impl HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    >,
    open_codec: impl FnOnce(&TrackInfo) -> DecodeResult<C>,
) -> DecodeResult<Box<dyn Decoder>>
where
    C: FrameCodec + 'static,
{
    let start_time = crate::symphonia::adts::source_start(
        config.byte_map.as_deref(),
        source.stream_position()?,
    )?;
    let control = config
        .reader_control
        .clone()
        .unwrap_or_else(|| ReaderControl::new(None));
    control.require_blocking();
    let source = ReadSeekAdapter::new(source, config.byte_len_handle.clone(), false)?
        .with_control(control.clone());
    let byte_length = source.byte_len_handle();
    let byte_position = source.byte_pos_handle();
    let mut transport = TransportAudio::new(source, config.byte_map.clone());
    let configuration = transport.configuration()?;
    let reader = crate::symphonia::adts::AdtsFraming::open(
        MediaSourceStream::new(Box::new(transport), MediaSourceStreamOptions::default()),
        start_time,
        FormatOptions::default(),
    )
    .map_err(DecodeError::backend)?;
    let demuxer = SymphoniaDemuxer::from_reader_with_layout(
        Box::new(reader),
        Some(byte_position),
        config.byte_map.take(),
        None,
        control,
    )?;
    let mut track = demuxer.track_info().clone();
    track.extra_data = configuration.to_vec();
    let codec = open_codec(&track)?;
    config.byte_len_handle = Some(byte_length);
    super::super::build::finish(demuxer, codec, config)
}
