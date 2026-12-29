use std::{any::TypeId, marker::PhantomData};

use kithara_bufpool::PooledVec;
use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, FrameCount, I24, Sample, SampleDomain, SampleRepr, U24};
use kithara_stream::AudioCodec;
#[cfg(feature = "opus")]
use symphonia_core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia_core::{
    audio::GenericAudioBufferRef,
    codecs::audio::{AudioCodecId, AudioCodecParameters, AudioDecoder},
};

use crate::{
    CodecPriming, DecodeError, DecodeResult,
    codec::{DecodedPacket, FrameCodec},
    demuxer::{Frame, PacketMetadata},
    symphonia::{layout, track},
};

/// Conversion permission for one decoder epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Exact,
    WidenFloat,
}

/// Native decoder precision and selected delivery format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmFormat {
    pub codec: AudioCodecId,
    /// Unknown for lossy sources and absent lossless declarations.
    pub significant_bits: Option<u16>,
    pub native_domain: SampleDomain,
    pub native_bits: u16,
    pub output_bits: u16,
}

pub(crate) struct TypedDecoder<T: SampleRepr> {
    pub(crate) format: PcmFormat,
    output: PhantomData<fn() -> T>,
    codec: super::SymphoniaCodec,
}

const fn native_format(decoded: &GenericAudioBufferRef<'_>) -> (TypeId, SampleDomain, u16) {
    const fn format<T: SampleRepr>() -> (TypeId, SampleDomain, u16) {
        (TypeId::of::<T>(), T::DOMAIN, T::BIT_DEPTH)
    }

    match decoded {
        GenericAudioBufferRef::U8(_) => format::<u8>(),
        GenericAudioBufferRef::U16(_) => format::<u16>(),
        GenericAudioBufferRef::U24(_) => format::<U24>(),
        GenericAudioBufferRef::U32(_) => format::<u32>(),
        GenericAudioBufferRef::S8(_) => format::<i8>(),
        GenericAudioBufferRef::S16(_) => format::<i16>(),
        GenericAudioBufferRef::S24(_) => format::<I24>(),
        GenericAudioBufferRef::S32(_) => format::<i32>(),
        GenericAudioBufferRef::F32(_) => format::<f32>(),
        GenericAudioBufferRef::F64(_) => format::<f64>(),
    }
}

impl<T: SampleRepr> TypedDecoder<T> {
    pub(crate) fn new(
        params: &AudioCodecParameters,
        admission: Admission,
        declared: Option<crate::gapless::DeclaredGapless>,
    ) -> DecodeResult<Self> {
        let decoder = Self::open(params)?;
        let params = decoder.codec_params();
        let decoded = decoder.last_decoded();
        let (native, native_domain, native_bits) = native_format(&decoded);
        let widening = admission == Admission::WidenFloat
            && (native_domain, native_bits) == (SampleDomain::Float, 32)
            && TypeId::of::<T>() == TypeId::of::<f64>();
        if native != TypeId::of::<T>() && !widening {
            return Err(DecodeError::InvalidData {
                detail: "decoder cannot supply the requested PCM representation",
            });
        }
        let codec = params.codec;
        let origin = track::map_codec_id(codec);
        let precision = match track::pcm_bytes_per_sample(codec) {
            Some(width) if width * 8 == native_bits => params
                .bits_per_coded_sample
                .or(params.bits_per_sample)
                .or_else(|| Some(u32::from(native_bits))),
            None if matches!(origin, AudioCodec::Flac | AudioCodec::Alac) => params.bits_per_sample,
            _ => None,
        };
        let significant_bits = match precision {
            Some(bits) if bits > 0 && bits <= u32::from(native_bits) => Some(u16::try_from(bits)?),
            None => None,
            Some(_) => {
                return Err(DecodeError::InvalidData {
                    detail: "invalid decoded PCM precision",
                });
            }
        };
        Ok(Self {
            format: PcmFormat {
                codec,
                significant_bits,
                native_domain,
                native_bits,
                output_bits: T::BIT_DEPTH,
            },
            output: PhantomData,
            codec: super::SymphoniaCodec::from_decoder(decoder, Some(origin), declared)?,
        })
    }

    fn copy(
        &self,
        block: super::core::Block,
        out: &mut PooledVec<Sample<T>, 8>,
    ) -> DecodeResult<DecodedPacket> {
        let decoded = self.codec.decoder.last_decoded();
        let frames = u32::try_from(block.range.len())?;
        if frames == 0 {
            out.clear();
        } else {
            let order = block.order.ok_or(DecodeError::InvalidChannelLayout {
                detail: "decoded PCM has no channel order",
            })?;
            let widen = self.format.native_bits != T::BIT_DEPTH;
            layout::copy_typed(&decoded, &order, out, widen, block.range)?;
        }
        Ok(DecodedPacket::new(frames, block.metadata))
    }

    #[cfg(feature = "opus")]
    fn open(params: &AudioCodecParameters) -> DecodeResult<Box<dyn AudioDecoder>> {
        if params.codec == CODEC_ID_OPUS && TypeId::of::<T>() == TypeId::of::<i16>() {
            return Ok(Box::new(
                super::opus::OpusDecoder::integer(params).map_err(DecodeError::backend)?,
            ));
        }
        super::SymphoniaCodec::make_native_decoder(params)
    }

    #[cfg(not(feature = "opus"))]
    fn open(params: &AudioCodecParameters) -> DecodeResult<Box<dyn AudioDecoder>> {
        super::SymphoniaCodec::make_native_decoder(params)
    }
}

impl<T: SampleRepr> FrameCodec<PooledVec<Sample<T>, 8>> for TypedDecoder<T> {
    fn decode_frame(
        &mut self,
        frame: Frame<'_>,
        metadata: PacketMetadata,
        out: &mut PooledVec<Sample<T>, 8>,
    ) -> DecodeResult<DecodedPacket> {
        if let Some(width) = track::pcm_bytes_per_sample(self.format.codec)
            && !frame
                .data
                .len()
                .is_multiple_of(usize::from(width) * usize::from(self.spec().channels()))
        {
            return Err(DecodeError::InvalidData {
                detail: "partial PCM frame",
            });
        }
        let block = self.codec.submit(frame, metadata, true)?;
        self.copy(block, out)
    }

    fn prepare_output(&self, out: &mut PooledVec<Sample<T>, 8>) -> DecodeResult<()> {
        out.clear();
        if let Some(frames) = self.codec.decoder.codec_params().max_frames_per_packet {
            let count = FrameCount::new(usize::try_from(frames)?);
            out.try_reserve(self.spec().sample_count(count)?.get())?;
        }
        Ok(())
    }

    fn take_output(&mut self, out: &mut PooledVec<Sample<T>, 8>) -> DecodeResult<DecodedPacket> {
        let block = self.codec.buffered()?;
        self.copy(block, out)
    }

    delegate::delegate! {
        to self.codec {
            fn decoded_codec(&self) -> Option<AudioCodec>;
            fn decoded_pts(&self) -> Option<Duration>;
            fn decoder_algo_delay(&self, codec: AudioCodec) -> u64;
            fn flush(&mut self) -> DecodeResult<()>;
            fn has_output(&self) -> bool;
            fn needs_eof_drain(&self, rate: u32) -> bool;
            fn priming(&self, codec: AudioCodec) -> CodecPriming;
            fn spec(&self) -> AudioSpec;
            fn track_info(&self) -> crate::DecoderTrackInfo;
        }
    }
}

#[cfg(any(test, feature = "mock"))]
mod mock_fixture {
    use kithara_signal::{AudioChunkInfo, Chunk};
    use symphonia_core::{
        audio::{ChannelLabel::Positioned, Channels, Position},
        codecs::audio::{AudioCodecParameters, well_known::CODEC_ID_PCM_S32LE},
    };

    use super::{Admission, TypedDecoder};
    use crate::{
        DecodeResult,
        codec::FrameCodec,
        demuxer::{Frame, PacketMetadata},
        mock::{Key, typed_pools},
    };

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
}

#[cfg(any(test, feature = "mock"))]
pub use mock_fixture::reversed_stereo;

#[cfg(test)]
#[path = "typed_tests.rs"]
mod tests;
