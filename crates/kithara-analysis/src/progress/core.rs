use std::num::NonZeroU64;

use super::{AnalysisResume, ResumeShape, ResumeState};
use crate::{BlobError, TrackAnalysis};

/// One atomic analysis publication and the opaque state needed to continue it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AnalysisProgress {
    resume: Option<AnalysisResume>,
    analysis: TrackAnalysis,
}

impl AnalysisProgress {
    pub(crate) const fn new(analysis: TrackAnalysis, resume: Option<AnalysisResume>) -> Self {
        Self { resume, analysis }
    }

    /// Renderable analysis snapshot, kept separate from the potentially large
    /// resume payload so UI state can clone only this value.
    #[must_use]
    pub const fn analysis(&self) -> &TrackAnalysis {
        &self.analysis
    }

    pub(crate) fn decode_resume(&self) -> Result<Option<ResumeState>, BlobError> {
        self.validate_resume()?;
        self.resume.as_ref().map(AnalysisResume::decode).transpose()
    }

    pub(crate) fn validate_resume(&self) -> Result<(), BlobError> {
        match (self.analysis.is_settled(), &self.resume) {
            (true, None) | (false, Some(_)) => Ok(()),
            (true, Some(_)) | (false, None) => Err(BlobError::Corrupt),
        }
    }

    delegate::delegate! {
        to self.resume {
            /// Whether this publication contains validated analyzer state that can be
            /// resumed without decoding its covered source ranges again.
            #[must_use]
            #[call(is_some)]
            pub const fn is_resumable(&self) -> bool;
            #[call(as_ref)]
            pub(crate) const fn resume(&self) -> Option<&AnalysisResume>;
            #[expr($.map(AnalysisResume::meta))]
            #[call(as_ref)]
            pub(crate) fn resume_meta(&self) -> Option<(NonZeroU64, ResumeShape)>;
        }
    }
}

impl TryFrom<TrackAnalysis> for AnalysisProgress {
    type Error = BlobError;

    fn try_from(analysis: TrackAnalysis) -> Result<Self, Self::Error> {
        if !analysis.is_settled() {
            return Err(BlobError::Corrupt);
        }
        Ok(Self::new(analysis, None))
    }
}

impl From<AnalysisProgress> for TrackAnalysis {
    fn from(progress: AnalysisProgress) -> Self {
        progress.analysis
    }
}
