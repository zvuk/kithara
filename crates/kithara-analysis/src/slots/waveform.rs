use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_waveform::{AnalyzerError, WaveformResume};
use rangemap::RangeSet;

#[cfg(feature = "analysis-energy")]
use super::energy::EnergyAnalyzer;
#[cfg(feature = "analysis-energy")]
use crate::{ActiveBounds, EnergyMap, PassError, progress::EnergyResume};
use crate::{AnalysisParams, BlobError, Waveform, WaveformAnalyzer};

/// One source-window owner feeds the requested display and power artifacts.
#[derive(Default)]
pub(crate) struct Slot {
    analyzer: Option<WaveformAnalyzer>,
    fold: Option<NonZeroU32>,
    #[cfg(feature = "analysis-energy")]
    energy: Option<EnergyAnalyzer>,
}

impl<S> TryFrom<(NonZeroU32, NonZeroU32, AnalysisParams, &PoolRegion<S>)> for Slot
where
    S: HasPool<f32>,
{
    type Error = AnalyzerError;

    fn try_from(
        (fold, rate, params, pools): (NonZeroU32, NonZeroU32, AnalysisParams, &PoolRegion<S>),
    ) -> Result<Self, Self::Error> {
        Ok(Self {
            analyzer: Some(WaveformAnalyzer::new(rate.get(), params, pools)?),
            fold: Some(fold),
            #[cfg(feature = "analysis-energy")]
            energy: None,
        })
    }
}

pub(crate) use layout::{accepts_layout, latch_layout};

/// Energy is the only layout-sensitive artifact: a pass checks a range's layout
/// before any state changes and fixes it once the range is admitted.
#[cfg(feature = "analysis-energy")]
mod layout {
    use kithara_signal::ChannelLayout;

    use super::Slot;

    /// Whether a requested energy map can take a range in `layout`.
    pub(crate) fn accepts_layout(slot: &Slot, layout: ChannelLayout) -> bool {
        slot.energy
            .as_ref()
            .is_none_or(|energy| energy.accepts(layout))
    }

    /// Fix a requested energy map's layout after a range in it was admitted.
    pub(crate) fn latch_layout(slot: &mut Slot, layout: ChannelLayout) {
        if let Some(energy) = &mut slot.energy {
            energy.latch(layout);
        }
    }
}

/// Without energy analysis no artifact is layout-sensitive.
#[cfg(not(feature = "analysis-energy"))]
mod layout {
    use kithara_signal::ChannelLayout;

    use super::Slot;

    pub(crate) const fn accepts_layout(_slot: &Slot, _layout: ChannelLayout) -> bool {
        true
    }

    pub(crate) const fn latch_layout(_slot: &mut Slot, _layout: ChannelLayout) {}
}

pub(crate) fn cache_tag(fold: Option<NonZeroU32>, params: AnalysisParams) -> Option<String> {
    fold.map(|fold| {
        if params == AnalysisParams::default() {
            format!("wave:fold{fold}:v4")
        } else {
            format!(
                "wave:fold{fold}:v4:e{}:g{:?}",
                params.layout_tag(),
                params.band_gain()
            )
        }
    })
}

pub(crate) fn push<S>(
    slot: &mut Slot,
    pools: &PoolRegion<S>,
    pcm: &[f32],
    channels: usize,
    at: u64,
) -> Result<(), AnalyzerError>
where
    S: HasPool<f32>,
{
    let Some(analyzer) = slot.analyzer.as_mut() else {
        return Ok(());
    };
    #[cfg(feature = "analysis-energy")]
    if let Some(energy) = &mut slot.energy {
        return analyzer.push_with_power(pools, pcm, channels, at, &mut |span, power| {
            energy.record(span, power);
        });
    }
    analyzer.push(pools, pcm, channels, at)
}

pub(crate) fn snapshot(
    slot: &mut Slot,
    extent: Option<u64>,
) -> Result<Option<Waveform>, AnalyzerError> {
    let Some(analyzer) = slot.analyzer.as_mut() else {
        return Ok(None);
    };
    #[cfg(feature = "analysis-energy")]
    if let Some(energy) = &mut slot.energy {
        return analyzer.snapshot_with_power(slot.fold, extent, &mut |span, power| {
            energy.record(span, power);
        });
    }
    slot.fold
        .map(|fold| analyzer.snapshot(fold, extent))
        .transpose()
}

pub(crate) fn write_resume(slot: &Slot) -> Option<Vec<u8>> {
    slot.analyzer.as_ref().map(|analyzer| {
        let mut out = Vec::new();
        analyzer.write_resume(&mut out);
        out
    })
}

pub(crate) fn restore<S>(
    slot: &mut Slot,
    pools: &PoolRegion<S>,
    resume: Option<WaveformResume>,
    coverage: &RangeSet<u64>,
    extent: Option<u64>,
) -> Result<(), BlobError>
where
    S: HasPool<f32>,
{
    super::restore(slot.analyzer.as_mut(), resume, |analyzer, resume| {
        analyzer.restore(pools, resume, coverage, extent)
    })
}

#[cfg(feature = "analysis-energy")]
pub(crate) fn energy_windows_for_rate(
    step_ms: NonZeroU32,
    body_frames: u64,
    rate: NonZeroU32,
) -> NonZeroU32 {
    let numerator = u128::from(step_ms.get()) * u128::from(rate.get());
    let denominator = 1_000_u128 * u128::from(body_frames.max(1));
    let rounded = (numerator + denominator / 2) / denominator;
    let clamped = rounded.clamp(1, u128::from(u32::MAX));
    NonZeroU32::new(u32::try_from(clamped).unwrap_or(u32::MAX)).unwrap_or(NonZeroU32::MIN)
}

#[cfg(feature = "analysis-energy")]
impl Slot {
    pub(crate) fn bounds(&self, extent: Option<u64>) -> Result<Option<ActiveBounds>, BlobError> {
        self.energy
            .as_ref()
            .map(|energy| energy.active_bounds(extent))
            .transpose()
            .map(Option::flatten)
    }

    pub(crate) fn enable_energy<S>(
        mut self,
        rate: NonZeroU32,
        windows: Option<NonZeroU32>,
        step_ms: Option<NonZeroU32>,
        params: AnalysisParams,
        pools: &PoolRegion<S>,
    ) -> Result<(Self, Option<NonZeroU32>), PassError>
    where
        S: HasPool<f32>,
    {
        if windows.is_none() && step_ms.is_none() {
            return Ok((self, None));
        }
        if self.analyzer.is_none() {
            self.analyzer = Some(WaveformAnalyzer::power_only(rate.get(), params, pools)?);
        }
        let mut resolved = windows;
        if let Some(analyzer) = &self.analyzer {
            let body = u32::try_from(analyzer.body_frames())
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or(BlobError::Corrupt)?;
            let chosen = windows.unwrap_or_else(|| {
                let target = step_ms.unwrap_or(NonZeroU32::MIN);
                energy_windows_for_rate(target, analyzer.body_frames(), rate)
            });
            self.energy = Some(EnergyAnalyzer::new(
                rate,
                body,
                chosen,
                params.layout().bands(),
            )?);
            resolved = Some(chosen);
        }
        Ok((self, resolved))
    }

    pub(crate) fn energy(&self, extent: Option<u64>) -> Result<Option<EnergyMap>, BlobError> {
        self.energy
            .as_ref()
            .map(|energy| energy.snapshot(extent))
            .transpose()
    }

    pub(crate) fn restore_energy(&mut self, resume: Option<EnergyResume>) -> Result<(), BlobError> {
        super::restore(self.energy.as_mut(), resume, EnergyAnalyzer::restore)
    }

    pub(crate) fn write_energy_resume(&self) -> Option<Vec<u8>> {
        self.energy.as_ref().map(EnergyAnalyzer::write_resume)
    }
}
