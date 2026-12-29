use std::num::NonZeroU32;

use kithara_bufpool::HasPool;
use kithara_stream::AudioCodec;

use crate::{
    codec::FrameCodec,
    composed::ComposedDecoder,
    delay::{DelayLevel, DelayReason, EncoderDelay},
    demuxer::Demuxer,
};

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: crate::composed::state::PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    pub(in crate::composed) fn codec_delay_profile(&self) -> Option<crate::delay::DelayProfile> {
        let codec = self.codec_kind();
        let sample_rate = self.codec_sample_rate();
        Some(crate::delay::DelayProfile {
            codec,
            sample_rate,
            decoder_frames: self.codec.decoder_algo_delay(codec),
            rebase_frames: self
                .spec
                .with_sample_rate(sample_rate)
                .frame_at(self.codec.media_time_rebase()?)
                .ok()?,
        })
    }

    pub(in crate::composed) fn codec_kind(&self) -> AudioCodec {
        self.codec
            .decoded_codec()
            .unwrap_or_else(|| self.demuxer.track_info().codec)
    }

    pub(in crate::composed) fn codec_sample_rate(&self) -> NonZeroU32 {
        self.codec
            .native_sample_rate()
            .unwrap_or(self.spec.sample_rate)
    }

    pub(in crate::composed) fn resolved_delay(&self) -> Option<EncoderDelay> {
        if let Some(delay) = self.encoder_delay {
            return Some(delay);
        }
        let profile = self.codec_delay_profile()?;
        if let Some(declared) = self.demuxer.track_info().gapless {
            let backend = kithara_signal::rescale_frame_round(
                profile.decoder_frames,
                profile.sample_rate,
                declared.rate,
            )?;
            return Some(EncoderDelay {
                frames: declared.info.leading_frames.checked_add(backend)?,
                sample_rate: declared.rate,
                level: DelayLevel::Declared,
            });
        }
        Some(EncoderDelay {
            frames: profile.table_frames()?,
            sample_rate: profile.sample_rate,
            level: if profile.is_lossless() {
                DelayLevel::Lossless
            } else {
                DelayLevel::Profile {
                    reason: DelayReason::NoAnchor,
                }
            },
        })
    }
}
