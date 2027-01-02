use std::{num::NonZeroU32, ops::Range};

use bon::Builder;
use kithara_beat::BeatGridModel;
use kithara_key::KeyEstimate;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_signal::FrameCoverage;
use rangemap::RangeSet;
use tracing::debug;

use super::{fingerprint::AnalysisFingerprint, local::LocalPeakRms, snapshot::BeatSnapshot};
use crate::{ActiveBounds, EnergyMap, LoudnessSummary, Waveform, WeightedLoudness};

/// Opaque identity the caller opens a pass with, echoed on every snapshot and
/// never interpreted here: track identity belongs to the caller.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AnalysisToken(Arc<str>);

impl AnalysisToken {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for AnalysisToken {
    fn from(token: &str) -> Self {
        Self(Arc::from(token))
    }
}

impl From<String> for AnalysisToken {
    fn from(token: String) -> Self {
        Self(Arc::from(token))
    }
}

/// One publication of an analysis pass is self-contained. A consumer holding
/// only this can render the waveform and place source-timeline markers. It
/// can also tell how much of the track the publication covers.
/// Analyzer and binary snapshots have a known rate. JSON snapshots use
/// `Option<NonZeroU32>` because musical metadata can omit the source clock.
#[derive(Builder, Clone, Debug)]
#[builder(state_mod(vis = "pub"), finish_fn(name = build_snapshot, vis = "pub(crate)"))]
#[non_exhaustive]
pub struct TrackAnalysis<Rate = NonZeroU32> {
    #[builder(default)]
    fingerprint: AnalysisFingerprint,
    token: AnalysisToken,
    source_sample_rate: Rate,
    #[builder(skip)]
    pub(crate) document: Option<Box<crate::json::Metadata>>,
    /// Raw source position of canonical track-media zero, absent when unmapped.
    media_origin: Option<Duration>,
    /// The synchronization geometry stated by this immutable publication.
    grid: Option<BeatGridModel>,
    grid_confidence: Option<f32>,
    beat: Option<BeatSnapshot>,
    extent: Option<u64>,
    waveform: Option<Waveform>,
    key: Option<KeyEstimate>,
    energy: Option<EnergyMap>,
    loudness: Option<LoudnessSummary>,
    weighted_loudness: Option<WeightedLoudness>,
    local_peak_rms: Option<LocalPeakRms>,
    active_bounds: Option<ActiveBounds>,
    #[builder(default)]
    coverage: RangeSet<u64>,
    #[builder(default)]
    settled: bool,
    revision: u64,
}

impl<Rate: Copy> TrackAnalysis<Rate> {
    #[must_use]
    pub const fn active_bounds(&self) -> Option<ActiveBounds> {
        self.active_bounds
    }

    #[must_use]
    pub const fn beat(&self) -> Option<&BeatSnapshot> {
        self.beat.as_ref()
    }

    #[must_use]
    pub const fn coverage(&self) -> &RangeSet<u64> {
        &self.coverage
    }

    #[must_use]
    pub const fn energy(&self) -> Option<&EnergyMap> {
        self.energy.as_ref()
    }

    /// Source length in frames, when the pass knows it.
    #[must_use]
    pub const fn extent(&self) -> Option<u64> {
        self.extent
    }

    #[must_use]
    pub const fn fingerprint(&self) -> &AnalysisFingerprint {
        &self.fingerprint
    }

    /// The beat grid of this publication in media seconds, shared with the
    /// server-side contract. `None` when the pass proved no tempo; the reason
    /// is traced, since a consumer can only follow a grid or not.
    #[must_use]
    pub fn grid(&self) -> Option<&BeatGridModel> {
        self.grid.as_ref()
    }

    /// Confidence carried by the published grid, independent of raw markers.
    #[must_use]
    pub const fn grid_confidence(&self) -> Option<f32> {
        self.grid_confidence
    }

    /// Whether the whole known extent sits in one covered run.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        if let Some(complete) = self.document.as_ref().and_then(|doc| doc.complete) {
            return complete;
        }
        self.extent.is_some_and(|extent| {
            self.coverage.covers(&(0..extent))
                && self
                    .weighted_loudness
                    .as_ref()
                    .is_none_or(|weighted| weighted.covered_frames() >= extent)
        })
    }

    /// Whether the pass ran out of positions the source can deliver. A gap
    /// that stays is one no read could fill: a seek that lands elsewhere, a
    /// head the decoder cannot deliver. A pass its reader cut short is not
    /// settled.
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        self.settled
    }

    /// The measured key and correlation, final once the snapshot is settled.
    /// Use [`Self::musical_key`] for delivered keys without a score.
    #[must_use]
    pub const fn key(&self) -> Option<KeyEstimate> {
        self.key
    }

    /// Unweighted local peak and RMS blocks on the processed clock.
    #[must_use]
    pub const fn local_peak_rms(&self) -> Option<&LocalPeakRms> {
        self.local_peak_rms.as_ref()
    }

    #[must_use]
    pub const fn loudness(&self) -> Option<LoudnessSummary> {
        self.loudness
    }

    /// Raw source position of canonical track-media zero, when mapped.
    #[must_use]
    pub const fn media_origin(&self) -> Option<Duration> {
        self.media_origin
    }

    /// Source ranges no producer covered, derived from the coverage rather
    /// than recorded. The horizon is the extent when known and the covered
    /// frontier until then, as [`source_frames`](Self::source_frames) uses.
    #[must_use]
    pub fn missing(&self) -> Vec<Range<u64>> {
        self.coverage.gaps(&(0..self.source_frames())).collect()
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// The denominator that turns an artifact frame into a fraction is the
    /// extent when known, else the covered frontier. That is the same "what
    /// is known to exist" rule [`missing`](Self::missing) uses. Counting
    /// covered frames would put a marker past the end of a coverage set
    /// spread over the source rather than grown from its start.
    #[must_use]
    pub fn source_frames(&self) -> u64 {
        self.extent
            .or_else(|| self.document.as_ref().map(|doc| doc.horizon))
            .unwrap_or_else(|| self.coverage.frontier())
    }

    #[must_use]
    pub const fn source_sample_rate(&self) -> Rate {
        self.source_sample_rate
    }

    #[must_use]
    pub const fn token(&self) -> &AnalysisToken {
        &self.token
    }

    #[must_use]
    pub const fn waveform(&self) -> Option<&Waveform> {
        self.waveform.as_ref()
    }

    /// Native-rate `DeMan` bars and un-gated 3 s windows.
    #[must_use]
    pub const fn weighted_loudness(&self) -> Option<&WeightedLoudness> {
        self.weighted_loudness.as_ref()
    }
}

impl<State: track_analysis_builder::IsComplete> TrackAnalysisBuilder<NonZeroU32, State> {
    /// Publish the supplied grid, or derive it once from the pass's markers.
    #[must_use]
    pub fn build(self) -> TrackAnalysis {
        let mut snapshot = self.build_snapshot();
        if let Some(beat) = &mut snapshot.beat {
            beat.set_evidence(None);
        }
        if snapshot.grid.is_none() && snapshot.beat.is_some() {
            match super::project(&snapshot) {
                Ok(projected) => {
                    snapshot.grid = Some(projected.grid);
                    if let Some(beat) = &mut snapshot.beat {
                        beat.set_evidence(Some(projected.evidence));
                    }
                    if snapshot.grid_confidence.is_none() {
                        snapshot.grid_confidence =
                            snapshot.beat().and_then(BeatSnapshot::confidence);
                    }
                }
                Err(error) => {
                    debug!(%error, revision = snapshot.revision, "analysis states no beat grid");
                }
            }
        }
        snapshot
    }
}

impl From<TrackAnalysis> for TrackAnalysis<Option<NonZeroU32>> {
    fn from(analysis: TrackAnalysis) -> Self {
        Self {
            fingerprint: analysis.fingerprint,
            token: analysis.token,
            source_sample_rate: Some(analysis.source_sample_rate),
            document: analysis.document,
            media_origin: analysis.media_origin,
            grid: analysis.grid,
            grid_confidence: analysis.grid_confidence,
            beat: analysis.beat,
            extent: analysis.extent,
            waveform: analysis.waveform,
            key: analysis.key,
            energy: analysis.energy,
            loudness: analysis.loudness,
            weighted_loudness: analysis.weighted_loudness,
            local_peak_rms: analysis.local_peak_rms,
            active_bounds: analysis.active_bounds,
            coverage: analysis.coverage,
            settled: analysis.settled,
            revision: analysis.revision,
        }
    }
}
