use std::{num::NonZeroU32, ops::Range};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_signal::ChannelLayout;
use rangemap::RangeSet;

use crate::{
    BlobError, LoudnessSummary, PassError, TrackAnalysis, analyzer::loudness::LoudnessAnalyzer,
    progress::LoudnessResume,
};

/// The loudness meter of a pass opened with loudness demand.
pub(crate) struct Slot(Option<LoudnessAnalyzer>);

impl Slot {
    pub(crate) fn new(rate: NonZeroU32, enabled: bool) -> Self {
        Self(enabled.then(|| LoudnessAnalyzer::new(rate)))
    }

    pub(crate) fn push<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        layout: ChannelLayout,
        range: Range<u64>,
        coverage: &RangeSet<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        self.0.as_mut().map_or(Ok(()), |meter| {
            meter.push(pools, pcm, layout, range, coverage)
        })
    }

    pub(crate) fn snapshot<S>(
        &self,
        pools: &PoolRegion<S>,
    ) -> Result<Option<LoudnessSummary>, BlobError>
    where
        S: HasPool<f32>,
    {
        self.0
            .as_ref()
            .map(|meter| meter.snapshot(pools))
            .transpose()
            .map(Option::flatten)
    }

    pub(crate) fn write_resume(&self) -> Option<Vec<u8>> {
        self.0.as_ref().map(LoudnessAnalyzer::write_resume)
    }

    pub(crate) fn restore(
        &mut self,
        resume: Option<LoudnessResume>,
        analysis: &TrackAnalysis,
    ) -> Result<(), BlobError> {
        super::restore(self.0.as_mut(), resume, |meter, resume| {
            resume.validate_snapshot(analysis)?;
            meter.restore(resume)
        })
    }
}
