use std::{convert::Infallible, num::NonZeroU32, ops::Range};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_signal::ChannelLayout;
use rangemap::RangeSet;

use crate::{
    ActiveBounds, BlobError, LoudnessSummary, PassError, TrackAnalysis, progress::LoudnessResume,
};

/// A slot that never holds a loudness meter: this build has no loudness
/// analysis.
pub(crate) struct Slot(Option<Infallible>);

impl Slot {
    pub(crate) const fn new(_rate: NonZeroU32, _enabled: bool, _bounds: bool) -> Self {
        Self(None)
    }

    pub(crate) fn set_origin(&mut self, _origin: u64, _starts_at_media_zero: bool) {
        if let Some(never) = &self.0 {
            match *never {}
        }
    }

    pub(crate) fn accepts(&self, _layout: ChannelLayout) -> bool {
        self.0.as_ref().is_none_or(|never| match *never {})
    }

    pub(crate) fn bounds(&self) -> Result<Option<ActiveBounds>, BlobError> {
        self.0.as_ref().map_or(Ok(None), |never| match *never {})
    }

    pub(crate) fn latch(&mut self, _layout: ChannelLayout) {
        if let Some(never) = &self.0 {
            match *never {}
        }
    }

    pub(crate) fn ordered_next(&self) -> Option<u64> {
        self.0.as_ref().map(|never| match *never {})
    }

    pub(crate) fn weighted_next(&self) -> Option<u64> {
        self.0.as_ref().map(|never| match *never {})
    }

    pub(crate) fn needs_weighted(&self, _range: &Range<u64>) -> bool {
        self.0.as_ref().is_some_and(|never| match *never {})
    }

    pub(crate) fn validate_input(
        &self,
        _pcm: &[f32],
        _range: &Range<u64>,
    ) -> Result<(), PassError> {
        self.0.as_ref().map_or(Ok(()), |never| match *never {})
    }

    pub(crate) fn push<S>(
        &mut self,
        _pools: &PoolRegion<S>,
        _pcm: &[f32],
        _range: Range<u64>,
        _coverage: &RangeSet<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        self.0.as_mut().map_or(Ok(()), |never| match *never {})
    }

    pub(crate) fn restore(
        &mut self,
        resume: Option<LoudnessResume>,
        _analysis: &TrackAnalysis,
    ) -> Result<(), BlobError> {
        super::restore(self.0.as_mut(), resume, |meter, _| match *meter {})
    }

    pub(crate) fn snapshot<S>(
        &self,
        _pools: &PoolRegion<S>,
        _finalized: Option<u64>,
    ) -> Result<Option<LoudnessSummary>, BlobError>
    where
        S: HasPool<f32>,
    {
        self.0.as_ref().map_or(Ok(None), |never| match *never {})
    }

    pub(crate) fn weighted_snapshot(&self) -> Result<Option<crate::WeightedLoudness>, BlobError> {
        self.0.as_ref().map_or(Ok(None), |never| match *never {})
    }

    pub(crate) fn with_weighted(self, _preparation: Option<crate::WeightedPreparation>) -> Self {
        self
    }

    pub(crate) const fn with_local(self, _rate: NonZeroU32, _enabled: bool) -> Self {
        self
    }

    pub(crate) fn local_snapshot(
        &self,
        _end: Option<u64>,
    ) -> Result<Option<crate::LocalPeakRms>, BlobError> {
        self.0.as_ref().map_or(Ok(None), |never| match *never {})
    }

    pub(crate) fn write_resume(&self) -> Option<Vec<u8>> {
        self.0.as_ref().map(|never| match *never {})
    }
}

pub(crate) const fn cache_tag(_preparation: Option<&crate::WeightedPreparation>) -> Option<String> {
    None
}
