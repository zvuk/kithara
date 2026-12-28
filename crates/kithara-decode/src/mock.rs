use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
#[cfg(feature = "symphonia")]
use kithara_signal::{AudioChunkInfo, Chunk};
use kithara_signal::{I24, Sample, U24};
#[cfg(feature = "symphonia")]
use symphonia_core::{
    audio::{ChannelLabel::Positioned, Channels, Position},
    codecs::audio::{AudioCodecParameters, well_known::CODEC_ID_PCM_S32LE},
};

pub use crate::traits::DecoderMock;
#[cfg(feature = "symphonia")]
use crate::{
    Admission, DecodeResult,
    codec::FrameCodec,
    demuxer::{Frame, PacketMetadata},
    symphonia::TypedDecoder,
};

pub type Key<T> = VecKey<Sample<T>, 8>;

macro_rules! typed_pools {
    ($($slot:ident: $ty:ty),+) => {
        #[derive(Pool)]
        pub struct TypedPools {
            bytes: PoolSlot<u8>,
            $($slot: PoolSlot<Key<$ty>>),+
        }

        #[must_use]
        pub fn typed_pools() -> PoolRegion<TypedPools> {
            let config = PoolConfig::builder().max_buffers(64).build();
            TypedPools::builder(OverallBudget(8 * 1024 * 1024))
                .bytes(config)$(.$slot(config))+
                .build().expect("typed pools")
        }
    };
}

typed_pools!(f32: f32, f64: f64, i8: i8, i16: i16, i24: I24, i32: i32,
    i64: i64, u8: u8, u16: u16, u24: U24, u32: u32, u64: u64);

#[cfg(feature = "symphonia")]
/// # Errors
/// Returns a decode or geometry error for the supplied right-first packet.
pub fn reversed_stereo(mut meta: AudioChunkInfo, codes: [i32; 6]) -> DecodeResult<Chunk<i32>> {
    let mut params = AudioCodecParameters::new();
    params
        .for_codec(CODEC_ID_PCM_S32LE)
        .with_sample_rate(meta.spec.sample_rate.get())
        .with_channels(Channels::Custom(Box::new([
            Positioned(Position::FRONT_RIGHT),
            Positioned(Position::FRONT_LEFT),
        ])));
    let mut codec = TypedDecoder::<i32>::new(&params, Admission::Exact, None)?;
    let mut samples = typed_pools().get::<Key<i32>>();
    let frame = Frame {
        data: &codes.map(i32::to_le_bytes).concat(),
        packet_desc: &[],
        pts: meta.timestamp,
        duration: meta.end_timestamp - meta.timestamp,
    };
    codec.decode_frame(frame, PacketMetadata::default(), &mut samples)?;
    meta.spec = codec.spec();
    Ok(Chunk::new(meta, samples)?)
}
