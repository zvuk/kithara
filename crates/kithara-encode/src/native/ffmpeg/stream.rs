use std::mem::size_of;

use ffmpeg::{
    ChannelLayout, Dictionary, Error as FfmpegError, Rational,
    codec::{
        Id, context::Context as CodecContext, encoder::Audio as AudioEncoder,
        flag::Flags as CodecFlags,
    },
    filter::Graph as FilterGraph,
    format::{Sample, sample::Type as SampleType},
    frame::Audio as AudioFrame,
};
use ffmpeg_next as ffmpeg;
use kithara_stream::AudioCodec;

use super::{
    PacketCodec, RebaseRates, build_direct_filter, collect_encoded_packets,
    ensure_ffmpeg_initialized, find_encoder,
    pcm::{drain_filtered_frames, flush_filter, send_eof_to_encoder, send_frame_to_filter},
};
use crate::{
    EncodeError, EncodeResult,
    native::stream::{AacStream, StreamParams},
    types::EncodedAccessUnit,
};

mod consts {
    use super::*;

    pub(super) const INPUT_FORMAT: Sample = Sample::F32(SampleType::Packed);
}

pub(crate) struct FfmpegStream {
    encoder: AudioEncoder,
    filter: FilterGraph,
    timestamp_origin: Option<i64>,
    rates: RebaseRates,
    next_pts: i64,
    channels: u16,
    sample_rate: u32,
    encoder_delay_frames: u32,
}

impl FfmpegStream {
    pub(crate) fn new(params: &StreamParams) -> EncodeResult<Self> {
        let StreamParams {
            sample_rate,
            channels,
            bit_rate,
            timescale,
        } = *params;
        let rate = positive_i32(sample_rate, "sample_rate")?;
        let target_rate = positive_i32(timescale, "timescale")?;

        ensure_ffmpeg_initialized()?;

        let output_codec = find_encoder(Id::AAC)
            .ok_or(EncodeError::UnsupportedCodec(AudioCodec::AacLc))?
            .audio()
            .map_err(|_| EncodeError::UnsupportedCodec(AudioCodec::AacLc))?;
        let context = CodecContext::new();
        let mut encoder = context.encoder().audio()?;

        encoder.set_flags(CodecFlags::GLOBAL_HEADER);
        encoder.set_rate(rate);
        encoder.set_channel_layout(ChannelLayout::default(i32::from(channels)));
        encoder.set_format(
            output_codec
                .formats()
                .ok_or(FfmpegError::InvalidData)?
                .next()
                .ok_or(FfmpegError::InvalidData)?,
        );
        let bit_rate = usize::try_from(bit_rate).map_err(|_| {
            EncodeError::InvalidInput("bit_rate does not fit into usize".to_owned())
        })?;
        encoder.set_bit_rate(bit_rate);
        encoder.set_max_bit_rate(bit_rate);
        encoder.set_time_base((1, rate));

        let encoder = encoder.open_as_with(output_codec, Dictionary::new())?;
        // SAFETY: `encoder` owns an opened codec context for its whole lifetime.
        let initial_padding = unsafe { (*encoder.as_ptr()).initial_padding };
        let encoder_delay_frames = u32::try_from(initial_padding).map_err(|_| {
            EncodeError::backend_message(format!(
                "FFmpeg AAC reports a negative initial padding {initial_padding}"
            ))
        })?;
        let filter = build_direct_filter(&encoder, sample_rate, channels, consts::INPUT_FORMAT)?;

        Ok(Self {
            encoder,
            filter,
            channels,
            sample_rate,
            rates: RebaseRates {
                encoder: Rational(1, rate),
                target: Rational(1, target_rate),
            },
            timestamp_origin: None,
            next_pts: 0,
            encoder_delay_frames,
        })
    }

    fn drain_filter(&mut self) -> Result<Vec<EncodedAccessUnit>, FfmpegError> {
        let rates = self.rates;
        let timestamp_origin = &mut self.timestamp_origin;
        let mut units = Vec::new();
        drain_filtered_frames(&mut self.filter, &mut self.encoder, |encoder| {
            collect_encoded_packets(
                encoder,
                rates,
                timestamp_origin,
                &mut units,
                PacketCodec::Aac,
            )
        })?;
        Ok(units)
    }
}

impl AacStream for FfmpegStream {
    fn encoder_delay_frames(&self) -> Option<u32> {
        Some(self.encoder_delay_frames)
    }

    fn finish(mut self: Box<Self>) -> EncodeResult<Vec<EncodedAccessUnit>> {
        flush_filter(&mut self.filter)?;
        let mut units = self.drain_filter()?;
        send_eof_to_encoder(&mut self.encoder)?;
        collect_encoded_packets(
            &mut self.encoder,
            self.rates,
            &mut self.timestamp_origin,
            &mut units,
            PacketCodec::Aac,
        )?;
        Ok(units)
    }

    fn push(&mut self, samples: &[f32]) -> EncodeResult<Vec<EncodedAccessUnit>> {
        let frames = samples.len() / usize::from(self.channels);
        let frame_count = i32::try_from(frames).map_err(|_| {
            EncodeError::InvalidInput(format!("push of {frames} frames does not fit one frame"))
        })?;

        let mut frame = AudioFrame::new(
            consts::INPUT_FORMAT,
            frames,
            ChannelLayout::default(i32::from(self.channels)),
        );
        frame.set_rate(self.sample_rate);
        frame.set_pts(Some(self.next_pts));
        for (target, sample) in frame
            .data_mut(0)
            .as_chunks_mut::<{ size_of::<f32>() }>()
            .0
            .iter_mut()
            .zip(samples)
        {
            target.copy_from_slice(&sample.to_ne_bytes());
        }

        send_frame_to_filter(&mut self.filter, &frame)?;
        self.next_pts += i64::from(frame_count);

        Ok(self.drain_filter()?)
    }
}

fn positive_i32(value: u32, field: &'static str) -> EncodeResult<i32> {
    i32::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| EncodeError::InvalidInput(format!("{field} must be > 0, got {value}")))
}
