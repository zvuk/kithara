use std::{num::NonZeroU32, ops::Range};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_signal::ChannelLayout;
use rangemap::RangeSet;

use crate::{
    ActiveBounds, BlobError, LoudnessSummary, PassError, TrackAnalysis,
    analyzer::loudness::LoudnessAnalyzer, progress::LoudnessResume,
};

/// The loudness meter of a pass opened with loudness demand.
pub(crate) struct Slot(Option<LoudnessAnalyzer>);

impl Slot {
    /// A meter when `enabled`; it measures the active bounds when `bounds`
    /// holds, that is when no energy pass owns them.
    pub(crate) fn new(rate: NonZeroU32, enabled: bool, bounds: bool) -> Self {
        Self(enabled.then(|| LoudnessAnalyzer::new(rate, bounds)))
    }

    pub(crate) fn accepts(&self, layout: ChannelLayout) -> bool {
        self.0.as_ref().is_none_or(|meter| meter.accepts(layout))
    }

    pub(crate) fn bounds(&self) -> Result<Option<ActiveBounds>, BlobError> {
        self.0
            .as_ref()
            .map_or(Ok(None), LoudnessAnalyzer::active_bounds)
    }

    pub(crate) fn latch(&mut self, layout: ChannelLayout) {
        if let Some(meter) = &mut self.0 {
            meter.latch(layout);
        }
    }

    pub(crate) fn push<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        range: Range<u64>,
        coverage: &RangeSet<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        self.0
            .as_mut()
            .map_or(Ok(()), |meter| meter.push(pools, pcm, range, coverage))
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
}
