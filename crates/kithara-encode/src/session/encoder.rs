use std::mem::size_of;

use crate::{EncodeConfig, EncodeError, EncodeResult, EncodedAccessUnit, config::SessionProfile};

/// Frame-accurate timing and codec padding for one continuous encoding session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bon::Builder)]
#[non_exhaustive]
pub struct CodecTiming {
    /// Exact PCM frames admitted to the encoder.
    #[builder(default)]
    pub input_frames: u64,
    /// Total encoded frames emitted by the encoder (including delay and padding).
    #[builder(default)]
    pub encoded_frames: u64,
    /// Leading encoder and decoder priming delay in sample frames.
    #[builder(default)]
    pub encoder_delay_frames: u32,
    /// Trailing zero-padding frames appended to complete the final coded frame.
    #[builder(default)]
    pub trailing_padding_frames: u32,
    /// Effective encoded bit rate in bits per second, when applicable.
    pub bit_rate: Option<u64>,
}

impl CodecTiming {
    /// Map an audible input frame onto the decoded timeline.
    #[must_use]
    pub fn audible_frame_to_decoded(&self, input_frame: u64) -> Option<u64> {
        input_frame.checked_add(u64::from(self.encoder_delay_frames))
    }

    /// Map a decoded frame back onto the audible timeline.
    #[must_use]
    pub fn decoded_frame_to_audible(&self, decoded_frame: u64) -> u64 {
        decoded_frame.saturating_sub(u64::from(self.encoder_delay_frames))
    }

    /// Audible frames remaining after delay and trailing padding are removed.
    #[must_use]
    pub fn total_audible_frames(&self) -> u64 {
        self.encoded_frames.saturating_sub(
            u64::from(self.encoder_delay_frames)
                .saturating_add(u64::from(self.trailing_padding_frames)),
        )
    }
}

/// Final access units and codec timing produced when an encoder session finishes.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncoderFinish {
    /// Remaining encoded access units flushed at end-of-stream.
    pub units: Vec<EncodedAccessUnit>,
    /// Final input/encoded frame counts and codec priming/padding.
    pub timing: CodecTiming,
}

/// Continuous encoder from interleaved `f32` PCM to access units.
#[derive(Debug)]
pub struct EncoderSession {
    inner: EncoderInner,
}

#[derive(Debug)]
enum EncoderInner {
    Pcm(PcmEncoder),
    #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
    Mp3(crate::ffmpeg::mp3::FfmpegMp3Encoder),
}

#[derive(derive_more::Debug)]
struct PcmEncoder {
    #[debug("{:?}", self.pending_samples.len())]
    pending_samples: Vec<f32>,
    packet_frames: u32,
    config: EncodeConfig,
    next_frame: u64,
    packet_samples: usize,
    input_frames: u64,
}

impl EncoderSession {
    /// Open the encoder selected by `config`.
    ///
    /// Portable sessions provide PCM float32. Native FFmpeg builds also provide
    /// continuous MP3.
    ///
    /// # Errors
    ///
    /// Returns a typed unsupported-codec error or rejects invalid audio and
    /// packet sizes.
    pub fn new(config: &EncodeConfig) -> EncodeResult<Self> {
        match config.validate_session()? {
            SessionProfile::PcmWav => Ok(Self {
                inner: EncoderInner::Pcm(PcmEncoder::new(config)?),
            }),
            SessionProfile::Mp3 { bit_rate } => {
                #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
                {
                    Ok(Self {
                        inner: EncoderInner::Mp3(crate::ffmpeg::mp3::FfmpegMp3Encoder::new(
                            config.sample_rate,
                            config.channels,
                            bit_rate,
                        )?),
                    })
                }
                #[cfg(not(all(not(target_arch = "wasm32"), feature = "ffmpeg")))]
                {
                    let _ = bit_rate;
                    Err(EncodeError::UnsupportedCodec(
                        kithara_stream::AudioCodec::Mp3,
                    ))
                }
            }
        }
    }

    /// Encode complete interleaved frames and return completed access units.
    ///
    /// # Errors
    ///
    /// Returns invalid input when `samples` ends in a partial frame.
    pub fn push(&mut self, samples: &[f32]) -> EncodeResult<Vec<EncodedAccessUnit>> {
        match &mut self.inner {
            EncoderInner::Pcm(pcm) => pcm.push(samples),
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => mp3.push(samples),
        }
    }

    /// Finish the stream and return its final access units.
    ///
    /// # Errors
    ///
    /// Returns invalid input if the final frame count cannot be represented by
    /// the access-unit duration, or a backend error while flushing the encoder.
    pub fn finish(self) -> EncodeResult<Vec<EncodedAccessUnit>> {
        self.finish_with_timing().map(|done| done.units)
    }

    /// Finish the stream and return final access units with codec timing.
    ///
    /// # Errors
    ///
    /// Returns invalid input if the final frame count cannot be represented by
    /// the access-unit duration, or a backend error while flushing the encoder.
    pub fn finish_with_timing(self) -> EncodeResult<EncoderFinish> {
        match self.inner {
            EncoderInner::Pcm(pcm) => pcm.finish_with_timing(),
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => {
                let (units, timing) = mp3.finish()?;
                Ok(EncoderFinish { units, timing })
            }
        }
    }

    /// PCM frames admitted to the encoder, including any pending frames.
    #[must_use]
    pub fn input_frames(&self) -> u64 {
        match &self.inner {
            EncoderInner::Pcm(pcm) => pcm.input_frames,
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => mp3.input_frames,
        }
    }

    /// Leading encoder priming delay in sample frames.
    #[must_use]
    pub fn encoder_delay_frames(&self) -> u32 {
        match &self.inner {
            EncoderInner::Pcm(_) => 0,
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => mp3.encoder_delay_frames,
        }
    }

    /// Effective encoded bit rate in bits per second, when applicable.
    #[must_use]
    pub fn bit_rate(&self) -> Option<u64> {
        match &self.inner {
            EncoderInner::Pcm(_) => None,
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => Some(mp3.bit_rate),
        }
    }

    /// PCM frames currently held until a complete coded packet can be emitted.
    #[must_use]
    pub fn pending_pcm_frames(&self) -> usize {
        match &self.inner {
            EncoderInner::Pcm(pcm) => pcm.pending_samples.len() / usize::from(pcm.config.channels),
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => mp3.pending_pcm_frames(),
        }
    }

    /// Maximum PCM frames this encoder may hold before emitting a packet.
    #[must_use]
    pub fn max_pending_pcm_frames(&self) -> usize {
        match &self.inner {
            EncoderInner::Pcm(pcm) => pcm.config.packet_frames,
            #[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
            EncoderInner::Mp3(mp3) => mp3.frame_size,
        }
    }
}

impl PcmEncoder {
    fn new(config: &EncodeConfig) -> EncodeResult<Self> {
        let channels = usize::from(config.channels);
        let packet_frames = u32::try_from(config.packet_frames).map_err(|_| {
            EncodeError::InvalidInput("packet_frames does not fit into u32".to_owned())
        })?;
        let packet_samples = config
            .packet_frames
            .checked_mul(channels)
            .and_then(|samples| samples.checked_mul(size_of::<f32>()).map(|_| samples))
            .ok_or_else(|| EncodeError::InvalidInput("PCM packet size overflow".to_owned()))?;

        Ok(Self {
            config: config.clone(),
            next_frame: 0,
            packet_frames,
            packet_samples,
            pending_samples: Vec::with_capacity(packet_samples),
            input_frames: 0,
        })
    }

    fn finish_with_timing(self) -> EncodeResult<EncoderFinish> {
        let units = if self.pending_samples.is_empty() {
            Vec::new()
        } else {
            let frames = self.pending_samples.len() / usize::from(self.config.channels);
            let duration = u32::try_from(frames).map_err(|_| {
                EncodeError::InvalidInput(
                    "final PCM packet duration does not fit into u32".to_owned(),
                )
            })?;
            vec![Self::unit(&self.pending_samples, self.next_frame, duration)]
        };

        Ok(EncoderFinish {
            units,
            timing: CodecTiming {
                input_frames: self.input_frames,
                encoded_frames: self.input_frames,
                encoder_delay_frames: 0,
                trailing_padding_frames: 0,
                bit_rate: None,
            },
        })
    }

    fn push(&mut self, samples: &[f32]) -> EncodeResult<Vec<EncodedAccessUnit>> {
        let channels = usize::from(self.config.channels);
        if !samples.len().is_multiple_of(channels) {
            return Err(EncodeError::InvalidInput(format!(
                "interleaved sample count {} is not a multiple of {} channels",
                samples.len(),
                channels
            )));
        }
        let incoming_frames = u64::try_from(samples.len() / channels)
            .map_err(|_| EncodeError::InvalidInput("PCM input frame count overflow".to_owned()))?;
        let next_input_frames =
            self.input_frames
                .checked_add(incoming_frames)
                .ok_or_else(|| {
                    EncodeError::InvalidInput("PCM input frame count overflow".to_owned())
                })?;
        let total_samples = self
            .pending_samples
            .len()
            .checked_add(samples.len())
            .ok_or_else(|| EncodeError::InvalidInput("PCM input size overflow".to_owned()))?;
        let ready_packets = total_samples / self.packet_samples;
        let ready_frames = u64::try_from(ready_packets)
            .ok()
            .and_then(|packets| packets.checked_mul(u64::from(self.packet_frames)))
            .ok_or_else(|| EncodeError::InvalidInput("PCM frame count overflow".to_owned()))?;
        let end_frame = self
            .next_frame
            .checked_add(ready_frames)
            .ok_or_else(|| EncodeError::InvalidInput("PCM stream timestamp overflow".to_owned()))?;
        let mut units: Vec<EncodedAccessUnit> = Vec::with_capacity(ready_packets);
        let mut packet_index = 0_usize;
        let mut emit = |packet: &[f32]| -> EncodeResult<()> {
            let offset = u64::try_from(packet_index)
                .ok()
                .and_then(|index| index.checked_mul(u64::from(self.packet_frames)))
                .ok_or_else(|| {
                    EncodeError::InvalidInput("PCM packet offset overflow".to_owned())
                })?;
            let pts = self.next_frame.checked_add(offset).ok_or_else(|| {
                EncodeError::InvalidInput("PCM packet timestamp overflow".to_owned())
            })?;
            units.push(Self::unit(packet, pts, self.packet_frames));
            packet_index += 1;
            Ok(())
        };

        let mut remaining = samples;
        if !self.pending_samples.is_empty() {
            let needed = self.packet_samples - self.pending_samples.len();
            let take = needed.min(remaining.len());
            self.pending_samples.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.pending_samples.len() == self.packet_samples {
                emit(&self.pending_samples)?;
                self.pending_samples.clear();
            }
        }

        let ready_samples = remaining.len() / self.packet_samples * self.packet_samples;
        for packet in remaining[..ready_samples].chunks_exact(self.packet_samples) {
            emit(packet)?;
        }
        self.pending_samples
            .extend_from_slice(&remaining[ready_samples..]);
        self.next_frame = end_frame;
        self.input_frames = next_input_frames;
        Ok(units)
    }

    fn unit(samples: &[f32], pts: u64, duration: u32) -> EncodedAccessUnit {
        let bytes = Vec::from_iter(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        EncodedAccessUnit {
            bytes,
            is_sync: true,
            duration,
            dts: pts,
            pts,
        }
    }
}
