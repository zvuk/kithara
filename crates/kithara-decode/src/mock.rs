use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_signal::{I24, Sample, U24};

pub use crate::traits::DecoderMock;

pub type Key<T> = VecKey<Sample<T>, 8>;

#[derive(Pool)]
pub struct TypedPools {
    bytes: PoolSlot<u8>,
    f32: PoolSlot<Key<f32>>,
    f64: PoolSlot<Key<f64>>,
    i8: PoolSlot<Key<i8>>,
    i16: PoolSlot<Key<i16>>,
    i24: PoolSlot<Key<I24>>,
    i32: PoolSlot<Key<i32>>,
    i64: PoolSlot<Key<i64>>,
    u8: PoolSlot<Key<u8>>,
    u16: PoolSlot<Key<u16>>,
    u24: PoolSlot<Key<U24>>,
    u32: PoolSlot<Key<u32>>,
    u64: PoolSlot<Key<u64>>,
}

/// # Panics
/// Panics if the fixture pool configuration is invalid.
#[must_use]
pub fn typed_pools() -> PoolRegion<TypedPools> {
    let config = PoolConfig::builder().max_buffers(64).build();
    TypedPools::builder(OverallBudget(8 * 1024 * 1024))
        .bytes(config)
        .f32(config)
        .f64(config)
        .i8(config)
        .i16(config)
        .i24(config)
        .i32(config)
        .i64(config)
        .u8(config)
        .u16(config)
        .u24(config)
        .u32(config)
        .u64(config)
        .build()
        .expect("typed pools")
}

#[cfg(feature = "symphonia")]
pub use symphonia_core::{
    audio::{ChannelLabel, Channels, Position},
    codecs::audio::{AudioCodecParameters, well_known},
};

/// Decode one PCM packet in canonical channel order.
/// # Errors
/// Returns a decoder or packet geometry error.
#[cfg(feature = "symphonia")]
pub fn pcm_chunk<T: kithara_signal::SampleRepr>(
    params: &AudioCodecParameters,
    data: &[u8],
    meta: kithara_signal::AudioChunkInfo,
    mut samples: kithara_bufpool::PooledVec<Sample<T>, 8>,
) -> crate::DecodeResult<kithara_signal::Chunk<T>> {
    use crate::{
        codec::FrameCodec,
        demuxer::{Frame, PacketMetadata},
        symphonia::TypedDecoder,
    };

    let mut decoder = TypedDecoder::<T>::new(params, crate::Admission::Exact)?;
    if decoder.spec() != meta.spec {
        return Err(crate::DecodeError::InvalidData {
            detail: "PCM packet differs from the declared format",
        });
    }
    let frame = Frame {
        data,
        pts: meta.timestamp,
        duration: meta.end_timestamp.saturating_sub(meta.timestamp),
        packet_desc: &[],
    };
    decoder.decode_frame(frame, PacketMetadata::default(), &mut samples)?;
    Ok(kithara_signal::Chunk::new(meta, samples)?)
}
