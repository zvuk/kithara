use std::{any::TypeId, marker::PhantomData};

use kithara_bufpool::PooledVec;
use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, I24, Sample, SampleDomain, SampleRepr, U24};
use kithara_stream::AudioCodec;
use symphonia_core::{
    audio::GenericAudioBufferRef,
    codecs::audio::{AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions},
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
    pub native_domain: SampleDomain,
    pub native_bits: u16,
    /// Unknown for lossy sources and absent lossless declarations.
    pub significant_bits: Option<u16>,
    pub output_bits: u16,
}

pub(crate) struct TypedDecoder<T: SampleRepr> {
    codec: super::SymphoniaCodec,
    pub(crate) format: PcmFormat,
    output: PhantomData<fn() -> T>,
}

fn native_format(decoded: &GenericAudioBufferRef<'_>) -> (TypeId, SampleDomain, u16) {
    use GenericAudioBufferRef as Buffer;

    fn format<T: SampleRepr>() -> (TypeId, SampleDomain, u16) {
        (TypeId::of::<T>(), T::DOMAIN, T::BIT_DEPTH)
    }

    match decoded {
        Buffer::U8(_) => format::<u8>(),
        Buffer::U16(_) => format::<u16>(),
        Buffer::U24(_) => format::<U24>(),
        Buffer::U32(_) => format::<u32>(),
        Buffer::S8(_) => format::<i8>(),
        Buffer::S16(_) => format::<i16>(),
        Buffer::S24(_) => format::<I24>(),
        Buffer::S32(_) => format::<i32>(),
        Buffer::F32(_) => format::<f32>(),
        Buffer::F64(_) => format::<f64>(),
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
                .or(Some(u32::from(native_bits))),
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
            codec: super::SymphoniaCodec::from_decoder(decoder, Some(origin), declared)?,
            format: PcmFormat {
                codec,
                native_domain,
                native_bits,
                significant_bits,
                output_bits: T::BIT_DEPTH,
            },
            output: PhantomData,
        })
    }

    fn open(params: &AudioCodecParameters) -> DecodeResult<Box<dyn AudioDecoder>> {
        #[cfg(feature = "opus")]
        if params.codec == symphonia_core::codecs::audio::well_known::CODEC_ID_OPUS
            && TypeId::of::<T>() == TypeId::of::<i16>()
        {
            return Ok(Box::new(
                super::opus::OpusDecoder::integer(params).map_err(DecodeError::backend)?,
            ));
        }
        super::registry::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(DecodeError::backend)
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
            let count = kithara_signal::FrameCount::new(usize::try_from(frames)?);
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

#[cfg(test)]
#[path = "typed_tests.rs"]
mod tests;
