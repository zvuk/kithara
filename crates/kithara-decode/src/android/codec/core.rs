use std::{collections::VecDeque, num::NonZeroU32};

use kithara_android::{
    AndroidBackendError,
    media::{
        AndroidPcmEncoding, DequeueOutput, InputBuffer, OutputBuffer, OutputFormat, OwnedCodec,
        OwnedFormat, QueueInput,
        sys::{
            KEY_CHANNEL_COUNT, KEY_CSD_0, KEY_MIME, KEY_PCM_ENCODING, KEY_SAMPLE_RATE,
            MEDIA_CODEC_BUFFER_FLAG_END_OF_STREAM, MIME_AAC, MIME_ALAC, MIME_FLAC, MIME_MP3,
            MIME_RAW, PCM_ENCODING_16BIT,
        },
    },
};
use kithara_bufpool::{PooledVec, SampleBuffer};
use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, ChannelLayout, Sample};
use kithara_stream::AudioCodec;

use crate::{
    android::output_spec,
    codec::{CodecPriming, FrameCodec},
    demuxer::TrackInfo,
    error::{DecodeError, DecodeResult},
    gapless::DeclaredGapless,
    types::DecoderTrackInfo,
};

mod consts {
    pub(super) const DRAIN_DEQUEUE_TIMEOUT_US: i64 = 1_000_000;
    pub(super) const INPUT_DEQUEUE_TIMEOUT_US: i64 = 10_000;
    pub(super) const INPUT_WAIT_BUDGET_US: i64 = 1_000_000;
    pub(super) const NO_WAIT_US: i64 = 0;
    pub(super) const OUTPUT_DEQUEUE_TIMEOUT_US: i64 = 10_000;
    pub(super) const MP3_REMOVED_HEAD_FRAMES: u64 = 529;
}

#[derive(Default)]
enum DrainState {
    #[default]
    Feeding,
    Draining,
    Finished,
}

enum QueuedOutput {
    Format(OutputFormat),
    Pcm {
        bytes: Vec<u8>,
        presentation_time_us: i64,
        end_of_stream: bool,
    },
}

/// Frame-level codec wrapping Android's `AMediaCodec`.
///
/// fMP4 uses demuxer-given gapless metadata. Standalone files retain the
/// extractor's complete format when configuring `MediaCodec`, including PCM
/// encoding and codec delay/padding. Output timestamps and EOS come from the
/// codec's output queue.
pub(crate) struct AndroidCodec {
    media_time_rebase: Duration,
    pcm_encoding: AndroidPcmEncoding,
    queued_output: VecDeque<QueuedOutput>,
    spec: AudioSpec,
    input_spec: AudioSpec,
    input_codec: AudioCodec,
    track_info: DecoderTrackInfo,
    declared_gapless: Option<DeclaredGapless>,
    drain: DrainState,
    decoded_pts: Duration,
    codec: OwnedCodec,
}

impl AndroidCodec {
    /// Configure a frame codec from the demuxer's track metadata, retaining
    /// its gapless contract for the audio pipeline.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnsupportedCodec`] for codecs the
    /// `MediaCodec` codec layer does not accept; any FFI failure
    /// surfaces as [`DecodeError::Backend`] through [`DecodeError::from`].
    pub(crate) fn open_with_config(track: &TrackInfo) -> DecodeResult<Self> {
        let format = build_format(codec_mime(track.codec)?, track)?;
        Self::open_with_format(track, &format)
    }

    pub(crate) fn open_with_format(track: &TrackInfo, format: &OwnedFormat) -> DecodeResult<Self> {
        let input_mime = format.get_str(KEY_MIME).ok_or(DecodeError::InvalidData {
            detail: "track format has no input MIME",
        })?;
        if input_mime != codec_mime(track.codec)?
            && !(track.codec == AudioCodec::Flac && input_mime == MIME_RAW)
        {
            return Err(DecodeError::InvalidData {
                detail: "extractor track codec disagrees with declared media information",
            });
        }
        let codec = OwnedCodec::create_with_format(format)?;
        let output = OutputFormat::read(&codec.output_format()?)?;
        let spec = output_spec(&output, track.codec)?;
        let pcm_encoding = output.pcm_encoding;
        let media_time_rebase = if track.codec == AudioCodec::Mp3 {
            let sample_rate =
                NonZeroU32::new(track.sample_rate).ok_or(DecodeError::InvalidData {
                    detail: "MP3 source sample rate is zero",
                })?;
            AudioSpec::new(ChannelLayout::unspecified(track.channels), sample_rate)
                .duration_for(consts::MP3_REMOVED_HEAD_FRAMES)
                .map_err(DecodeError::backend)?
        } else {
            Duration::ZERO
        };

        Ok(Self {
            media_time_rebase,
            input_spec: crate::types::checked_audio_spec(
                ChannelLayout::unspecified(track.channels),
                track.sample_rate,
                "android.codec.input",
            )?,
            input_codec: track.codec,
            codec,
            spec,
            pcm_encoding,
            queued_output: VecDeque::new(),
            drain: DrainState::Feeding,
            decoded_pts: Duration::ZERO,
            declared_gapless: track.gapless,
            track_info: DecoderTrackInfo {
                gapless: track
                    .gapless
                    .map(|declaration| declaration.at(spec.sample_rate))
                    .transpose()?,
                ..DecoderTrackInfo::default()
            },
        })
    }

    /// Whether `MediaCodec` accepts this codec at the codec layer alone
    /// (that is without an extractor giving per-track metadata).
    ///
    /// Container support is decided separately by the decoder factory.
    pub(crate) fn supports(codec: AudioCodec) -> bool {
        codec_mime(codec).is_ok()
    }
}

impl AndroidCodec {
    fn decode_into(
        &mut self,
        frame: crate::demuxer::Frame<'_>,
        metadata: crate::demuxer::PacketMetadata,
        out: &mut impl AndroidOutput,
    ) -> DecodeResult<crate::codec::DecodedPacket> {
        let crate::demuxer::Frame {
            data: frame_data,
            pts,
            packet_desc: _packet_desc,
            ..
        } = frame;
        out.clear_pcm();
        if matches!(self.drain, DrainState::Finished) {
            return Ok(crate::codec::DecodedPacket::new(0, metadata));
        }
        if matches!(self.drain, DrainState::Feeding) {
            let mut buf = self.await_input_buffer(out)?;
            let dst = buf.data_mut();
            if frame_data.len() > dst.len() {
                return Err(DecodeError::InvalidData {
                    detail: "encoded packet exceeds MediaCodec input capacity",
                });
            }
            dst[..frame_data.len()].copy_from_slice(frame_data);
            let end_of_stream = frame_data.is_empty();
            self.codec.queue_input_buffer(QueueInput {
                index: buf.index,
                size: frame_data.len(),
                presentation_time_us: i64::try_from(pts.as_micros()).unwrap_or(i64::MAX),
                flags: if end_of_stream {
                    MEDIA_CODEC_BUFFER_FLAG_END_OF_STREAM
                } else {
                    0
                },
            })?;
            if end_of_stream {
                self.drain = DrainState::Draining;
            }
        }
        let timeout = if matches!(self.drain, DrainState::Draining) {
            consts::DRAIN_DEQUEUE_TIMEOUT_US
        } else {
            consts::OUTPUT_DEQUEUE_TIMEOUT_US
        };
        self.read_output(out, timeout)
            .map(|frames| crate::codec::DecodedPacket::new(frames, metadata))
    }
}

impl FrameCodec for AndroidCodec {
    fn decode_frame(
        &mut self,
        frame: crate::demuxer::Frame<'_>,
        metadata: crate::demuxer::PacketMetadata,
        out: &mut SampleBuffer,
    ) -> DecodeResult<crate::codec::DecodedPacket> {
        self.decode_into(frame, metadata, out)
    }

    fn decoded_codec(&self) -> Option<AudioCodec> {
        Some(crate::codec::decoded_profile(
            self.input_codec,
            self.input_spec,
            self.spec,
        ))
    }

    fn decoded_pts(&self) -> Option<Duration> {
        Some(self.decoded_pts)
    }

    fn decoder_algo_delay(&self, codec: AudioCodec) -> u64 {
        if codec == AudioCodec::Mp3 {
            consts::MP3_REMOVED_HEAD_FRAMES
        } else {
            0
        }
    }

    fn flush(&mut self) -> DecodeResult<()> {
        self.codec.flush()?;
        while let Some(event) = self.queued_output.pop_front() {
            if let QueuedOutput::Format(format) = event {
                self.apply_output_format(&format)?;
            }
        }
        self.drain = DrainState::Feeding;
        self.decoded_pts = Duration::ZERO;
        Ok(())
    }

    fn landing_clock(&self) -> crate::LandingClock {
        crate::LandingClock::Restarted
    }

    fn media_time_rebase(&self) -> Option<Duration> {
        Some(self.media_time_rebase)
    }

    fn needs_eof_drain(&self, _source_sample_rate: u32) -> bool {
        true
    }

    fn priming(&self, codec: AudioCodec) -> CodecPriming {
        match codec {
            AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => CodecPriming {
                packets: 2,
                ..CodecPriming::default()
            },
            _ => CodecPriming::default(),
        }
    }

    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn track_info(&self) -> DecoderTrackInfo {
        self.track_info.clone()
    }
}

impl AndroidCodec {
    fn append_bytes(
        &mut self,
        bytes: &[u8],
        presentation_time_us: i64,
        end_of_stream: bool,
        out: &mut impl AndroidOutput,
    ) -> DecodeResult<()> {
        let start = out.len();
        out.append_encoded(self.pcm_encoding, bytes)?;
        if end_of_stream {
            self.drain = DrainState::Finished;
        }
        if start == 0 && !out.is_empty() {
            self.decoded_pts = self.quantized_pts(presentation_time_us)?;
        }
        Ok(())
    }

    fn apply_output_format(&mut self, format: &OutputFormat) -> DecodeResult<()> {
        let spec = output_spec(format, self.input_codec)?;
        self.track_info.gapless = self
            .declared_gapless
            .map(|declaration| declaration.at(spec.sample_rate))
            .transpose()?;
        self.spec = spec;
        self.pcm_encoding = format.pcm_encoding;
        Ok(())
    }

    fn await_input_buffer(&mut self, out: &mut impl AndroidOutput) -> DecodeResult<InputBuffer> {
        let mut waited_us = 0;
        loop {
            if let Some(buf) = self
                .codec
                .dequeue_input_buffer(consts::INPUT_DEQUEUE_TIMEOUT_US)?
            {
                return Ok(buf);
            }
            waited_us += consts::INPUT_DEQUEUE_TIMEOUT_US;
            if waited_us >= consts::INPUT_WAIT_BUDGET_US {
                return Err(AndroidBackendError::operation(
                    "codec-input-backpressure",
                    "input packet was not consumed",
                )
                .into());
            }
            self.read_output(out, consts::NO_WAIT_US)?;
        }
    }

    fn check_drain_timeout(&self, out: &impl AndroidOutput, timeout_us: i64) -> DecodeResult<()> {
        if matches!(self.drain, DrainState::Draining)
            && timeout_us != consts::NO_WAIT_US
            && out.is_empty()
            && self.queued_output.is_empty()
        {
            return Err(AndroidBackendError::operation(
                "codec-drain",
                "timed out before end of output",
            )
            .into());
        }
        Ok(())
    }

    fn output_frames(&self, out: &impl AndroidOutput) -> DecodeResult<u32> {
        u32::try_from(out.len() / usize::from(self.spec.channels())).map_err(DecodeError::backend)
    }

    fn publish_queued(&mut self, out: &mut impl AndroidOutput) -> DecodeResult<()> {
        while let Some(event) = self.queued_output.front() {
            if matches!(event, QueuedOutput::Format(_)) && !out.is_empty() {
                break;
            }
            match self.queued_output.pop_front() {
                Some(QueuedOutput::Format(format)) => self.apply_output_format(&format)?,
                Some(QueuedOutput::Pcm {
                    bytes,
                    presentation_time_us,
                    end_of_stream,
                }) => {
                    self.append_bytes(&bytes, presentation_time_us, end_of_stream, out)?;
                }
                None => break,
            }
        }
        Ok(())
    }

    fn quantized_pts(&self, presentation_time_us: i64) -> DecodeResult<Duration> {
        let timestamp = Duration::from_micros(
            u64::try_from(presentation_time_us).map_err(DecodeError::backend)?,
        );
        let frame = self
            .spec
            .frame_at(timestamp)
            .map_err(DecodeError::backend)?;
        self.spec.duration_for(frame).map_err(DecodeError::backend)
    }

    fn read_output(&mut self, out: &mut impl AndroidOutput, timeout_us: i64) -> DecodeResult<u32> {
        self.publish_queued(out)?;
        let staged_eos = matches!(
            self.queued_output.back(),
            Some(QueuedOutput::Pcm {
                end_of_stream: true,
                ..
            })
        );
        if matches!(self.drain, DrainState::Finished) || staged_eos {
            return self.output_frames(out);
        }
        let mut timeout = timeout_us;
        loop {
            match self.codec.dequeue_output_buffer(timeout)? {
                DequeueOutput::Output(buffer) => {
                    let end_of_stream = self.take_output_buffer(&buffer, out)?;
                    if end_of_stream {
                        break;
                    }
                    timeout = consts::NO_WAIT_US;
                }
                DequeueOutput::OutputFormatChanged(format) => {
                    if out.is_empty() && self.queued_output.is_empty() {
                        self.apply_output_format(&format)?;
                    } else {
                        output_spec(&format, self.input_codec)?;
                        self.queued_output.push_back(QueuedOutput::Format(format));
                    }
                }
                DequeueOutput::TryAgainLater => {
                    self.check_drain_timeout(out, timeout)?;
                    break;
                }
            }
        }
        self.output_frames(out)
    }

    fn receive_output(
        &mut self,
        buffer: &OutputBuffer,
        out: &mut impl AndroidOutput,
    ) -> DecodeResult<()> {
        let result = if self.queued_output.is_empty() {
            self.append_bytes(
                buffer.data(),
                buffer.presentation_time_us,
                buffer.end_of_stream,
                out,
            )
        } else {
            self.queued_output.push_back(QueuedOutput::Pcm {
                bytes: buffer.data().to_vec(),
                presentation_time_us: buffer.presentation_time_us,
                end_of_stream: buffer.end_of_stream,
            });
            Ok(())
        };
        self.codec.release_output_buffer(buffer.index)?;
        result
    }

    fn take_output_buffer(
        &mut self,
        buffer: &OutputBuffer,
        out: &mut impl AndroidOutput,
    ) -> DecodeResult<bool> {
        let end_of_stream = buffer.end_of_stream;
        self.receive_output(buffer, out)?;
        Ok(end_of_stream)
    }
}

fn codec_mime(codec: AudioCodec) -> DecodeResult<&'static std::ffi::CStr> {
    match codec {
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => Ok(MIME_AAC),
        AudioCodec::Flac => Ok(MIME_FLAC),
        AudioCodec::Pcm => Ok(MIME_RAW),
        AudioCodec::Mp3 => Ok(MIME_MP3),
        AudioCodec::Alac => Ok(MIME_ALAC),
        codec => Err(DecodeError::UnsupportedCodec { codec }),
    }
}

fn build_format(
    mime: &std::ffi::CStr,
    track: &TrackInfo,
) -> Result<OwnedFormat, AndroidBackendError> {
    let mut format = OwnedFormat::new()?;
    format.set_str(KEY_MIME, mime);

    let sample_rate = i32::try_from(track.sample_rate).map_err(|_| {
        AndroidBackendError::operation(
            "media-format-sample-rate",
            format!("rate={} out of range", track.sample_rate),
        )
    })?;
    let channels = i32::from(track.channels);
    format.set_i32(KEY_SAMPLE_RATE, sample_rate);
    format.set_i32(KEY_CHANNEL_COUNT, channels);
    format.set_i32(KEY_PCM_ENCODING, PCM_ENCODING_16BIT);

    if !track.extra_data.is_empty() {
        let flac_config;
        let config = if track.codec == AudioCodec::Flac {
            let streaminfo: &[u8; 34] = track.extra_data.as_slice().try_into().map_err(|_| {
                AndroidBackendError::operation("flac-config", "expected a 34-byte STREAMINFO")
            })?;
            flac_config = [b"fLaC\x80\x00\x00\x22".as_slice(), streaminfo].concat();
            flac_config.as_slice()
        } else {
            track.extra_data.as_slice()
        };
        format.set_buffer(KEY_CSD_0, config);
    }

    Ok(format)
}

/// MediaCodec access units with exact signed PCM16 delivery.
pub struct AndroidPcm16Decoder(AndroidCodec);

impl AndroidPcm16Decoder {
    /// Configure MediaCodec for one source epoch.
    /// # Errors
    /// Rejects unsupported codecs or non-PCM16 output.
    pub fn new(codec: AudioCodec, input: AudioSpec, extra_data: Vec<u8>) -> DecodeResult<Self> {
        let inner = AndroidCodec::open_with_config(&TrackInfo {
            codec,
            packet_tick: Duration::ZERO,
            duration: None,
            gapless: None,
            extra_data,
            channels: input.channels(),
            sample_rate: input.sample_rate.get(),
        })?;
        if inner.pcm_encoding != AndroidPcmEncoding::Pcm16 {
            return Err(DecodeError::InvalidData {
                detail: "MediaCodec cannot prepare PCM16",
            });
        }
        Ok(Self(inner))
    }

    /// Submit one packet. Empty input drains the codec.
    /// # Errors
    /// Returns device, encoding, framing or pool failures.
    pub fn decode(
        &mut self,
        data: &[u8],
        pts: Duration,
        out: &mut PooledVec<Sample<i16>, 8>,
    ) -> DecodeResult<u32> {
        let result = self.0.decode_into(
            crate::demuxer::Frame {
                data,
                packet_desc: &[],
                pts,
                duration: Duration::ZERO,
            },
            crate::demuxer::PacketMetadata::default(),
            out,
        );
        match result {
            Ok(packet) if out.len().is_multiple_of(usize::from(self.0.spec.channels())) => {
                Ok(packet.frames)
            }
            Ok(_) => {
                out.clear();
                Err(DecodeError::InvalidData {
                    detail: "incomplete MediaCodec PCM16 frame",
                })
            }
            Err(error) => {
                out.clear();
                Err(error)
            }
        }
    }

    #[must_use]
    pub fn spec(&self) -> AudioSpec {
        self.0.spec()
    }

    #[must_use]
    pub fn decoded_pts(&self) -> Duration {
        self.0.decoded_pts
    }

    #[must_use]
    pub fn codec(&self) -> AudioCodec {
        self.0.input_codec
    }

    #[must_use]
    pub fn finished(&self) -> bool {
        matches!(self.0.drain, DrainState::Finished)
    }

    /// Discard pending output after a seek.
    /// # Errors
    /// Returns a MediaCodec flush or format failure.
    pub fn reset(&mut self) -> DecodeResult<()> {
        self.0.flush()
    }
}

trait AndroidOutput: crate::codec::FrameBuffer + std::ops::Deref<Target = [Self::Code]> {
    type Code;

    fn append_encoded(&mut self, encoding: AndroidPcmEncoding, bytes: &[u8]) -> DecodeResult<()>;
}

impl AndroidOutput for SampleBuffer {
    type Code = f32;

    fn append_encoded(&mut self, encoding: AndroidPcmEncoding, bytes: &[u8]) -> DecodeResult<()> {
        match encoding {
            AndroidPcmEncoding::Pcm16 => append_pcm16(bytes, self),
            AndroidPcmEncoding::Float => append_pcm_float(bytes, self),
        }
    }
}

impl AndroidOutput for PooledVec<Sample<i16>, 8> {
    type Code = Sample<i16>;

    fn append_encoded(&mut self, encoding: AndroidPcmEncoding, bytes: &[u8]) -> DecodeResult<()> {
        if !matches!(encoding, AndroidPcmEncoding::Pcm16) {
            return Err(DecodeError::InvalidData {
                detail: "MediaCodec did not deliver native PCM16",
            });
        }
        let chunks = pcm16_chunks(bytes)?;
        self.try_reserve(chunks.len())?;
        for &pair in chunks {
            self.try_push(Sample::new(i16::from_le_bytes(pair)).map_err(DecodeError::backend)?)?;
        }
        Ok(())
    }
}

fn pcm16_chunks(bytes: &[u8]) -> DecodeResult<&[[u8; 2]]> {
    let (chunks, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(DecodeError::InvalidData {
            detail: "PCM16 input has an odd byte count",
        });
    }
    Ok(chunks)
}

fn append_pcm16(bytes: &[u8], out: &mut SampleBuffer) -> DecodeResult<()> {
    let start = out.len();
    let end = start + bytes.len() / 2;
    out.ensure_len(end)?;
    kithara_dsp::pcm16le_to_f32(bytes, &mut out[start..end]);
    out.truncate(end);
    Ok(())
}

fn append_pcm_float(bytes: &[u8], out: &mut SampleBuffer) -> DecodeResult<()> {
    let start = out.len();
    let end = start + bytes.len() / 4;
    out.ensure_len(end)?;
    for (dst, chunk) in out[start..end].iter_mut().zip(bytes.as_chunks::<4>().0) {
        *dst = f32::from_le_bytes(*chunk);
    }
    out.truncate(end);
    Ok(())
}

#[cfg(test)]
#[path = "pcm16_tests.rs"]
mod pcm16_tests;

#[cfg(test)]
#[path = "layout_tests.rs"]
mod channel_layout_tests;

#[cfg(test)]
mod tests {
    use kithara_test_fixtures::{
        assets::{he_aac_implicit_declared, he_aac_implicit_undeclared},
        unit_fixtures::{aac_init, aac_segment},
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        demuxer::{Frame, PacketMetadata},
        fmp4::parsing::{parse_init, parse_segment_frames},
        test_pools::pools,
    };

    #[kithara::test(platform = android)]
    fn channel_layout_backpressure_keeps_the_old_pcm_format() {
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            extra_data: vec![0x11, 0x90],
            duration: None,
            gapless: None,
        };
        let mut codec = AndroidCodec::open_with_config(&track).unwrap();
        let old = codec.spec();
        let pool = pools();
        let mut output = pool.get::<f32>();
        append_pcm16(&[0, 32, 0, 64], &mut output).unwrap();
        codec
            .queued_output
            .push_back(QueuedOutput::Format(OutputFormat {
                pcm_encoding: AndroidPcmEncoding::Pcm16,
                channels: 2,
                sample_rate: 48_000,
                channel_mask: kithara_android::OutputChannelMask::try_from((Some(0x1800), 2))
                    .unwrap(),
            }));
        assert_eq!(
            codec.read_output(&mut output, consts::NO_WAIT_US).unwrap(),
            1
        );
        assert_eq!(codec.spec(), old);
        assert!(!codec.queued_output.is_empty());
        assert_eq!(output.as_ref(), &[0.25, 0.5]);
    }

    #[kithara::test(platform = android)]
    fn channel_layout_staged_output_preserves_formats_timestamps_and_eos() {
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: AudioCodec::AacLc,
            sample_rate: 48_000,
            channels: 2,
            extra_data: vec![0x11, 0x90],
            duration: None,
            gapless: None,
        };
        let mut codec = AndroidCodec::open_with_config(&track).unwrap();
        let region = pools();
        let mut out = region.get::<f32>();
        let old = codec.spec();
        append_pcm16(&[0, 32, 0, 64], &mut out).unwrap();
        for (mask, encoding, bytes, pts, eos) in [
            (
                0x1800,
                AndroidPcmEncoding::Pcm16,
                vec![0, 32, 0, 64],
                1_000_000,
                false,
            ),
            (
                0xc,
                AndroidPcmEncoding::Float,
                [0.75f32.to_le_bytes(), 1.0f32.to_le_bytes()].concat(),
                2_000_000,
                true,
            ),
        ] {
            codec
                .queued_output
                .push_back(QueuedOutput::Format(OutputFormat {
                    pcm_encoding: encoding,
                    channels: 2,
                    sample_rate: 48_000,
                    channel_mask: kithara_android::OutputChannelMask::try_from((Some(mask), 2))
                        .unwrap(),
                }));
            codec.queued_output.push_back(QueuedOutput::Pcm {
                bytes,
                presentation_time_us: pts,
                end_of_stream: eos,
            });
        }
        assert_eq!(codec.read_output(&mut out, 0).unwrap(), 1);
        assert_eq!(codec.spec(), old);
        assert_eq!(out.as_ref(), &[0.25, 0.5]);
        assert!(!matches!(codec.drain, DrainState::Finished));
        out.clear();
        assert_eq!(codec.read_output(&mut out, 0).unwrap(), 1);
        assert_eq!(
            codec.spec().layout.speakers(),
            Some(kithara_signal::Speakers::SIDE_LEFT | kithara_signal::Speakers::SIDE_RIGHT)
        );
        assert_eq!(codec.decoded_pts(), Some(Duration::from_secs(1)));
        assert_eq!(out.as_ref(), &[0.25, 0.5]);
        assert!(!matches!(codec.drain, DrainState::Finished));
        out.clear();
        assert_eq!(codec.read_output(&mut out, 0).unwrap(), 1);
        assert_eq!(codec.spec().layout, ChannelLayout::STEREO);
        assert_eq!(codec.decoded_pts(), Some(Duration::from_secs(2)));
        assert_eq!(out.as_ref(), &[0.75, 1.0]);
        assert!(matches!(codec.drain, DrainState::Finished));
        assert!(codec.queued_output.is_empty());
    }

    #[kithara::test(native, platform = android)]
    fn channel_layout_await_input_drains_across_format_change(
        aac_init: Vec<u8>,
        aac_segment: Vec<u8>,
    ) {
        let region = pools();
        let init = parse_init(&aac_init, &region).unwrap();
        let packets = parse_segment_frames(&init, &aac_segment).unwrap();
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: init.codec,
            sample_rate: init.sample_rate,
            channels: init.channels,
            extra_data: init.config.as_ref().to_vec(),
            duration: None,
            gapless: init.gapless,
        };
        let mut codec = AndroidCodec::open_with_config(&track).unwrap();
        let old = codec.spec();
        let mut full = false;
        let mut queued_ticks = 0;
        for (index, packet) in packets.iter().cycle().take(256).enumerate() {
            let Some(mut input) = codec.codec.dequeue_input_buffer(100_000).unwrap() else {
                full = true;
                break;
            };
            input.data_mut()[..packet.size]
                .copy_from_slice(&aac_segment[packet.offset..packet.offset + packet.size]);
            codec
                .codec
                .queue_input_buffer(QueueInput {
                    index: input.index,
                    size: packet.size,
                    presentation_time_us: i64::try_from(index * 20_000).unwrap(),
                    flags: 0,
                })
                .unwrap();
            queued_ticks += u64::from(packet.duration);
        }
        assert!(
            full,
            "native input pool must block until output is released"
        );
        let mut output = region.get::<f32>();
        append_pcm16(&[0, 32, 0, 64], &mut output).unwrap();
        let input = codec
            .await_input_buffer(&mut output)
            .expect("format barrier must not retain native output buffers");
        assert_eq!(codec.spec(), old);
        assert_eq!(output.as_ref(), &[0.25, 0.5]);
        assert!(matches!(
            codec.queued_output.front(),
            Some(QueuedOutput::Format(_))
        ));
        assert!(
            codec
                .queued_output
                .iter()
                .any(|event| matches!(event, QueuedOutput::Pcm { .. }))
        );
        codec
            .codec
            .queue_input_buffer(QueueInput {
                index: input.index,
                size: 0,
                presentation_time_us: 0,
                flags: MEDIA_CODEC_BUFFER_FLAG_END_OF_STREAM,
            })
            .unwrap();
        codec.drain = DrainState::Draining;
        let mut frames = 0;
        for _ in 0..257 {
            output.clear();
            frames += codec
                .read_output(&mut output, consts::DRAIN_DEQUEUE_TIMEOUT_US)
                .unwrap();
            if matches!(codec.drain, DrainState::Finished) {
                break;
            }
        }
        assert_eq!(
            u64::from(frames),
            codec.spec().frame_at(init.time_at(queued_ticks)).unwrap()
        );
        assert!(codec.queued_output.is_empty());
        assert!(matches!(codec.drain, DrainState::Finished));
    }

    #[kithara::test(native, platform = android)]
    fn aac_lc_eos_emits_the_complete_packet_span(aac_init: Vec<u8>, aac_segment: Vec<u8>) {
        let region = pools();
        let init = parse_init(&aac_init, &region).expect("AAC-LC init");
        assert_eq!(init.codec, AudioCodec::AacLc);
        let packets = parse_segment_frames(&init, &aac_segment).expect("AAC-LC packets");
        assert!(!packets.is_empty());
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: init.codec,
            sample_rate: init.sample_rate,
            channels: init.channels,
            extra_data: init.config.as_ref().to_vec(),
            duration: None,
            gapless: init.gapless,
        };
        let mut codec = AndroidCodec::open_with_config(&track).expect("MediaCodec open");
        let mut output = region.get::<f32>();
        let mut frames = 0;
        for packet in &packets {
            let frame = Frame {
                data: &aac_segment[packet.offset..packet.offset + packet.size],
                pts: init.time_at(packet.decode_time),
                duration: init.time_at(u64::from(packet.duration)),
                packet_desc: &[],
            };
            frames += u64::from(
                codec
                    .decode_frame(frame, PacketMetadata::default(), &mut output)
                    .expect("decode AAC-LC input")
                    .frames,
            );
        }
        let span = init.time_at(
            packets
                .iter()
                .map(|packet| u64::from(packet.duration))
                .sum(),
        );
        let expected = codec.spec().frame_at(span).expect("AAC-LC packet span");
        assert!(frames <= expected, "PCM cannot exceed the packet span");
        for _ in 0..packets.len() + 1 {
            let eos = Frame {
                data: &[],
                pts: Duration::ZERO,
                duration: Duration::ZERO,
                packet_desc: &[],
            };
            frames += u64::from(
                codec
                    .decode_frame(eos, PacketMetadata::default(), &mut output)
                    .expect("drain AAC-LC output")
                    .frames,
            );
            if matches!(codec.drain, DrainState::Finished) {
                break;
            }
        }
        assert!(matches!(codec.drain, DrainState::Finished), "native EOS");
        assert_eq!(frames, expected, "EOS must deliver every AAC-LC packet");
    }

    #[kithara::test(platform = android)]
    #[case::declared(true)]
    #[case::undeclared(false)]
    fn implicit_sbr_trim_follows_output_format_across_flush(#[case] declared: bool) {
        let asset = if declared {
            he_aac_implicit_declared()
        } else {
            he_aac_implicit_undeclared()
        };
        let bytes = asset.bytes();
        let region = pools();
        let init = parse_init(bytes, &region).expect("implicit HE init");
        assert_eq!(init.sample_rate, 22_050);
        assert_eq!(init.config.as_ref(), [0x13, 0x90]);
        assert_eq!(init.gapless.is_some(), declared);
        let packets = parse_segment_frames(&init, bytes).expect("real HE packets");
        assert!(!packets.is_empty());
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: init.codec,
            sample_rate: init.sample_rate,
            channels: init.channels,
            extra_data: init.config.as_ref().to_vec(),
            duration: None,
            gapless: init.gapless,
        };
        let mut codec = AndroidCodec::open_with_config(&track).expect("MediaCodec open");
        assert_eq!(codec.spec().sample_rate.get(), 22_050);
        let expected = init
            .gapless
            .map(|d| d.at(NonZeroU32::new(44_100).unwrap()).unwrap());
        let expected_frames: u64 = packets.iter().map(|p| u64::from(p.duration)).sum();
        assert_eq!(init.timescale.get(), 44_100);
        let mut output = region.get::<f32>();
        let mut previous = None;
        for pass in 0..2 {
            if pass != 0 {
                codec.flush().expect("MediaCodec flush");
            }
            let mut frames = 0u64;
            let mut first_pts = None;
            for packet in packets
                .iter()
                .map(Some)
                .chain(std::iter::repeat_n(None, 100))
            {
                let frame = packet.map_or(
                    Frame {
                        data: &[],
                        pts: Duration::ZERO,
                        duration: Duration::ZERO,
                        packet_desc: &[],
                    },
                    |p| Frame {
                        data: &bytes[p.offset..p.offset + p.size],
                        pts: init.time_at(p.decode_time),
                        duration: init.time_at(u64::from(p.duration)),
                        packet_desc: &[],
                    },
                );
                let decoded = codec
                    .decode_frame(frame, PacketMetadata::default(), &mut output)
                    .expect("decode native implicit HE");
                if decoded.frames != 0 {
                    assert_eq!(codec.spec().sample_rate.get(), 44_100);
                    assert_eq!(codec.track_info().gapless, expected, "pass {pass}");
                    assert!(output.iter().all(|s| s.is_finite()));
                    first_pts.get_or_insert(codec.decoded_pts().expect("native PCM timestamp"));
                    frames += u64::from(decoded.frames);
                }
                if matches!(codec.drain, DrainState::Finished) {
                    break;
                }
            }
            assert!(matches!(codec.drain, DrainState::Finished), "native EOS");
            assert_eq!(frames, expected_frames, "native output frame clock");
            assert_eq!(first_pts, Some(Duration::ZERO), "raw native head");
            let summary = (frames, first_pts.expect("native PCM"));
            if let Some(previous) = previous {
                assert_eq!(summary, previous, "flush idempotence");
            }
            previous = Some(summary);
        }
    }
}
