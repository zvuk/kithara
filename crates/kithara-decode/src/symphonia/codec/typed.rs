use std::{any::TypeId, marker::PhantomData};

use kithara_bufpool::PooledVec;
use kithara_signal::{AudioChunkInfo, AudioSpec, Chunk, I24, Sample, SampleDomain, SampleRepr, U24};
use kithara_stream::AudioCodec;
use symphonia_core::{
    audio::GenericAudioBufferRef,
    codecs::audio::{AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions},
    packet::PacketRef,
    units::{Duration, Timestamp},
};

use crate::{
    DecodeError, DecodeResult,
    codec::{DecodedPacket, FrameCodec},
    demuxer::{Frame, PacketMetadata},
    symphonia::{layout, track},
    types::checked_audio_spec,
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
    pub significant_bits: u16,
    pub output_bits: u16,
}

/// One packet with the precision of its decoder output.
pub struct DecodedPcm<T: SampleRepr> {
    pub chunk: Chunk<T>,
    pub format: PcmFormat,
}

/// A prepared packet decoder. The caller owns demuxing and the source timeline.
pub struct TypedDecoder<T: SampleRepr> {
    decoder: Box<dyn AudioDecoder>,
    spec: AudioSpec,
    format: PcmFormat,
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
    /// Bind one output representation before decoding.
    /// # Errors
    /// Rejects unsupported codecs, invalid precision and unauthorized conversion.
    pub fn new(params: &AudioCodecParameters, admission: Admission) -> DecodeResult<Self> {
        let decoder = Self::open(params)?;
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
        let precision = if track::pcm_bytes_per_sample(params.codec).is_some() {
            params.bits_per_coded_sample.or(params.bits_per_sample)
        } else {
            params.bits_per_sample
        };
        let significant_bits = match precision {
            Some(bits) if bits > 0 && bits <= u32::from(native_bits) => u16::try_from(bits)?,
            None => native_bits,
            Some(_) => {
                return Err(DecodeError::InvalidData {
                    detail: "invalid decoded PCM precision",
                });
            }
        };
        let spec = checked_audio_spec(
            layout::output_order(decoded.spec().channels())?.layout,
            decoded.spec().rate(),
            "typed.codec",
        )?;
        Ok(Self {
            decoder,
            spec,
            format: PcmFormat {
                codec: params.codec,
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

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }

    #[must_use]
    pub const fn format(&self) -> PcmFormat {
        self.format
    }

    /// Reset codec state after a seek.
    /// # Errors
    /// Returns the codec reset error.
    pub fn reset(&mut self) -> DecodeResult<()> {
        self.flush()
    }

    /// Decode one access unit against its expected output interval.
    /// # Errors
    /// Rejects a format change, invalid timeline, or pool exhaustion.
    pub fn decode(
        &mut self,
        data: &[u8],
        meta: AudioChunkInfo,
        mut samples: PooledVec<Sample<T>, 8>,
    ) -> DecodeResult<DecodedPcm<T>> {
        if meta.spec != self.spec || meta.end_timestamp < meta.timestamp {
            return Err(DecodeError::InvalidData {
                detail: "packet does not match the prepared PCM interval",
            });
        }
        if let Some(width) = track::pcm_bytes_per_sample(self.format.codec) {
            let frame_bytes = usize::from(width) * usize::from(self.spec.channels());
            if !data.len().is_multiple_of(frame_bytes)
                || data.len() / frame_bytes != usize::try_from(meta.frames)?
            {
                return Err(DecodeError::InvalidData {
                    detail: "PCM packet does not contain the declared complete frames",
                });
            }
        }
        let packet = self.decode_frame(
            Frame {
                data,
                packet_desc: &[],
                pts: meta.timestamp,
                duration: meta.end_timestamp - meta.timestamp,
            },
            PacketMetadata {
                segment_index: meta.segment_index,
                variant_index: meta.variant_index,
                source_bytes: meta.source_bytes,
            },
            &mut samples,
        )?;
        if packet.frames != meta.frames {
            return Err(DecodeError::InvalidData {
                detail: "decoded frame count differs from the packet interval",
            });
        }
        Ok(DecodedPcm {
            chunk: Chunk::new(meta, samples)?,
            format: self.format,
        })
    }
}

impl<T: SampleRepr> FrameCodec<PooledVec<Sample<T>, 8>> for TypedDecoder<T> {
    fn decode_frame(
        &mut self,
        frame: Frame<'_>,
        metadata: PacketMetadata,
        out: &mut PooledVec<Sample<T>, 8>,
    ) -> DecodeResult<DecodedPacket> {
        let packet = PacketRef::new(0, Timestamp::ZERO, Duration::new(0), frame.data);
        let decoded = self
            .decoder
            .decode_ref(&packet)
            .map_err(DecodeError::backend)?;
        let order = layout::output_order(decoded.spec().channels())?;
        if decoded.spec().rate() != self.spec.sample_rate.get()
            || (self.format.native_bits != self.format.output_bits
                && !matches!(&decoded, GenericAudioBufferRef::F32(_)))
            || order.layout != self.spec.layout
        {
            return Err(DecodeError::InvalidData {
                detail: "decoded format requires a new PCM epoch",
            });
        }
        layout::copy_typed(
            &decoded,
            &order,
            out,
            self.format.native_bits != self.format.output_bits,
        )?;
        Ok(DecodedPacket::new(u32::try_from(decoded.frames())?, metadata))
    }

    fn decoded_codec(&self) -> Option<AudioCodec> {
        Some(track::map_codec_id(self.format.codec))
    }

    fn flush(&mut self) -> DecodeResult<()> {
        self.decoder.reset();
        Ok(())
    }

    fn spec(&self) -> AudioSpec {
        self.spec
    }
}

#[cfg(test)]
#[path = "typed_tests.rs"]
mod tests;
