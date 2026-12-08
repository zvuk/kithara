#[cfg(feature = "analysis-loudness")]
use std::collections::BTreeMap;
use std::num::NonZeroU32;

#[cfg(feature = "analysis-loudness")]
use crate::TrackAnalysis;
use crate::{BlobError, blob::Reader};

/// Per-segment K-weighted power sums and the running true peak.
pub(crate) struct LoudnessResume {
    pub(crate) segment: NonZeroU32,
    pub(crate) peak: f32,
    pub(crate) segments: Vec<(u64, u32, f64)>,
}

impl LoudnessResume {
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let segment = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let peak = reader.read_f32()?;
        let count = reader.read_count(20)?;
        let mut segments: Vec<(u64, u32, f64)> = Vec::with_capacity(Reader::capacity_for(count));
        let mut previous = None;
        for _ in 0..count {
            let index = reader.read_ordered(previous)?;
            previous = Some(index);
            segments.push((index, reader.read_u32()?, reader.read_f64()?));
        }
        let resume = Self {
            segment,
            peak,
            segments,
        };
        resume.validate()?;
        Ok(resume)
    }

    fn validate(&self) -> Result<(), BlobError> {
        if !self.peak.is_finite()
            || self.peak < 0.0
            || self.segments.iter().any(|(_, frames, power)| {
                *frames == 0 || *frames > self.segment.get() || !power.is_finite() || *power < 0.0
            })
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    /// Every measured segment holds exactly the covered frames inside it.
    #[cfg(feature = "analysis-loudness")]
    pub(crate) fn validate_snapshot(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        let segment = u64::from(self.segment.get());
        let mut covered: BTreeMap<u64, u64> = BTreeMap::new();
        for run in analysis.coverage().iter() {
            let mut start = run.start;
            while start < run.end {
                let index = start / segment;
                let stop = run.end.min((index + 1) * segment);
                *covered.entry(index).or_default() += stop - start;
                start = stop;
            }
        }
        let measured: BTreeMap<u64, u64> = self
            .segments
            .iter()
            .map(|(index, frames, _)| (*index, u64::from(*frames)))
            .collect();
        if measured != covered {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}
