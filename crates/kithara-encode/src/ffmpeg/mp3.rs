use std::{fmt, mem::size_of};

use ffmpeg::{
    ChannelLayout, Dictionary, Error as FfmpegError, Rational,
    codec::{Id, context::Context as CodecContext, encoder::Audio as AudioEncoder},
    error::EAGAIN,
    filter::Graph as FilterGraph,
    format::{Sample, sample::Type as SampleType},
    frame::Audio as AudioFrame,
};
use ffmpeg_next as ffmpeg;
use kithara_stream::AudioCodec;

use super::{
    PacketCodec, RebaseRates, build_direct_filter, collect_encoded_packets,
    ensure_ffmpeg_initialized, find_encoder,
    pcm::{flush_filter, send_eof_to_encoder, send_frame_to_filter},
};
use crate::{EncodeError, EncodeResult, EncodedAccessUnit, session::CodecTiming};

/// Persistent bounded continuous MP3 encoder backed by `FFmpeg` `libmp3lame`.
pub(crate) struct FfmpegMp3Encoder {
    encoder: AudioEncoder,
    filter: FilterGraph,
    timestamp_origin: Option<i64>,
    rates: RebaseRates,
    channels: u16,
    sample_rate: u32,
    pub(crate) bit_rate: u64,
    pub(crate) encoder_delay_frames: u32,
    pub(crate) frame_size: usize,
    pub(crate) input_frames: u64,
    emitted_mpeg_frames: u64,
    frames_sent_to_encoder: u64,
}

impl fmt::Debug for FfmpegMp3Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FfmpegMp3Encoder")
            .field("channels", &self.channels)
            .field("sample_rate", &self.sample_rate)
            .field("bit_rate", &self.bit_rate)
            .field("encoder_delay_frames", &self.encoder_delay_frames)
            .field("frame_size", &self.frame_size)
            .field("input_frames", &self.input_frames)
            .field("emitted_mpeg_frames", &self.emitted_mpeg_frames)
            .field("frames_sent_to_encoder", &self.frames_sent_to_encoder)
            .finish_non_exhaustive()
    }
}

impl FfmpegMp3Encoder {
    const INPUT_FORMAT: Sample = Sample::F32(SampleType::Packed);

    pub(crate) fn new(sample_rate: u32, channels: u16, bit_rate: u64) -> EncodeResult<Self> {
        let rate = i32::try_from(sample_rate)
            .ok()
            .filter(|&value| value > 0)
            .ok_or_else(|| {
                EncodeError::InvalidInput(format!("sample_rate must be > 0, got {sample_rate}"))
            })?;
        let bit_rate_usize = usize::try_from(bit_rate)
            .ok()
            .filter(|&value| value > 0)
            .ok_or_else(|| {
                EncodeError::InvalidInput(format!("bit_rate must be > 0, got {bit_rate}"))
            })?;

        ensure_ffmpeg_initialized()?;

        let output_codec = find_encoder(Id::MP3)
            .ok_or(EncodeError::UnsupportedCodec(AudioCodec::Mp3))?
            .audio()
            .map_err(|_| EncodeError::UnsupportedCodec(AudioCodec::Mp3))?;
        let context = CodecContext::new();
        let mut encoder = context.encoder().audio()?;

        encoder.set_rate(rate);
        encoder.set_channel_layout(ChannelLayout::default(i32::from(channels)));
        encoder.set_format(
            output_codec
                .formats()
                .ok_or(FfmpegError::InvalidData)?
                .next()
                .ok_or(FfmpegError::InvalidData)?,
        );
        encoder.set_bit_rate(bit_rate_usize);
        encoder.set_max_bit_rate(bit_rate_usize);
        encoder.set_time_base((1, rate));

        let encoder = encoder.open_as_with(output_codec, Dictionary::new())?;
        let frame_size = usize::try_from(encoder.frame_size())
            .ok()
            .filter(|&size| size > 0)
            .ok_or_else(|| {
                EncodeError::backend_message(
                    "FFmpeg MP3 encoder reported zero frame_size".to_owned(),
                )
            })?;
        // SAFETY: `encoder` owns an opened AVCodecContext for its entire lifetime.
        let initial_padding = unsafe { (*encoder.as_ptr()).initial_padding };
        let encoder_delay_frames = u32::try_from(initial_padding).map_err(|_| {
            EncodeError::backend_message(format!(
                "FFmpeg MP3 reports a negative initial padding {initial_padding}"
            ))
        })?;
        let filter = build_direct_filter(&encoder, sample_rate, channels, Self::INPUT_FORMAT)?;

        Ok(Self {
            encoder,
            filter,
            timestamp_origin: None,
            rates: RebaseRates {
                encoder: Rational(1, rate),
                target: Rational(1, rate),
            },
            channels,
            sample_rate,
            bit_rate,
            encoder_delay_frames,
            frame_size,
            input_frames: 0,
            emitted_mpeg_frames: 0,
            frames_sent_to_encoder: 0,
        })
    }

    pub(crate) fn timing_snapshot(&self) -> CodecTiming {
        CodecTiming {
            input_frames: self.input_frames,
            encoded_frames: 0,
            encoder_delay_frames: self.encoder_delay_frames,
            trailing_padding_frames: 0,
            bit_rate: Some(self.bit_rate),
        }
    }

    pub(crate) fn pending_pcm_frames(&self) -> usize {
        usize::try_from(
            self.input_frames
                .saturating_sub(self.frames_sent_to_encoder),
        )
        .unwrap_or(self.frame_size)
    }

    pub(crate) fn push(&mut self, samples: &[f32]) -> EncodeResult<Vec<EncodedAccessUnit>> {
        let channels = usize::from(self.channels);
        if !samples.len().is_multiple_of(channels) {
            return Err(EncodeError::InvalidInput(format!(
                "interleaved sample count {} is not a multiple of {channels} channels",
                samples.len()
            )));
        }
        if samples.is_empty() {
            return Ok(Vec::new());
        }

        let chunk_samples = self.frame_size.checked_mul(channels).ok_or_else(|| {
            EncodeError::InvalidInput("MP3 chunk sample count overflow".to_owned())
        })?;
        let mut units = Vec::new();
        for chunk in samples.chunks(chunk_samples) {
            let frames = chunk.len() / channels;
            let frame_count = u64::try_from(frames).map_err(|_| {
                EncodeError::InvalidInput("MP3 input frame count overflow".to_owned())
            })?;
            let pts = i64::try_from(self.input_frames).map_err(|_| {
                EncodeError::InvalidInput("MP3 stream timestamp overflow".to_owned())
            })?;
            let next_input_frames =
                self.input_frames.checked_add(frame_count).ok_or_else(|| {
                    EncodeError::InvalidInput("MP3 input frame count overflow".to_owned())
                })?;

            let mut frame = AudioFrame::new(
                Self::INPUT_FORMAT,
                frames,
                ChannelLayout::default(i32::from(self.channels)),
            );
            frame.set_rate(self.sample_rate);
            frame.set_pts(Some(pts));
            for (target, sample) in frame
                .data_mut(0)
                .as_chunks_mut::<{ size_of::<f32>() }>()
                .0
                .iter_mut()
                .zip(chunk)
            {
                target.copy_from_slice(&sample.to_ne_bytes());
            }

            send_frame_to_filter(&mut self.filter, &frame)?;
            self.input_frames = next_input_frames;
            self.drain_filter(&mut units)?;
        }

        Ok(units)
    }

    pub(crate) fn finish(mut self) -> EncodeResult<(Vec<EncodedAccessUnit>, CodecTiming)> {
        flush_filter(&mut self.filter)?;
        let mut units = Vec::new();
        self.drain_filter(&mut units)?;
        send_eof_to_encoder(&mut self.encoder)?;
        let before = units.len();
        collect_encoded_packets(
            &mut self.encoder,
            self.rates,
            &mut self.timestamp_origin,
            &mut units,
            PacketCodec::Mp3,
        )?;
        self.record_encoded_units(&units[before..])?;

        let frame_size = u64::try_from(self.frame_size)
            .map_err(|_| EncodeError::InvalidInput("MP3 frame_size overflow".to_owned()))?;
        let physical_encoded_frames = self
            .emitted_mpeg_frames
            .checked_mul(frame_size)
            .ok_or_else(|| {
                EncodeError::InvalidInput("MP3 physical encoded frame count overflow".to_owned())
            })?;
        let audible_end = self
            .input_frames
            .saturating_add(u64::from(self.encoder_delay_frames));
        let trailing = physical_encoded_frames.saturating_sub(audible_end);
        let trailing_padding_frames = u32::try_from(trailing).map_err(|_| {
            EncodeError::backend_message(format!(
                "FFmpeg MP3 trailing padding {trailing} exceeds u32"
            ))
        })?;

        Ok((
            units,
            CodecTiming {
                input_frames: self.input_frames,
                encoded_frames: physical_encoded_frames,
                encoder_delay_frames: self.encoder_delay_frames,
                trailing_padding_frames,
                bit_rate: Some(self.bit_rate),
            },
        ))
    }

    fn drain_filter(&mut self, units: &mut Vec<EncodedAccessUnit>) -> EncodeResult<()> {
        loop {
            let mut filtered = AudioFrame::empty();
            match self
                .filter
                .get("out")
                .ok_or(FfmpegError::Bug)?
                .sink()
                .frame(&mut filtered)
            {
                Ok(()) => {}
                Err(FfmpegError::Eof | FfmpegError::Other { errno: EAGAIN }) => return Ok(()),
                Err(error) => return Err(error.into()),
            }

            let sent = u64::try_from(filtered.samples()).map_err(|_| {
                EncodeError::InvalidInput("MP3 filtered frame count overflow".to_owned())
            })?;
            self.frames_sent_to_encoder = self
                .frames_sent_to_encoder
                .checked_add(sent)
                .ok_or_else(|| {
                    EncodeError::InvalidInput("MP3 filtered frame count overflow".to_owned())
                })?;

            self.encoder.send_frame(&filtered)?;
            let before = units.len();
            collect_encoded_packets(
                &mut self.encoder,
                self.rates,
                &mut self.timestamp_origin,
                units,
                PacketCodec::Mp3,
            )?;
            self.record_encoded_units(&units[before..])?;
        }
    }

    fn record_encoded_units(&mut self, units: &[EncodedAccessUnit]) -> EncodeResult<()> {
        let count = u64::try_from(units.len())
            .map_err(|_| EncodeError::InvalidInput("MP3 packet count overflow".to_owned()))?;
        self.emitted_mpeg_frames =
            self.emitted_mpeg_frames.checked_add(count).ok_or_else(|| {
                EncodeError::InvalidInput("MP3 encoded frame count overflow".to_owned())
            })?;
        Ok(())
    }
}
