use std::num::NonZeroU32;

use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, ChannelLayout};
use thiserror::Error;

use super::schema::{self, AnalysisDocument, JsonBounds};
use crate::{ActiveBounds, BlobError, MusicalKey, TrackAnalysis, consts};

bitflags::bitflags! {
    /// Select JSON artifacts independently of analyzer features.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct JsonFields: u8 {
        const GRID = 1 << 0;
        const KEY = 1 << 1;
        const ENERGY = 1 << 2;
        const LOUDNESS = 1 << 3;
        const BOUNDS = 1 << 4;
        const WAVEFORM = 1 << 5;
        /// Include source identity, timing and analyzer tags.
        const PROVENANCE = 1 << 6;
        const BEAT_CONFIDENCE = 1 << 7;
    }
}

/// A JSON syntax, version, artifact or allocation error.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AnalysisJsonError {
    #[error("expected analysis version {expected}, found {found}")]
    Version { expected: u32, found: u32 },
    #[error("analysis document exceeds the size limit")]
    TooLarge,
    #[error("invalid analysis field: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Artifact(#[from] BlobError),
    #[error(transparent)]
    Grid(#[from] crate::BeatGridError),
}

/// Facts that have no frame-addressed equivalent in a local snapshot.
#[derive(Clone, Debug)]
pub(crate) struct Metadata {
    pub(super) origin: Option<f64>,
    pub(super) duration: Option<f64>,
    pub(crate) complete: Option<bool>,
    pub(super) bounds: Option<JsonBounds>,
    pub(super) unscored_key: Option<MusicalKey>,
    pub(crate) horizon: u64,
    pub(super) has_id: bool,
    pub(super) has_missing: bool,
    pub(super) has_tags: bool,
    pub(super) has_revision: bool,
    pub(super) has_settled: bool,
    pub(super) has_frontier: bool,
}

impl TrackAnalysis {
    /// Read a compact v1 document. Time-only snapshots can omit the source rate.
    ///
    /// # Errors
    /// Rejects malformed, oversized or inconsistent documents and unsupported versions.
    pub fn from_json(input: &str) -> Result<TrackAnalysis<Option<NonZeroU32>>, AnalysisJsonError> {
        if input.len() > consts::MAX_DECODED_ANALYSIS_BYTES {
            return Err(AnalysisJsonError::TooLarge);
        }
        super::preflight::check(input)?;
        let mut reader = serde_json::Deserializer::from_str(input);
        let document: AnalysisDocument<'_> = schema::object(&mut reader)?;
        reader.end()?;
        document.snapshot()
    }
}

impl<Rate: Copy + Into<Option<NonZeroU32>>> TrackAnalysis<Rate> {
    /// Return the declared media duration, in seconds.
    #[must_use]
    pub fn duration_seconds(&self) -> Option<f64> {
        if let Some(metadata) = &self.document {
            return metadata.duration;
        }
        let rate = self.source_sample_rate().into()?;
        let source = clock(rate).duration_for(self.extent()?).ok()?;
        source
            .checked_sub(self.media_origin().unwrap_or_default())
            .map(|d| d.as_secs_f64())
    }

    /// The musical key, including keys without a correlation score.
    #[must_use]
    pub fn musical_key(&self) -> Option<MusicalKey> {
        self.key().map(|estimate| estimate.key()).or_else(|| {
            self.document
                .as_ref()
                .and_then(|metadata| metadata.unscored_key)
        })
    }

    /// First and last active source seconds and the threshold in dBFS.
    #[must_use]
    pub fn sound_bounds_seconds(&self) -> Option<(f64, f64, f32)> {
        if let Some(metadata) = &self.document {
            let bounds = metadata.bounds?;
            return Some((bounds.first_sound, bounds.last_sound, bounds.threshold_dbfs));
        }
        let bounds = self.active_bounds()?;
        let spec = clock(self.source_sample_rate().into()?);
        Some((
            spec.duration_for(bounds.first_sound_frame())
                .ok()?
                .as_secs_f64(),
            spec.duration_for(bounds.last_sound_frame())
                .ok()?
                .as_secs_f64(),
            bounds.threshold_dbfs(),
        ))
    }

    /// Encode the selected v1 artifacts. Use [`JsonFields::all`] for a full document.
    /// Frame artifacts retain their clock and coverage even without provenance.
    /// Raw detector output stays in the archive.
    ///
    /// # Errors
    /// Rejects invalid geometry and artifacts outside the v1 representation or limits.
    pub fn to_json(&self, fields: JsonFields) -> Result<String, AnalysisJsonError> {
        let document = AnalysisDocument::encode(self, fields)?;
        let json = serde_json::to_string(&document)?;
        if json.len() > consts::MAX_DECODED_ANALYSIS_BYTES {
            return Err(AnalysisJsonError::TooLarge);
        }
        Ok(json)
    }
}

fn clock(rate: NonZeroU32) -> AudioSpec {
    AudioSpec::new(ChannelLayout::unspecified(1), rate)
}

pub(super) fn timestamp(seconds: f64) -> Result<Duration, AnalysisJsonError> {
    Duration::try_from_secs_f64(seconds).map_err(|_| AnalysisJsonError::Invalid("time"))
}

impl JsonBounds {
    pub(super) fn frames(self, rate: NonZeroU32) -> Result<ActiveBounds, AnalysisJsonError> {
        let frame = |seconds| {
            clock(rate)
                .frame_at(timestamp(seconds)?)
                .map_err(|_| AnalysisJsonError::Invalid("bounds"))
        };
        Ok(ActiveBounds::new(
            frame(self.first_sound)?,
            frame(self.last_sound)?,
            self.threshold_dbfs,
        )?)
    }
}
