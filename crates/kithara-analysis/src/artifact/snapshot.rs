use std::ops::Range;

use num_traits::cast::ToPrimitive;

use crate::{
    BeatArtifact,
    artifact::{PeriodWitness, percussion::PercussionObservations},
};

/// Whether a beat artifact can still change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum BeatState {
    Provisional,
    Final,
}

/// Interior synthetic seam ordinal recorded in [`BeatEvidence`].
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct InferredSeam(i64);

impl InferredSeam {
    pub(crate) const fn new(ordinal: i64) -> Self {
        Self(ordinal)
    }

    pub(crate) const fn ordinal(self) -> i64 {
        self.0
    }
}

/// Immutable projection provenance stored alongside a [`BeatSnapshot`].
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct BeatEvidence {
    #[field(get, deref = "[Range<i64>]", vis = "pub(crate)")]
    extrapolated: Vec<Range<i64>>,
    #[field(get, deref = "[InferredSeam]", vis = "pub(crate)")]
    inferred_seams: Vec<InferredSeam>,
    period_witness: Option<PeriodWitness>,
    /// Ordinal of the first published beat of the stretch that states the grid
    /// tempo. The support lattice is read from that beat, because a published
    /// time alone cannot say which stretch placed it.
    #[field(get, copy, vis = "pub(crate)")]
    anchor: Option<i64>,
}

impl BeatEvidence {
    pub(crate) const fn new(
        extrapolated: Vec<Range<i64>>,
        period_witness: Option<PeriodWitness>,
        anchor: Option<i64>,
    ) -> Self {
        Self {
            extrapolated,
            period_witness,
            anchor,
            inferred_seams: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.extrapolated.is_empty()
            && self.inferred_seams.is_empty()
            && self.period_witness.is_none()
            && self.anchor.is_none()
    }

    pub(crate) fn is_extrapolated(&self, ordinal: i64) -> bool {
        self.extrapolated
            .iter()
            .any(|range| range.contains(&ordinal))
            || self
                .inferred_seams
                .binary_search(&InferredSeam::new(ordinal))
                .is_ok()
    }

    pub(crate) const fn period_witness(&self) -> Option<&PeriodWitness> {
        self.period_witness.as_ref()
    }

    pub(crate) fn with_inferred_seams(mut self, mut inferred_seams: Vec<InferredSeam>) -> Self {
        inferred_seams.sort_unstable();
        inferred_seams.dedup();
        self.inferred_seams = inferred_seams;
        self
    }
}

/// The beat artifact of one snapshot.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
#[non_exhaustive]
pub struct BeatSnapshot {
    artifact: BeatArtifact,
    unanalysed: Vec<Range<u64>>,
    #[field(set(chain = false), vis = "pub(crate)")]
    observations: Option<PercussionObservations>,
    #[field(set(chain = false), vis = "pub(crate)")]
    evidence: Option<BeatEvidence>,
    confidence: Option<f32>,
    state: BeatState,
}

impl BeatSnapshot {
    #[must_use]
    pub fn new(artifact: BeatArtifact, state: BeatState, unanalysed: Vec<Range<u64>>) -> Self {
        Self {
            confidence: artifact_confidence(&artifact),
            artifact,
            unanalysed,
            observations: None,
            evidence: None,
            state,
        }
    }

    #[must_use]
    pub const fn artifact(&self) -> &BeatArtifact {
        &self.artifact
    }

    /// Mean confidence over the markers the detector reported.
    /// `None` when it reported none, since zero is a different answer.
    /// Independent of [`state`](Self::state).
    #[must_use]
    pub const fn confidence(&self) -> Option<f32> {
        self.confidence
    }

    pub(crate) const fn evidence(&self) -> Option<&BeatEvidence> {
        self.evidence.as_ref()
    }

    /// Immutable sparse percussion observations extracted during the beat pass.
    #[must_use]
    pub const fn observations(&self) -> Option<&PercussionObservations> {
        self.observations.as_ref()
    }

    /// Derived percussion period witness confirming the published tempo.
    #[must_use]
    pub fn period_witness(&self) -> Option<&PeriodWitness> {
        self.evidence
            .as_ref()
            .and_then(BeatEvidence::period_witness)
    }

    #[must_use]
    pub const fn state(&self) -> BeatState {
        self.state
    }

    /// Source ranges the pass could not analyse, so the artifact claims nothing
    /// about them.
    #[must_use]
    pub fn unanalysed(&self) -> &[Range<u64>] {
        &self.unanalysed
    }
}

fn artifact_confidence(artifact: &BeatArtifact) -> Option<f32> {
    let mut sum = 0.0_f64;
    let mut count = 0_u32;
    for confidence in artifact
        .beat_confidence()
        .iter()
        .chain(artifact.downbeat_confidence().iter())
        .flatten()
    {
        sum += f64::from(*confidence);
        count = count.saturating_add(1);
    }
    if count == 0 {
        return None;
    }
    (sum / f64::from(count)).to_f32()
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{BeatSnapshot, BeatState};
    use crate::BeatArtifact;

    fn snapshot(beats: Vec<(u64, Option<f32>)>, state: BeatState) -> BeatSnapshot {
        BeatSnapshot::new(
            BeatArtifact::new(120.0, beats, Vec::new()),
            state,
            Vec::new(),
        )
    }

    #[kithara::test(native)]
    fn an_artifact_reports_the_mean_of_what_was_detected() {
        let snapshot = snapshot(
            vec![(0, Some(0.4)), (100, Some(0.8)), (200, None)],
            BeatState::Provisional,
        );

        let confidence = snapshot.confidence().expect("detected markers average");
        assert!(
            (confidence - 0.6).abs() < 1e-6,
            "the extrapolated marker is not averaged in: {confidence}"
        );
    }

    #[kithara::test(native)]
    fn an_artifact_with_nothing_detected_reports_nothing() {
        assert_eq!(
            snapshot(vec![(0, None), (100, None)], BeatState::Provisional).confidence(),
            None,
            "an artifact built entirely by extrapolation claims nothing"
        );
        assert_eq!(
            snapshot(Vec::new(), BeatState::Final).confidence(),
            None,
            "an empty artifact claims nothing"
        );
    }

    #[kithara::test(native)]
    fn a_final_grid_of_weak_markers_is_less_sure_than_a_provisional_strong_one() {
        let weak = snapshot(vec![(0, Some(0.2)), (100, Some(0.3))], BeatState::Final);
        let strong = snapshot(
            vec![(0, Some(0.9)), (100, Some(0.95))],
            BeatState::Provisional,
        );

        assert_eq!(weak.state(), BeatState::Final);
        assert_eq!(strong.state(), BeatState::Provisional);
        assert!(
            weak.confidence() < strong.confidence(),
            "confidence follows the markers, not the state"
        );
    }
}
