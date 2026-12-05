use kithara_bufpool::HasPool;

use crate::{
    codec::FrameCodec,
    composed::ComposedDecoder,
    delay::{DelayLevel, DelayReason, EncoderDelay},
    demuxer::Demuxer,
};

impl<D, C, S> ComposedDecoder<D, C, S>
where
    D: Demuxer,
    C: FrameCodec,
    S: HasPool<f32>,
{
    pub(in crate::composed) fn codec_delay_profile(&self) -> crate::delay::DelayProfile {
        let codec = self
            .codec
            .decoded_codec()
            .unwrap_or_else(|| self.demuxer.track_info().codec);
        crate::delay::DelayProfile {
            codec,
            sample_rate: self
                .codec
                .native_sample_rate()
                .unwrap_or(self.spec.sample_rate),
            decoder_frames: self.codec.decoder_algo_delay(codec),
        }
    }

    pub(in crate::composed) fn resolved_delay(&self) -> EncoderDelay {
        if let Some(delay) = self.encoder_delay {
            return delay;
        }
        let profile = self.codec_delay_profile();
        if let Some(declared) = self.demuxer.track_info().gapless {
            return EncoderDelay {
                frames: declared
                    .info
                    .leading_frames
                    .saturating_add(profile.decoder_frames),
                sample_rate: declared.rate,
                level: DelayLevel::Declared,
            };
        }
        EncoderDelay {
            frames: profile.table_frames(),
            sample_rate: profile.sample_rate,
            level: if profile.is_lossless() {
                DelayLevel::Lossless
            } else {
                DelayLevel::Profile {
                    reason: DelayReason::NoAnchor,
                }
            },
        }
    }
}
