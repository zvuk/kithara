use std::{collections::BTreeMap, num::NonZeroU32};

use kithara_platform::sync::Mutex;
use kithara_stream::AudioCodec;

use crate::{DecodeResult, Decoder};

/// Decoded profile, backend delay and clock rebase in the native PCM clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DelayProfile {
    pub codec: AudioCodec,
    pub sample_rate: NonZeroU32,
    pub decoder_frames: u64,
    pub rebase_frames: u64,
}

impl DelayProfile {
    /// Whether this decoded profile is an exact zero-delay anchor.
    #[must_use]
    pub const fn is_lossless(self) -> bool {
        matches!(
            self.codec,
            AudioCodec::Flac | AudioCodec::Alac | AudioCodec::Pcm | AudioCodec::Ape
        )
    }

    /// Reference encoder bound in this profile's decoded clock.
    #[must_use]
    pub const fn table_frames(self) -> Option<u64> {
        let encoder: u64 = match self.codec {
            AudioCodec::AacLc => 2_112,
            AudioCodec::AacHe => 4_224,
            AudioCodec::AacHeV2 => 6_144,
            AudioCodec::Mp3 => 576,
            AudioCodec::Opus => 312,
            AudioCodec::Flac | AudioCodec::Alac | AudioCodec::Pcm | AudioCodec::Ape => 0,
            _ => return None,
        };
        Some(encoder.saturating_add(self.decoder_frames))
    }
}

/// Why a comparison could not establish an encoder delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DelayReason {
    NoAnchor,
    SilentHead,
    DifferentRates,
    ShortHead,
    Uncorrelated,
    OutsideBound,
    /// Candidate metadata could not be completed; this says nothing about absence.
    DiscoveryIncomplete {
        variant: usize,
        cause: DiscoveryFailure,
    },
}

/// Evidence that prevented completing candidate discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiscoveryFailure {
    MetadataUnavailable,
    ReaderUnavailable,
    OpenFailed,
    HeadFailed,
}

/// Evidence that fixed a variant's content zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DelayLevel {
    Declared,
    Lossless,
    Measured { anchor: usize },
    Profile { reason: DelayReason },
}

/// One settled encoder delay in its original reference clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncoderDelay {
    pub frames: u64,
    pub sample_rate: NonZeroU32,
    pub level: DelayLevel,
}

/// Write-once variant resolutions owned by one track.
#[derive(Default, derive_more::Debug)]
#[non_exhaustive]
pub struct EncoderDelays {
    #[debug(skip)]
    variants: Mutex<BTreeMap<usize, Resolution>>,
}

#[derive(Clone, Copy)]
enum Resolution {
    PendingProfile(DelayReason),
    Settled(EncoderDelay),
}

impl EncoderDelays {
    pub(super) fn defer_profile(
        &self,
        variant: usize,
        reason: DelayReason,
    ) -> Option<EncoderDelay> {
        let mut variants = self.variants.lock();
        match variants
            .entry(variant)
            .or_insert(Resolution::PendingProfile(reason))
        {
            Resolution::Settled(delay) => Some(*delay),
            Resolution::PendingProfile(_) => None,
        }
    }

    #[must_use]
    pub fn get(&self, variant: usize) -> Option<EncoderDelay> {
        self.variants
            .lock()
            .get(&variant)
            .and_then(|state| match state {
                Resolution::Settled(delay) => Some(*delay),
                Resolution::PendingProfile(_) => None,
            })
    }

    pub(super) fn pending_profile(&self, variant: usize) -> Option<DelayReason> {
        self.variants
            .lock()
            .get(&variant)
            .and_then(|state| match state {
                Resolution::PendingProfile(reason) => Some(*reason),
                Resolution::Settled(_) => None,
            })
    }

    /// Retain the first audible decision, including incomplete discovery.
    pub(super) fn settle(&self, variant: usize, delay: EncoderDelay) -> EncoderDelay {
        match self
            .variants
            .lock()
            .entry(variant)
            .or_insert(Resolution::Settled(delay))
        {
            Resolution::Settled(saved) => *saved,
            state @ Resolution::PendingProfile(_) => {
                *state = Resolution::Settled(delay);
                delay
            }
        }
    }

    /// Apply a settled delay or settle a prepared profile.
    ///
    /// Reports whether the record or the decoder's gapless presentation changed.
    ///
    /// # Errors
    /// Returns presentation errors without replacing a pending decode failure.
    pub fn settle_prepared(&self, decoder: &mut dyn Decoder, variant: usize) -> DecodeResult<bool> {
        let state = self.variants.lock().get(&variant).copied();
        let (delay, newly_settled) = match state {
            Some(Resolution::Settled(saved)) => (saved, false),
            Some(Resolution::PendingProfile(reason)) => {
                let Some(mut delay) = decoder.prepared_encoder_delay() else {
                    return Ok(false);
                };
                if !matches!(delay.level, DelayLevel::Declared | DelayLevel::Lossless) {
                    delay.level = DelayLevel::Profile { reason };
                }
                (self.settle(variant, delay), true)
            }
            None => return Ok(false),
        };
        let previous = (
            decoder.encoder_delay(),
            decoder.gapless_profile(None),
            decoder.media_origin(),
        );
        decoder.set_encoder_delay(delay)?;
        Ok(newly_settled
            || previous
                != (
                    decoder.encoder_delay(),
                    decoder.gapless_profile(None),
                    decoder.media_origin(),
                ))
    }
}
