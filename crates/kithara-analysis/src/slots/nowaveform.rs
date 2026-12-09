use std::{convert::Infallible, num::NonZeroU32};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_signal::ChannelLayout;
use kithara_waveform::{AnalyzerError, WaveformResume};
use rangemap::RangeSet;

use crate::{AnalysisParams, BlobError, Waveform};

/// A slot that never holds a waveform pass: this build has no waveform
/// analysis.
#[derive(Default)]
pub(crate) struct Slot(Option<Infallible>);

impl<S> TryFrom<(NonZeroU32, NonZeroU32, AnalysisParams, &PoolRegion<S>)> for Slot
where
    S: HasPool<f32>,
{
    type Error = AnalyzerError;

    fn try_from(
        _: (NonZeroU32, NonZeroU32, AnalysisParams, &PoolRegion<S>),
    ) -> Result<Self, Self::Error> {
        Ok(Self(None))
    }
}

/// No waveform owner means no layout-sensitive artifact.
pub(crate) const fn accepts_layout(_slot: &Slot, _layout: ChannelLayout) -> bool {
    true
}

pub(crate) const fn latch_layout(_slot: &mut Slot, _layout: ChannelLayout) {}

pub(crate) const fn cache_tag(
    _fold: Option<NonZeroU32>,
    _params: AnalysisParams,
) -> Option<String> {
    None
}

pub(crate) fn push<S>(
    _slot: &mut Slot,
    _pools: &PoolRegion<S>,
    _pcm: &[f32],
    _channels: usize,
    _at: u64,
) -> Result<(), AnalyzerError>
where
    S: HasPool<f32>,
{
    Ok(())
}

pub(crate) fn snapshot(
    _slot: &mut Slot,
    _extent: Option<u64>,
) -> Result<Option<Waveform>, AnalyzerError> {
    Ok(None)
}

pub(crate) const fn write_resume(_slot: &Slot) -> Option<Vec<u8>> {
    None
}

pub(crate) fn restore<S>(
    slot: &mut Slot,
    _pools: &PoolRegion<S>,
    resume: Option<WaveformResume>,
    _coverage: &RangeSet<u64>,
    _extent: Option<u64>,
) -> Result<(), BlobError>
where
    S: HasPool<f32>,
{
    super::restore(slot.0.as_mut(), resume, |pass, _| match *pass {})
}
