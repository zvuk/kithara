use kithara_platform::{sync::Arc, time::Duration};
use kithara_signal::{AudioSpec, ChannelLayout};

use crate::{
    error::DecodeError,
    gapless::{GaplessInfo, GaplessTailCompensation},
};

/// Meaning of a decoder's declared duration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderDuration {
    /// Raw PCM span length before configured gapless trimming.
    RawLength(Duration),
    /// Logical media endpoint before configured trailing trimming.
    MediaEnd(Duration),
}

/// Decoder-owned per-track playback contract.
///
/// `#[non_exhaustive]` because callers construct it with
/// `..Default::default()` and the decoder may add further track-level facts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecoderTrackInfo {
    /// Gapless trim information applied by the engine pipeline.
    pub gapless: Option<GaplessInfo>,
    /// Fused sample-rate-conversion tail compensation.
    pub gapless_tail: Option<GaplessTailCompensation>,
}

/// Immutable decoder facts consumed when constructing a gapless trimmer.
///
/// This profile references the existing gapless contracts instead of copying
/// their frame counts into another source of truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct GaplessProfile {
    spec: AudioSpec,
    gapless: Option<GaplessInfo>,
    tail_compensation: Option<GaplessTailCompensation>,
}

impl GaplessProfile {
    #[must_use]
    pub const fn new(
        spec: AudioSpec,
        gapless: Option<GaplessInfo>,
        tail_compensation: Option<GaplessTailCompensation>,
    ) -> Self {
        Self {
            spec,
            gapless,
            tail_compensation,
        }
    }

    #[must_use]
    pub const fn gapless(self) -> Option<GaplessInfo> {
        self.gapless
    }

    #[must_use]
    pub const fn spec(self) -> AudioSpec {
        self.spec
    }

    #[must_use]
    pub const fn tail_compensation(self) -> Option<GaplessTailCompensation> {
        self.tail_compensation
    }
}

/// Optional audio track metadata.
///
/// Intentionally without `#[non_exhaustive]`: downstream fixtures and
/// processors construct this stable optional-field value with struct literals.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackMetadata {
    /// Album name.
    pub album: Option<String>,
    /// Album artist.
    pub album_artist: Option<String>,
    /// Artist name.
    pub artist: Option<String>,
    /// Album artwork bytes.
    pub artwork: Option<Arc<Vec<u8>>>,
    /// Media type of the embedded artwork.
    pub artwork_mime: Option<String>,
    /// Tempo in beats per minute.
    pub bpm: Option<f32>,
    /// Initial musical key.
    pub initial_key: Option<String>,
    /// Album `ReplayGain` in decibels.
    pub replaygain_album_gain_db: Option<f32>,
    /// Track `ReplayGain` in decibels.
    pub replaygain_track_gain_db: Option<f32>,
    /// Track title.
    pub title: Option<String>,
    /// Track number within the album.
    pub track_number: Option<u32>,
}

impl TrackMetadata {
    /// Fill unknown fields from another metadata snapshot, preserving every
    /// field already supplied by this snapshot. Artwork bytes and their media
    /// type are inherited together, only when this snapshot has no artwork.
    pub fn fill_missing_from(&mut self, missing: &Self) {
        self.album = self.album.take().or_else(|| missing.album.clone());
        self.artist = self.artist.take().or_else(|| missing.artist.clone());
        if self.artwork.is_none() {
            self.artwork = missing.artwork.clone();
            self.artwork_mime = missing
                .artwork
                .as_ref()
                .and(missing.artwork_mime.as_ref())
                .cloned();
        }
        self.album_artist = self
            .album_artist
            .take()
            .or_else(|| missing.album_artist.clone());
        self.track_number = self.track_number.or(missing.track_number);
        self.bpm = self.bpm.or(missing.bpm);
        self.initial_key = self
            .initial_key
            .take()
            .or_else(|| missing.initial_key.clone());
        self.replaygain_track_gain_db = self
            .replaygain_track_gain_db
            .or(missing.replaygain_track_gain_db);
        self.replaygain_album_gain_db = self
            .replaygain_album_gain_db
            .or(missing.replaygain_album_gain_db);
        self.title = self.title.take().or_else(|| missing.title.clone());
    }
}

pub(crate) fn checked_audio_spec(
    layout: ChannelLayout,
    sample_rate: u32,
    resource: &'static str,
) -> Result<AudioSpec, DecodeError> {
    let sample_rate = std::num::NonZeroU32::new(sample_rate)
        .ok_or(DecodeError::InvalidSampleRate { resource })?;
    let spec = AudioSpec::new(layout, sample_rate);
    spec.channel_count()?;
    Ok(spec)
}

/// Immutable original PCM geometry before a nonzero seek.
///
/// Position follows the decoder's physical output clock. The comparison basis
/// removes only the head gap reflected in that first position; wrappers retain
/// its exact time independently of codec modelling and later PTS gaps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PcmOrigin {
    position: Duration,
    comparison_base: Duration,
}

impl PcmOrigin {
    /// Captures physical position and its original content-comparison basis.
    #[must_use]
    pub const fn new(position: Duration, comparison_base: Duration) -> Self {
        Self {
            position,
            comparison_base,
        }
    }

    #[must_use]
    pub const fn comparison_base(self) -> Duration {
        self.comparison_base
    }

    #[must_use]
    pub const fn position(self) -> Duration {
        self.position
    }
}
