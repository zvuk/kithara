use std::{num::NonZeroU32, ops::Range};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_signal::ChannelLayout;
use rangemap::RangeSet;
use sha2::{Digest, Sha256};

use super::meter::LoudnessAnalyzer;
use crate::{
    ActiveBounds, BlobError, LoudnessSummary, PassError, TrackAnalysis, progress::LoudnessResume,
};

/// The loudness meter of a pass opened with loudness demand.
pub(crate) struct Slot(Option<LoudnessAnalyzer>);

impl Slot {
    /// A meter when `summary` or `bounds` is requested; `summary` enables the
    /// gated loudness summary while `bounds` measures active bounds when no
    /// energy pass owns them.
    pub(crate) fn new(rate: NonZeroU32, summary: bool, bounds: bool) -> Self {
        Self((summary || bounds).then(|| {
            let mut meter = LoudnessAnalyzer::new(rate, bounds);
            meter.summary = summary;
            meter
        }))
    }

    pub(crate) fn with_local(mut self, rate: NonZeroU32, enabled: bool) -> Self {
        if enabled {
            let meter = self.0.get_or_insert_with(|| {
                let mut meter = LoudnessAnalyzer::new(rate, false);
                meter.summary = false;
                meter
            });
            meter.local = Some(super::local::LocalStream::new(rate));
        }
        self
    }

    pub(crate) fn local_snapshot(
        &self,
        end: Option<u64>,
    ) -> Result<Option<crate::LocalPeakRms>, BlobError> {
        self.0
            .as_ref()
            .map_or(Ok(None), |meter| meter.local_snapshot(end))
    }

    pub(crate) fn set_origin(&mut self, origin: u64, skip_to: Option<u64>) {
        if let Some(local) = self.0.as_mut().and_then(|meter| meter.local.as_mut()) {
            local.set_origin(origin, skip_to);
        }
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
        super::super::restore(self.0.as_mut(), resume, |meter, resume| {
            resume.validate_snapshot(analysis)?;
            meter.restore(resume)?;
            if meter.local_snapshot(None)?.as_ref() != analysis.local_peak_rms()
                || meter.weighted_snapshot()?.as_ref() != analysis.weighted_loudness()
            {
                return Err(BlobError::Corrupt);
            }
            Ok(())
        })
    }

    pub(crate) fn snapshot<S>(
        &self,
        pools: &PoolRegion<S>,
        finalized: Option<u64>,
    ) -> Result<Option<LoudnessSummary>, BlobError>
    where
        S: HasPool<f32>,
    {
        self.0
            .as_ref()
            .map(|meter| meter.snapshot(pools, finalized))
            .transpose()
            .map(Option::flatten)
    }

    pub(crate) fn with_weighted(mut self, preparation: Option<crate::WeightedPreparation>) -> Self {
        if let Some((meter, preparation)) = self.0.as_mut().zip(preparation) {
            meter.prepare_weighted(preparation);
        }
        self
    }

    delegate::delegate! {
        to self.0 {
            #[expr($.and_then(LoudnessAnalyzer::ordered_next))]
            #[call(as_ref)]
            pub(crate) fn ordered_next(&self) -> Option<u64>;
            #[expr($.and_then(LoudnessAnalyzer::weighted_next))]
            #[call(as_ref)]
            pub(crate) fn weighted_next(&self) -> Option<u64>;
            #[expr($.map_or(Ok(None), LoudnessAnalyzer::weighted_snapshot))]
            #[call(as_ref)]
            pub(crate) fn weighted_snapshot(&self) -> Result<Option<crate::WeightedLoudness>, BlobError>;
            #[expr($.map(LoudnessAnalyzer::write_resume))]
            #[call(as_ref)]
            pub(crate) fn write_resume(&self) -> Option<Vec<u8>>;
        }
    }

    pub(crate) fn needs_weighted(&self, range: &Range<u64>) -> bool {
        self.0
            .as_ref()
            .is_some_and(|meter| meter.needs_weighted(range))
    }

    pub(crate) fn validate_input(&self, pcm: &[f32], range: &Range<u64>) -> Result<(), PassError> {
        self.0
            .as_ref()
            .map_or(Ok(()), |meter| meter.validate_input(pcm, range))
    }
}

/// Preparation geometry participates in the immutable weighted measurement identity.
pub(crate) fn cache_tag(preparation: Option<&crate::WeightedPreparation>) -> Option<String> {
    let preparation = preparation?;
    let mut digest = Sha256::new();
    digest.update(preparation.revision().to_le_bytes());
    for range in preparation.bars() {
        digest.update(range.start.to_le_bytes());
        digest.update(range.end.to_le_bytes());
    }
    let digest = digest.finalize();
    let identity = u64::from_le_bytes(std::array::from_fn(|index| digest[index]));
    Some(format!("k:deman:zero:3s:100ms:v1:{identity:016x}"))
}
