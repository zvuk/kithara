use std::{collections::BTreeMap, num::NonZeroU32};

use kithara_stream::AudioCodec;

/// Decoded profile and backend delay, before any output resampling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DelayProfile {
    pub codec: AudioCodec,
    pub sample_rate: NonZeroU32,
    pub decoder_frames: u64,
}

impl DelayProfile {
    /// Reference encoder bound in this profile's decoded clock.
    #[must_use]
    pub const fn table_frames(self) -> u64 {
        let encoder: u64 = match self.codec {
            AudioCodec::AacLc => 2_112,
            AudioCodec::AacHe => 4_224,
            AudioCodec::AacHeV2 => 6_144,
            AudioCodec::Mp3 => 576,
            AudioCodec::Opus => 312,
            _ => 0,
        };
        encoder.saturating_add(self.decoder_frames)
    }

    /// Whether this decoded profile is an exact zero-delay anchor.
    #[must_use]
    pub const fn is_lossless(self) -> bool {
        matches!(
            self.codec,
            AudioCodec::Flac | AudioCodec::Alac | AudioCodec::Pcm | AudioCodec::Ape
        )
    }
}

/// Why a comparison could not establish an encoder delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
pub enum DiscoveryFailure {
    MetadataUnavailable,
    ReaderUnavailable,
    OpenFailed,
    HeadFailed,
}

/// Evidence that fixed a variant's content zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayLevel {
    Declared,
    Lossless,
    Measured { anchor: usize },
    Profile { reason: DelayReason },
}

/// One settled encoder delay in its original reference clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderDelay {
    pub frames: u64,
    pub sample_rate: NonZeroU32,
    pub level: DelayLevel,
}

/// Write-once variant resolutions owned by one track.
#[derive(Debug, Default)]
pub struct EncoderDelays {
    variants: BTreeMap<usize, EncoderDelay>,
}

impl EncoderDelays {
    #[must_use]
    pub fn get(&self, variant: usize) -> Option<EncoderDelay> {
        self.variants.get(&variant).copied()
    }

    /// Retain the first audible decision, including incomplete discovery.
    pub(super) fn settle(&mut self, variant: usize, delay: EncoderDelay) -> EncoderDelay {
        *self.variants.entry(variant).or_insert(delay)
    }
}
