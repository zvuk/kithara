use kithara_bufpool::HasPool;
use kithara_resampler::ResamplerBackend;

use crate::{
    DecodeResult, Decoder, DecoderConfig,
    codec::FrameCodec,
    composed::{ComposedDecoder, DecoderRuntime},
    demuxer::Demuxer,
};

fn finish_box<B, S, D>(
    config: DecoderConfig<B, S>,
    build: impl FnOnce(DecoderRuntime<S>) -> DecodeResult<D>,
) -> DecodeResult<Box<dyn Decoder>>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    D: Decoder + 'static,
{
    let pools = config.pools;
    let runtime = DecoderRuntime {
        pools: pools.clone(),
        byte_len_handle: config.byte_len_handle,
        hooks: config.hooks,
    };
    let decoder = build(runtime)?;
    crate::resampled::wrap(Box::new(decoder), config.resampler, &pools)
}

pub(super) fn finish<D, C>(
    demuxer: D,
    codec: C,
    config: DecoderConfig<
        impl ResamplerBackend,
        impl HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    >,
) -> DecodeResult<Box<dyn Decoder>>
where
    D: Demuxer + 'static,
    C: FrameCodec + 'static,
{
    finish_box(config, |runtime| {
        Ok(ComposedDecoder::new(demuxer, codec, runtime))
    })
}

#[cfg(feature = "ape")]
pub(super) fn create_ape<B, S>(
    source: crate::traits::BoxedSource,
    config: DecoderConfig<B, S>,
) -> DecodeResult<Box<dyn Decoder>>
where
    B: ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    finish_box(config, |runtime| {
        crate::ape::ApeDecoder::open(source, runtime)
    })
}
