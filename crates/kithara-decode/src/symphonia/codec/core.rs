use std::{num::NonZeroU32, ops::Range};

use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, ChannelLayout};
use kithara_stream::AudioCodec;
use symphonia::core::{
    audio::{Channels, GenericAudioBufferRef},
    codecs::{
        CodecProfile,
        audio::{
            AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
            well_known::{
                CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_MP3, CODEC_ID_OPUS,
                CODEC_ID_VORBIS,
                profiles::{CODEC_PROFILE_AAC_HE, CODEC_PROFILE_AAC_HE_V2, CODEC_PROFILE_AAC_LC},
            },
        },
        registry::CodecRegistry,
    },
    errors::Error as SymphoniaError,
    packet::PacketRef,
    units::{Duration as PktDuration, Timestamp},
};

use crate::{
    GaplessInfo,
    channel_layout::ChannelOrder,
    codec::{CodecPriming, DecodedPacket, FrameCodec, access_unit_frames},
    demuxer::{Frame, PacketMetadata, TrackInfo},
    error::{DecodeError, DecodeResult},
    gapless::DeclaredGapless,
    symphonia::SymphoniaConfig,
    types::{DecoderTrackInfo, checked_audio_spec},
};

/// Module-scoped constants for [`SymphoniaCodec`].
mod consts {
    /// LAME-convention decoder algorithmic delay for the `mpa` MP3 decoder (528
    /// polyphase synthesis filter convergence + 1 sync sample). See
    /// [`crate::codec::FrameCodec::decoder_algo_delay`].
    pub(super) const MP3_DECODER_DELAY: u64 = 528 + 1;

    /// Symphonia packets are unidimensional (single audio track) so
    /// we pin `track_id` = 0 - Symphonia uses the field for routing
    /// across multiplexed streams that we never produce.
    pub(super) const TRACK_ID: u32 = 0;
}

/// Frame codec backed by a symphonia codec registry decoder.
pub(crate) struct SymphoniaCodec {
    spec: AudioSpec,
    pub(super) decoder: Box<dyn AudioDecoder>,
    /// Decoder-owned playback contract. Populated from container-level
    /// gapless metadata captured by the demuxer before the codec is
    /// opened; left empty otherwise.
    track_info: DecoderTrackInfo,
    /// Output snapshots are always derived from this original declaration clock.
    declared_gapless: Option<DeclaredGapless>,
    codec: Option<AudioCodec>,
    /// One-shot guard for first-frame diagnostic log - compares the
    /// declared [`AudioSpec`] (from container `TrackInfo`) against the
    /// actual `decoded.spec()` returned by the codec. Catches SBR/PS
    /// rate-doubling (HE-AAC v2: container declares core rate, decoder
    /// outputs upsampled rate) without flooding the log.
    logged_first_frame: bool,
    aac_timing: Option<super::timing::Timing>,
    decoded_offset: usize,
}

pub(super) struct Block {
    pub(super) order: Option<ChannelOrder>,
    pub(super) metadata: PacketMetadata,
    pub(super) range: Range<usize>,
}

impl SymphoniaCodec {
    pub(super) fn buffered(&mut self) -> DecodeResult<Block> {
        let decoded = self.decoder.last_decoded();
        let order = crate::symphonia::layout::output_order(decoded.spec().channels())?;
        self.take_aac_output(Some(order))
    }

    fn copy_float(&self, block: &Block, out: &mut SampleBuffer) -> DecodeResult<DecodedPacket> {
        if block.range.is_empty() {
            out.clear();
        } else {
            let decoded = self.decoder.last_decoded();
            copy_decoded(&decoded, out, block.order.as_ref(), block.metadata)?;
            if block.range.len() != decoded.frames() {
                let channels = usize::from(self.spec.channels());
                out.copy_within(block.range.start * channels..block.range.end * channels, 0);
                out.truncate(block.range.len() * channels);
            }
        }
        Ok(DecodedPacket::new(
            u32::try_from(block.range.len())?,
            block.metadata,
        ))
    }

    pub(super) fn from_decoder(
        decoder: Box<dyn AudioDecoder>,
        codec: Option<AudioCodec>,
        declared_gapless: Option<DeclaredGapless>,
    ) -> DecodeResult<Self> {
        let decoded = decoder.last_decoded();
        let params = decoder.codec_params();
        let (channels, rate) = if decoded.is_unused() {
            (
                params.channels.as_ref().ok_or(DecodeError::ProbeFailed)?,
                params.sample_rate.ok_or(DecodeError::ProbeFailed)?,
            )
        } else {
            (decoded.spec().channels(), decoded.spec().rate())
        };
        let spec = checked_audio_spec(
            crate::symphonia::layout::output_order(channels)?.layout,
            rate,
            "symphonia.codec.native",
        )?;
        let aac = params.codec == CODEC_ID_AAC;
        Ok(Self {
            decoder,
            spec,
            codec,
            track_info: DecoderTrackInfo {
                gapless: output_rate_gapless(declared_gapless, codec, spec.sample_rate)?,
                ..DecoderTrackInfo::default()
            },
            declared_gapless,
            logged_first_frame: false,
            aac_timing: aac.then(super::timing::Timing::default),
            decoded_offset: 0,
        })
    }

    fn handle_decode_error(
        &mut self,
        error: SymphoniaError,
        strict: bool,
        metadata: PacketMetadata,
    ) -> DecodeResult<Block> {
        if strict {
            return Err(DecodeError::backend(error));
        }
        match error {
            SymphoniaError::DecodeError(err) => {
                if self.aac_timing.is_some() {
                    return Err(DecodeError::backend(SymphoniaError::DecodeError(err)));
                }
                tracing::debug!(error = %err, "SymphoniaCodec: skipping undecodable frame");
                Ok(Block {
                    order: None,
                    metadata,
                    range: 0..0,
                })
            }
            SymphoniaError::ResetRequired => {
                if self.aac_timing.is_some() {
                    return Err(DecodeError::backend(SymphoniaError::ResetRequired));
                }
                self.decoder.reset();
                Ok(Block {
                    order: None,
                    metadata,
                    range: 0..0,
                })
            }
            error => Err(DecodeError::backend(error)),
        }
    }

    pub(super) fn make_native_decoder(
        params: &AudioCodecParameters,
    ) -> DecodeResult<Box<dyn AudioDecoder>> {
        super::registry::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())
            .map_err(DecodeError::backend)
    }

    /// Build a [`SymphoniaCodec`] from native Symphonia codec
    /// parameters. Used by the factory when wiring a
    /// [`crate::symphonia::SymphoniaDemuxer`] for PCM/ADPCM tracks where
    /// the generic [`TrackInfo::codec`] field cannot describe the
    /// concrete sample format.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Backend`] when the Symphonia codec
    /// registry cannot build a decoder for the supplied parameters.
    pub(crate) fn open_native(params: &AudioCodecParameters) -> DecodeResult<Self> {
        Self::from_decoder(Self::make_native_decoder(params)?, None, None)
    }

    /// Build a [`SymphoniaCodec`] from `TrackInfo` with extra options
    /// from [`SymphoniaConfig`]. Only [`SymphoniaConfig::gapless`]
    /// matters: when set, `AudioDecoderOptions::gapless = true` so the
    /// Symphonia codec emits priming-trimmed output internally for codecs
    /// that report it (FLAC, Opus, Vorbis).
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnsupportedCodec`] when Symphonia has no
    /// registered decoder for the track's codec id, and `DecodeError::Backend`
    /// when codec instantiation fails.
    pub(crate) fn open_with_config(
        track: &TrackInfo,
        config: &SymphoniaConfig,
    ) -> DecodeResult<Self> {
        let (codec_id, profile) = map_codec(track.codec)?;
        tracing::info!(
            target: "kithara_decode::symphonia::codec",
            codec = ?track.codec,
            sample_rate = track.sample_rate,
            channels = track.channels,
            extra_data_len = track.extra_data.len(),
            gapless_cfg = config.gapless,
            "SymphoniaCodec::open_with_config — TrackInfo"
        );
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(codec_id)
            .with_sample_rate(track.sample_rate);
        if let Some(profile) = profile {
            params.with_profile(profile);
        }
        params.with_channels(Channels::Discrete(track.channels));
        if !track.extra_data.is_empty() {
            params.with_extra_data(track.extra_data.clone().into_boxed_slice());
        }

        let registry: &CodecRegistry = super::registry::get_codecs();
        let mut opts = AudioDecoderOptions::default();
        opts.gapless = config.gapless;
        let decoder = registry
            .make_audio_decoder(&params, &opts)
            .map_err(DecodeError::backend)?;
        let prepared_rate = decoder
            .codec_params()
            .sample_rate
            .unwrap_or(track.sample_rate);
        let spec = checked_audio_spec(
            ChannelLayout::unspecified(track.channels),
            prepared_rate,
            "symphonia.codec.track",
        )?;
        let track_gapless =
            output_rate_gapless(track.gapless, Some(track.codec), spec.sample_rate)?;
        Ok(Self {
            decoder,
            spec,
            codec: Some(track.codec),
            track_info: DecoderTrackInfo {
                gapless: track_gapless,
                ..DecoderTrackInfo::default()
            },
            declared_gapless: track.gapless,
            logged_first_frame: false,
            aac_timing: matches!(
                track.codec,
                AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2
            )
            .then(super::timing::Timing::default),
            decoded_offset: 0,
        })
    }

    pub(super) fn submit(
        &mut self,
        frame: Frame<'_>,
        metadata: PacketMetadata,
        strict: bool,
    ) -> DecodeResult<Block> {
        if self.has_output() {
            return Err(DecodeError::InvalidData {
                detail: "buffered codec output must be consumed before another packet",
            });
        }
        let Frame {
            pts,
            packet_desc: _packet_desc,
            ..
        } = frame;
        let pts_ticks = self.spec.frame_at(pts)?;
        let packet_pts = Timestamp::new(i64::try_from(pts_ticks).unwrap_or(i64::MAX));
        let packet_ref = PacketRef::new(
            consts::TRACK_ID,
            packet_pts,
            PktDuration::new(self.spec.frame_at(frame.duration)?),
            frame.data,
        );

        let decoded = match self.decoder.decode_ref(&packet_ref) {
            Ok(d) => d,
            Err(error) => return self.handle_decode_error(error, strict, metadata),
        };

        let previous = self.spec;
        let established = self.logged_first_frame;
        let order = update_decoded_spec(
            &mut self.spec,
            &mut self.logged_first_frame,
            &decoded,
            pts_ticks,
        )?;
        if strict && established && self.spec != previous {
            return Err(DecodeError::InvalidData {
                detail: "new PCM geometry requires a new decoder epoch",
            });
        }
        if self.spec.sample_rate != previous.sample_rate {
            self.track_info.gapless =
                output_rate_gapless(self.declared_gapless, self.codec, self.spec.sample_rate)?;
        }
        self.decoded_offset = 0;
        let decoded_frames = decoded.frames();
        if self.aac_timing.is_some() {
            return self.submit_aac(frame, metadata, decoded_frames, order);
        }
        Ok(Block {
            order,
            metadata,
            range: 0..decoded_frames,
        })
    }

    fn submit_aac(
        &mut self,
        frame: Frame<'_>,
        metadata: PacketMetadata,
        decoded_frames: usize,
        order: Option<ChannelOrder>,
    ) -> DecodeResult<Block> {
        let timing = self.aac_timing.as_mut().ok_or(DecodeError::InvalidData {
            detail: "AAC output has no packet timing owner",
        })?;
        if !frame.data.is_empty() {
            let block = self
                .decoder
                .codec_params()
                .max_frames_per_packet
                .unwrap_or_else(|| {
                    self.codec
                        .map_or(0, |codec| u64::from(access_unit_frames(codec)))
                });
            timing.push(frame, metadata, self.spec, block)?;
        }
        if frame.data.is_empty() && decoded_frames == 0 && !timing.is_complete() {
            return Err(DecodeError::InvalidData {
                detail: "AAC decoder ended before all supplied PCM was recovered",
            });
        }
        self.take_aac_output(order)
    }

    /// Whether `SymphoniaCodec::open` can accept this codec through
    /// [`TrackInfo`] alone. `AudioCodec::Pcm` / `AudioCodec::Adpcm` need
    /// bit-depth + endianness which the generic enum does not encode -
    /// the factory routes those through [`Self::open_native`] using the
    /// demuxer's native `AudioCodecParameters` instead.
    #[must_use]
    pub(crate) const fn supports(codec: AudioCodec) -> bool {
        !matches!(codec, AudioCodec::Pcm | AudioCodec::Adpcm)
    }

    fn take_aac_output(&mut self, order: Option<ChannelOrder>) -> DecodeResult<Block> {
        let timing = self.aac_timing.as_mut().ok_or(DecodeError::InvalidData {
            detail: "AAC output has no packet timing owner",
        })?;
        let decoded = self.decoder.last_decoded();
        let total_frames = decoded.frames();
        while self.decoded_offset < total_frames {
            let available = u64::try_from(total_frames - self.decoded_offset)?;
            match timing.take(available, self.spec)? {
                super::timing::Output::Padding(frames) => {
                    self.decoded_offset += usize::try_from(frames)?;
                }
                super::timing::Output::Samples { frames, metadata } => {
                    let frames = usize::try_from(frames)?;
                    let start = self.decoded_offset;
                    self.decoded_offset += frames;
                    return Ok(Block {
                        order,
                        metadata,
                        range: start..self.decoded_offset,
                    });
                }
            }
        }
        Ok(Block {
            order,
            metadata: PacketMetadata::default(),
            range: 0..0,
        })
    }
}

fn update_decoded_spec(
    spec: &mut AudioSpec,
    logged_first_frame: &mut bool,
    decoded: &GenericAudioBufferRef<'_>,
    pts_ticks: u64,
) -> DecodeResult<Option<ChannelOrder>> {
    if decoded.is_unused() {
        return Ok(None);
    }
    let num_samples = decoded.samples_interleaved();
    let actual = decoded.spec();
    let actual_rate = actual.rate();
    let order = crate::symphonia::layout::output_order(actual.channels())?;
    let layout = order.layout;
    let actual_channels = layout.channels();
    let actual_spec = checked_audio_spec(layout, actual_rate, "symphonia.codec.output")?;
    if !*logged_first_frame {
        tracing::info!(
            target: "kithara_decode::symphonia::codec",
            declared_rate = spec.sample_rate.get(),
            declared_channels = spec.channels(),
            actual_rate,
            actual_channels,
            decoded_frames = decoded.frames(),
            num_samples_interleaved = num_samples,
            pts_ticks,
            "SymphoniaCodec::decode_frame — first frame snapshot"
        );
        *logged_first_frame = true;
    }
    if *spec != actual_spec {
        tracing::debug!(
            target: "kithara_decode::symphonia::codec",
            old_rate = spec.sample_rate.get(),
            old_channels = spec.channels(),
            old_layout = ?spec.layout,
            new_layout = ?actual_spec.layout,
            new_rate = actual_rate,
            new_channels = actual_channels,
            "SymphoniaCodec: live spec update from decoder output"
        );
        *spec = actual_spec;
    }
    Ok(Some(order))
}

fn copy_decoded(
    decoded: &GenericAudioBufferRef<'_>,
    out: &mut SampleBuffer,
    order: Option<&ChannelOrder>,
    metadata: PacketMetadata,
) -> DecodeResult<DecodedPacket> {
    let num_samples = decoded.samples_interleaved();
    if num_samples == 0 {
        out.clear();
        return Ok(DecodedPacket::new(0, metadata));
    }

    let order = order.ok_or(DecodeError::InvalidChannelLayout {
        detail: "decoded PCM has no channel order",
    })?;
    out.ensure_len(num_samples)?;
    crate::symphonia::layout::copy_canonical(decoded, order, &mut out[..num_samples])?;
    out.truncate(num_samples);
    let frames = u32::try_from(decoded.frames()).unwrap_or(u32::MAX);
    out.truncate(usize::try_from(frames)? * usize::from(order.layout.channels()));
    Ok(DecodedPacket::new(frames, metadata))
}

impl FrameCodec for SymphoniaCodec {
    fn decode_frame(
        &mut self,
        frame: Frame<'_>,
        metadata: PacketMetadata,
        out: &mut SampleBuffer,
    ) -> DecodeResult<DecodedPacket> {
        let block = self.submit(frame, metadata, false)?;
        self.copy_float(&block, out)
    }

    fn decoded_codec(&self) -> Option<AudioCodec> {
        let params = self.decoder.codec_params();
        match params.profile {
            Some(CODEC_PROFILE_AAC_HE_V2) => Some(AudioCodec::AacHeV2),
            Some(CODEC_PROFILE_AAC_HE) => Some(AudioCodec::AacHe),
            Some(CODEC_PROFILE_AAC_LC) => Some(AudioCodec::AacLc),
            _ => self.codec,
        }
    }

    fn decoded_pts(&self) -> Option<Duration> {
        if let Some(timing) = &self.aac_timing {
            return timing.decoded_pts();
        }
        None
    }

    fn decoder_algo_delay(&self, codec: AudioCodec) -> u64 {
        symphonia_decoder_algo_delay(codec)
    }

    fn flush(&mut self) -> DecodeResult<()> {
        self.decoder.reset();
        self.decoded_offset = 0;
        if let Some(timing) = &mut self.aac_timing {
            timing.clear();
        }
        Ok(())
    }

    fn has_output(&self) -> bool {
        self.aac_timing.is_some() && self.decoded_offset < self.decoder.last_decoded().frames()
    }

    fn needs_eof_drain(&self, source_sample_rate: u32) -> bool {
        #[cfg(all(not(target_arch = "wasm32"), feature = "fdk-aac"))]
        if self.aac_timing.is_some() {
            return true;
        }
        self.spec.sample_rate.get() != source_sample_rate
    }

    fn prepare_output(&self, out: &mut SampleBuffer) -> DecodeResult<()> {
        let frames = self
            .decoder
            .codec_params()
            .max_frames_per_packet
            .unwrap_or_else(|| {
                self.codec
                    .map_or(0, |codec| u64::from(access_unit_frames(codec)))
            });
        let samples = usize::try_from(frames)?
            .checked_mul(usize::from(self.spec.channels()))
            .ok_or(DecodeError::InvalidData {
                detail: "codec output sample count overflow",
            })?;
        out.ensure_len(samples)?;
        out.clear();
        Ok(())
    }

    /// AAC (including HE-AAC seen as `AacLc`) requests 2 access units of SBR/PS QMF pre-roll after
    /// flush.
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

    fn take_output(&mut self, out: &mut SampleBuffer) -> DecodeResult<DecodedPacket> {
        let block = self.buffered()?;
        self.copy_float(&block, out)
    }

    fn track_info(&self) -> DecoderTrackInfo {
        self.track_info.clone()
    }
}

const fn symphonia_decoder_algo_delay(codec: AudioCodec) -> u64 {
    match codec {
        AudioCodec::Mp3 => consts::MP3_DECODER_DELAY,
        _ => 0,
    }
}

/// Container trims count frames at the track's media rate; SBR doubles the
/// output rate of an HE-AAC track whose media rate is the core rate.
fn output_rate_gapless(
    declared: Option<DeclaredGapless>,
    codec: Option<AudioCodec>,
    output_rate: NonZeroU32,
) -> DecodeResult<Option<GaplessInfo>> {
    declared
        .map(|declaration| declaration.at(output_rate))
        .transpose()
        .map(|info| {
            info.map(|info| {
                apply_decoder_algo_delay(info, codec.map_or(0, symphonia_decoder_algo_delay))
            })
        })
}

const fn apply_decoder_algo_delay(info: GaplessInfo, algo_delay: u64) -> GaplessInfo {
    if algo_delay == 0 {
        return info;
    }
    GaplessInfo {
        leading_frames: info.leading_frames.saturating_add(algo_delay),
        trailing_frames: info.trailing_frames.saturating_sub(algo_delay),
    }
}

const fn map_codec(codec: AudioCodec) -> DecodeResult<(AudioCodecId, Option<CodecProfile>)> {
    match codec {
        AudioCodec::AacLc => Ok((CODEC_ID_AAC, Some(CODEC_PROFILE_AAC_LC))),
        AudioCodec::AacHe => Ok((CODEC_ID_AAC, Some(CODEC_PROFILE_AAC_HE))),
        AudioCodec::AacHeV2 => Ok((CODEC_ID_AAC, Some(CODEC_PROFILE_AAC_HE_V2))),
        AudioCodec::Flac => Ok((CODEC_ID_FLAC, None)),
        AudioCodec::Mp3 => Ok((CODEC_ID_MP3, None)),
        AudioCodec::Alac => Ok((CODEC_ID_ALAC, None)),
        AudioCodec::Opus => Ok((CODEC_ID_OPUS, None)),
        AudioCodec::Vorbis => Ok((CODEC_ID_VORBIS, None)),
        AudioCodec::Pcm | AudioCodec::Adpcm | AudioCodec::Ape => {
            Err(DecodeError::UnsupportedCodec { codec })
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::Duration;
    use kithara_signal::{ChannelLayout, Speakers};
    use kithara_stream::AudioCodec;
    use kithara_test_utils::kithara;
    use symphonia::core::audio::{
        AsGenericAudioBufferRef, AudioBuffer, AudioMut, AudioSpec as NativeSpec, ChannelLabel,
        Position,
    };

    use super::{Channels, SymphoniaCodec, checked_audio_spec, update_decoded_spec};
    use crate::{
        codec::{CodecPriming, FrameCodec},
        demuxer::TrackInfo,
        error::DecodeError,
        symphonia::SymphoniaConfig,
    };

    fn mp3_track() -> TrackInfo {
        TrackInfo {
            packet_tick: Duration::ZERO,
            codec: AudioCodec::Mp3,
            sample_rate: 44_100,
            channels: 2,
            extra_data: Vec::new(),
            duration: None,
            gapless: None,
        }
    }

    fn zero_rate_track() -> TrackInfo {
        TrackInfo {
            packet_tick: Duration::ZERO,
            codec: AudioCodec::Mp3,
            sample_rate: 0,
            channels: 2,
            extra_data: Vec::new(),
            duration: None,
            gapless: None,
        }
    }

    #[kithara::test]
    fn channel_layout_custom_order_retains_samples() {
        let roles = Channels::Custom(
            vec![
                ChannelLabel::Positioned(Position::FRONT_RIGHT),
                ChannelLabel::Positioned(Position::FRONT_CENTER),
                ChannelLabel::Positioned(Position::FRONT_LEFT),
            ]
            .into_boxed_slice(),
        );
        let mut buffer = AudioBuffer::<f32>::new(NativeSpec::new(48_000, roles), 2);
        buffer.render_uninit(Some(2));
        buffer.copy_from_slice_interleaved(&[0.25, 0.5, 0.75, -0.25, -0.5, -0.75]);
        let decoded = buffer.as_generic_audio_buffer_ref();
        let mut spec = checked_audio_spec(ChannelLayout::unspecified(3), 48_000, "test").unwrap();
        let order = update_decoded_spec(&mut spec, &mut false, &decoded, 0).unwrap();
        let pools = crate::test_pools::pools();
        let mut output = pools.get::<f32>();
        super::copy_decoded(
            &decoded,
            &mut output,
            order.as_ref(),
            crate::demuxer::PacketMetadata::default(),
        )
        .unwrap();
        assert_eq!(&output[..], &[0.75, 0.25, 0.5, -0.75, -0.25, -0.5]);
    }

    #[kithara::test]
    fn channel_layout_decoded_roles_and_same_count_changes() {
        let mut spec = checked_audio_spec(ChannelLayout::unspecified(2), 48_000, "test").unwrap();
        let mut logged = false;
        for (positions, roles) in [
            (
                Position::FRONT_LEFT | Position::FRONT_RIGHT,
                Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT,
            ),
            (
                Position::SIDE_LEFT | Position::SIDE_RIGHT,
                Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT,
            ),
        ] {
            let mut buffer = AudioBuffer::<f32>::new(NativeSpec::new(48_000, positions.into()), 2);
            buffer.render_uninit(Some(2));
            let decoded = buffer.as_generic_audio_buffer_ref();
            let _order = update_decoded_spec(&mut spec, &mut logged, &decoded, 0).unwrap();
            assert_eq!(spec.layout, ChannelLayout::try_from(roles).unwrap());
        }
    }

    #[kithara::test]
    fn open_with_config_zero_rate_returns_invalid_sample_rate() {
        match SymphoniaCodec::open_with_config(&zero_rate_track(), &SymphoniaConfig::default()) {
            Err(DecodeError::InvalidSampleRate { .. }) => {}
            Err(other) => panic!("expected InvalidSampleRate, got {other:?}"),
            Ok(_) => panic!("zero sample rate must be rejected"),
        }
    }

    /// An HE-AAC track with a 24 kHz core declares trim in core frames.
    /// The codec decodes SBR to 48 kHz and trims output frames.
    #[kithara::test(cfg(all(not(target_arch = "wasm32"), feature = "fdk-aac")))]
    fn declared_trim_is_scaled_from_the_media_rate_to_the_output_rate() {
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: AudioCodec::AacHe,
            sample_rate: 24_000,
            channels: 2,
            extra_data: vec![0x13, 0x10, 0x56, 0xe5, 0x98],
            duration: None,
            gapless: Some(crate::gapless::DeclaredGapless {
                info: crate::GaplessInfo::new(2112, 1216),
                rate: std::num::NonZeroU32::new(24_000).expect("declaration rate"),
            }),
        };
        let codec = SymphoniaCodec::open_with_config(&track, &SymphoniaConfig::default())
            .expect("BUG: HE-AAC codec open");

        assert_eq!(codec.spec().sample_rate.get(), 48_000);
        assert_eq!(
            codec.track_info().gapless,
            Some(crate::GaplessInfo::new(4224, 2432))
        );
    }

    #[kithara::test(cfg(all(not(target_arch = "wasm32"), feature = "fdk-aac")))]
    fn declared_trim_follows_implicit_sbr_pcm_geometry_across_reset() {
        use kithara_test_fixtures::assets::he_aac_v1;

        use crate::{
            demuxer::{Frame, PacketMetadata},
            fmp4::parsing::{parse_init, parse_segment_frames},
            mp4::{Mp4MediaTiming, TrackEdit},
            test_pools::pools,
        };

        let bytes = he_aac_v1().bytes().to_vec();
        let region = pools();
        let init = parse_init(&bytes, &region).expect("native HE-AAC init");
        assert_eq!(init.sample_rate, 44_100);
        let frames = parse_segment_frames(&init, &bytes).expect("native HE-AAC packets");
        assert!(!frames.is_empty());
        let declared = TrackEdit::Offset {
            media_time: 2112,
            segment: None,
        }
        .gapless(
            Mp4MediaTiming {
                timescale: 22_050,
                duration: 0,
            },
            22_050,
            None,
        )
        .expect("core-clock edit");
        let track = TrackInfo {
            packet_tick: Duration::ZERO,
            codec: AudioCodec::AacLc,
            sample_rate: 22_050,
            channels: 2,
            extra_data: vec![0x13, 0x90],
            duration: None,
            gapless: Some(crate::gapless::DeclaredGapless {
                info: crate::GaplessInfo {
                    trailing_frames: 1216,
                    ..declared
                },
                rate: std::num::NonZeroU32::new(22_050).expect("declaration rate"),
            }),
        };
        let mut codec = SymphoniaCodec::open_with_config(&track, &SymphoniaConfig::default())
            .expect("implicit SBR codec open");
        assert_eq!(codec.spec().sample_rate.get(), 22_050);
        let mut output = region.get::<f32>();
        for pass in 0..2 {
            if pass != 0 {
                codec.flush().expect("reset implicit SBR");
            }
            let mut produced = false;
            for packet in &frames {
                codec.prepare_output(&mut output).expect("prepare real PCM");
                let decoded = codec
                    .decode_frame(
                        Frame {
                            data: &bytes[packet.offset..packet.offset + packet.size],
                            pts: init.time_at(packet.decode_time),
                            duration: init.time_at(u64::from(packet.duration)),
                            packet_desc: &[],
                        },
                        PacketMetadata::default(),
                        &mut output,
                    )
                    .expect("decode real implicit-SBR packet");
                if decoded.frames > 0 {
                    produced = true;
                    assert!(output.iter().all(|sample| sample.is_finite()));
                    break;
                }
            }
            assert!(produced, "native packets must produce PCM on pass {pass}");
            assert_eq!(codec.spec().sample_rate.get(), 44_100);
            assert_eq!(
                codec.track_info().gapless,
                Some(crate::GaplessInfo::new(4224, 2432)),
                "trim must use the actual output clock on pass {pass}",
            );
        }
    }

    #[kithara::test]
    fn symphonia_priming_warms_aac_and_defaults_elsewhere() {
        let codec = SymphoniaCodec::open_with_config(&mp3_track(), &SymphoniaConfig::default())
            .expect("BUG: MP3 codec open");
        // WHY: AAC (including HE-AAC seen as AacLc) requests 2-AU SBR pre-roll.
        for c in [AudioCodec::AacLc, AudioCodec::AacHe, AudioCodec::AacHeV2] {
            assert_eq!(
                codec.priming(c),
                CodecPriming {
                    packets: 2,
                    ..CodecPriming::default()
                },
                "{c:?} must request SBR pre-roll"
            );
        }
        // WHY: codecs Symphonia primes internally keep the empty contract.
        for c in [AudioCodec::Mp3, AudioCodec::Flac, AudioCodec::Pcm] {
            assert_eq!(
                codec.priming(c),
                CodecPriming::default(),
                "symphonia handles {c:?} priming internally"
            );
        }
    }
}
