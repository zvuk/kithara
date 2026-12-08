use std::num::NonZeroU32;

#[cfg(feature = "analysis-energy")]
use kithara_signal::FrameCoverage;

use crate::{BlobError, blob::Reader};
#[cfg(feature = "analysis-energy")]
use crate::{RangeSet, TrackAnalysis};

/// Source-window powers, kept at native precision so resumed coarse bins do not drift.
pub(crate) struct EnergyResume {
    pub(crate) body: NonZeroU32,
    pub(crate) step: NonZeroU32,
    pub(crate) windows: Vec<(u64, u32, [f64; 5])>,
}

impl EnergyResume {
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let body = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let step = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let count = reader.read_count(52)?;
        let mut windows: Vec<(u64, u32, [f64; 5])> =
            Vec::with_capacity(Reader::capacity_for(count));
        let mut previous = None;
        for _ in 0..count {
            let at = reader.read_ordered(previous)?;
            previous = Some(at);
            let frames = reader.read_u32()?;
            let mut mean = [0.0; 5];
            for value in &mut mean {
                *value = reader.read_f64()?;
            }
            windows.push((at, frames, mean));
        }
        let resume = Self {
            body,
            step,
            windows,
        };
        resume.validate()?;
        Ok(resume)
    }

    fn validate(&self) -> Result<(), BlobError> {
        if !self.step.get().is_multiple_of(self.body.get())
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
        if self.step != energy.step_frames() || measured != *energy.coverage() {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}
