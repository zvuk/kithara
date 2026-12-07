use std::num::NonZeroU32;

use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;
use kithara_stream::AudioCodec;

use crate::error::DecodeResult;

#[derive(Debug)]
pub(crate) struct DecodedPacket {
    pub(crate) frames: u32,
    pub(crate) metadata: crate::demuxer::PacketMetadata,
}

impl DecodedPacket {
    pub(crate) const fn new(frames: u32, metadata: crate::demuxer::PacketMetadata) -> Self {
        Self { frames, metadata }
    }
}

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
#[non_exhaustive]
pub struct CodecPriming {
    pub packets: u32,
    pub byte_margin: u64,
    pub frames: u64,
}

/// PCM frames per coded access unit (AAC 1024, MP3 1152). `0` for codecs
/// without a fixed AU size. Converts a seek warm-up packet count into a
/// back-off duration (`packets * access_unit_frames / sample_rate`).
pub(crate) const fn access_unit_frames(codec: AudioCodec) -> u32 {
    match codec {
        AudioCodec::Mp3 => 1152,
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => 1024,
        _ => 0,
    }
}

/// Access units needed to warm a mid-stream decode; zero for codecs without fixed units.
/// AAC's four units cover its two-unit SBR/PS pre-roll plus 1024 overlap frames with
/// margin (4096 total); MP3 needs two of its larger units.
pub(crate) const fn seek_warmup_access_units(codec: AudioCodec) -> u32 {
    match codec {
        AudioCodec::Mp3 => 2,
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => 4,
        _ => 0,
    }
}

/// Seek warm-up duration derived from codec priming or default access-unit count.
pub(crate) fn seek_preroll(
    codec: AudioCodec,
    sample_rate: u32,
    priming: &CodecPriming,
) -> Option<Duration> {
    let au = u64::from(access_unit_frames(codec));
    let frames = if priming.packets > 0 {
        u64::from(priming.packets).saturating_mul(au)
    } else if priming.frames > 0 {
        priming.frames
    } else {
        u64::from(seek_warmup_access_units(codec)).saturating_mul(au)
    };
    if frames == 0 {
        return None;
    }
    let frames = u32::try_from(frames).unwrap_or(u32::MAX);
    Some(Duration::from_secs_f64(
        f64::from(frames) / f64::from(sample_rate.max(1)),
    ))
}

#[cfg(any(
    test,
    android_backend,
    all(target_arch = "wasm32", feature = "webcodecs")
))]
pub(crate) fn decoded_profile(
    codec: AudioCodec,
    input: AudioSpec,
    output: AudioSpec,
) -> AudioCodec {
    if codec == AudioCodec::AacLc
        && input.sample_rate.get().checked_mul(2) == Some(output.sample_rate.get())
    {
        if input.channels() == 1 && output.channels() == 2 {
            AudioCodec::AacHeV2
        } else {
            AudioCodec::AacHe
        }
    } else {
        codec
    }
}

/// Frame-level codec contract paired with a [`crate::demuxer::Demuxer`] in
/// `ComposedDecoder<D, C, S>`.
///
/// Implementations consume one demuxed frame at a time and write
/// interleaved f32 PCM into the caller-provided pool buffer (`out`).
/// They never see container bytes — container parsing is the demuxer's
/// job. They never allocate their own output `Vec<f32>` — output flows
/// through the injected typed pool region, which keeps the hot path zero-alloc
/// once the pool is warm.
pub(crate) trait FrameCodec: Send + 'static {
    /// Decode one demuxed frame into `out` (interleaved f32, from the shared typed pool
    /// region); returns frames written, `0` for a consumed packet that produced no PCM
    /// (warm-up / backpressure). The frame retains its actual encoded presentation
    /// interval. `packet_desc` carries opaque per-packet VBR metadata (Apple MP3/ALAC
    /// serialize an `AudioStreamPacketDescription`); empty for CBR.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::DecodeError`] when the underlying decoder
    /// produces an unrecoverable error or when growing `out` would
    /// exceed the pool's byte budget.
    fn decode_frame(
        &mut self,
        frame: crate::demuxer::Frame<'_>,
        metadata: crate::demuxer::PacketMetadata,
        out: &mut SampleBuffer,
    ) -> DecodeResult<DecodedPacket>;

    /// Whether one decoded buffer still contains presentation intervals to emit.
    fn has_output(&self) -> bool {
        false
    }

    /// Emit the next buffered interval before another encoded frame is consumed.
    fn take_output(&mut self, out: &mut SampleBuffer) -> DecodeResult<DecodedPacket> {
        out.clear();
        Ok(DecodedPacket::new(
            0,
            crate::demuxer::PacketMetadata::default(),
        ))
    }

    /// Codec-owned presentation time of the most recent non-empty PCM output.
    /// A buffering codec may expose its input anchor before producing PCM; callers
    /// use that value as a chunk position only when output is non-empty.
    /// `None` uses synchronous packet timing and infers leading strip from its duration.
    fn decoded_pts(&self) -> Option<Duration> {
        None
    }

    /// Decoded sample clock before codec-embedded output resampling.
    fn native_sample_rate(&self) -> Option<NonZeroU32> {
        None
    }

    /// Profile established by the actual decoder.
    fn decoded_codec(&self) -> Option<AudioCodec> {
        None
    }

    /// Backend algorithmic frames added to undeclared encoder delay.
    fn decoder_algo_delay(&self, _codec: AudioCodec) -> u64 {
        0
    }

    /// Reset internal codec state — called after seek. Backends that
    /// can fail to reset (Android `AMediaCodec_flush`) propagate the
    /// error through `DecodeResult` so the seek path can surface it.
    ///
    /// # Errors
    ///
    /// Returns [`crate::DecodeError`] when the codec rejects the
    /// reset.
    fn flush(&mut self) -> DecodeResult<()>;

    /// Whether demux EOF must drive empty-frame decode calls until the codec
    /// returns zero frames. The default preserves the fused sample-rate
    /// conversion contract: only a codec whose output rate differs from the
    /// source rate needs an explicit tail drain.
    fn needs_eof_drain(&self, source_sample_rate: u32) -> bool {
        self.spec().sample_rate.get() != source_sample_rate
    }

    /// Reserve output storage before the decode quantum.
    fn prepare_output(&self, _out: &mut SampleBuffer) -> DecodeResult<()> {
        Ok(())
    }

    /// Seek priming requirements for `codec` — packets/frames/bytes the
    /// demuxer must back off before the seek target so this codec can
    /// fully prime its MDCT/SBR overlap-add state. Default returns
    /// [`CodecPriming::default()`] (no priming required). Backends that
    /// manage priming internally (e.g. Symphonia fdk-aac / mpa) keep the
    /// default; Apple `AudioConverter` overrides with per-codec values.
    fn priming(&self, _codec: AudioCodec) -> CodecPriming {
        CodecPriming::default()
    }

    /// PCM output specification.
    fn spec(&self) -> AudioSpec;

    /// Translation from raw packet coordinates to the emitted PCM clock.
    fn media_time_rebase(&self) -> Option<Duration> {
        Some(Duration::ZERO)
    }

    /// Decoder-owned packet-time bias removed before the first PCM frame.
    fn timestamp_bias_frames(&self) -> u64 {
        0
    }

    /// Codec-owned playback contract — currently the captured
    /// [`crate::GaplessInfo`] (encoder priming + trailing padding in
    /// PCM frames). Default returns the empty contract; per-platform
    /// implementations override when their codec exposes
    /// priming numbers (Apple `kAudioConverterPrimeInfo`, Symphonia
    /// `AudioDecoderOptions::gapless`, Android via the demuxer's
    /// container probe).
    ///
    /// `ComposedDecoder<D, C, S>` forwards this through
    /// [`crate::Decoder::track_info`] so the audio pipeline can build
    /// a [`crate::GaplessTrimmer`] without knowing the concrete codec
    /// type.
    fn track_info(&self) -> crate::DecoderTrackInfo {
        crate::DecoderTrackInfo::default()
    }
}

#[cfg(test)]
mod tests {
    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native)]
    fn codec_priming_default_is_all_zero() {
        let p = CodecPriming::default();
        assert_eq!(p.frames, 0);
        assert_eq!(p.packets, 0);
        assert_eq!(p.byte_margin, 0);
    }

    #[kithara::test]
    #[case::sbr(1, AudioCodec::AacHe)]
    #[case::sbr_and_ps(2, AudioCodec::AacHeV2)]
    fn encoder_delay_profile_uses_prepared_pcm_extensions(
        #[case] channels: u16,
        #[case] expected: AudioCodec,
    ) {
        let input = AudioSpec::new(
            ChannelLayout::unspecified(1),
            NonZeroU32::new(24_000).expect("core rate"),
        );
        let output = AudioSpec::new(
            ChannelLayout::unspecified(channels),
            NonZeroU32::new(48_000).expect("output rate"),
        );
        assert_eq!(decoded_profile(AudioCodec::AacLc, input, output), expected);
        assert_eq!(
            decoded_profile(AudioCodec::AacLc, input, input),
            AudioCodec::AacLc
        );
    }
}
