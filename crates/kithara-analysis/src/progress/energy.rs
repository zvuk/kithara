use std::num::NonZeroU32;

use kithara_signal::ChannelLayout;
#[cfg(feature = "analysis-energy")]
use kithara_signal::FrameCoverage;

use crate::{
    BlobError, EnergyMap,
    blob::{Reader, energy::read_layout},
};
#[cfg(feature = "analysis-energy")]
use crate::{RangeSet, TrackAnalysis};

/// Source-window powers, kept at native precision so resumed coarse bins do not drift.
pub(crate) struct EnergyResume {
    pub(crate) body: NonZeroU32,
    pub(crate) step: NonZeroU32,
    pub(crate) layout: Option<ChannelLayout>,
    pub(crate) bands: usize,
    pub(crate) windows: Vec<(u64, u32, [f64; EnergyMap::CHANNELS])>,
}

impl EnergyResume {
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let layout = read_layout(reader)?;
        let bands = usize::from(reader.read_u8()?);
        if !matches!(bands, 4 | 5) {
            return Err(BlobError::Corrupt);
        }
        let body = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let step = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let count = reader.read_count(52)?;
        let mut windows: Vec<(u64, u32, [f64; EnergyMap::CHANNELS])> =
            Vec::with_capacity(Reader::capacity_for(count));
        let mut previous = None;
        for _ in 0..count {
            let at = reader.read_ordered(previous)?;
            previous = Some(at);
            let frames = reader.read_u32()?;
            let mut mean = [0.0; EnergyMap::CHANNELS];
            for value in &mut mean[..=bands] {
                *value = reader.read_f64()?;
            }
            windows.push((at, frames, mean));
        }
        let resume = Self {
            body,
            step,
            layout,
            bands,
            windows,
        };
        resume.validate()?;
        Ok(resume)
    }

    #[cfg(feature = "analysis-energy")]
    pub(crate) fn validate_snapshot(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        let energy = analysis.energy().ok_or(BlobError::Corrupt)?;
        let mut measured = RangeSet::new();
        for (at, frames, _) in &self.windows {
            let end = at
                .checked_add(u64::from(*frames))
                .ok_or(BlobError::Corrupt)?;
            let span = *at..end;
            if !analysis.coverage().covers(&span)
                || analysis.extent().is_some_and(|extent| end > extent)
            {
                return Err(BlobError::Corrupt);
            }
            measured.insert(span);
        }
        if self.step != energy.step_frames()
            || self.layout != energy.channel_layout()
            || self.bands != energy.bands()
            || measured != *energy.coverage()
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), BlobError> {
        if !matches!(self.bands, 4 | 5)
            || !self.step.get().is_multiple_of(self.body.get())
            || (!self.windows.is_empty() && !self.layout.is_some_and(EnergyMap::measures))
            || self.windows.iter().any(|(at, frames, mean)| {
                *frames == 0
                    || *frames > self.body.get()
                    || !at.is_multiple_of(u64::from(self.body.get()))
                    || at.checked_add(u64::from(*frames)).is_none()
                    || mean.iter().any(|value| !value.is_finite() || *value < 0.0)
            })
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}
