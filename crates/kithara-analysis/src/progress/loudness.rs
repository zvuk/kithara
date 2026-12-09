#[cfg(feature = "analysis-loudness")]
use std::collections::BTreeMap;
use std::{num::NonZeroU32, ops::Range};

use kithara_signal::ChannelLayout;
#[cfg(feature = "analysis-loudness")]
use kithara_signal::FrameCoverage;
use num_traits::ToPrimitive;

#[cfg(feature = "analysis-loudness")]
use crate::TrackAnalysis;
use crate::{
    BlobError,
    blob::{Reader, energy::read_layout},
};

/// Raw interleaved PCM from its first source frame.
pub(crate) type RetainedBlock = (u64, Box<[f32]>);

/// A segment index, its measured frames and their weighted and unweighted power sums.
pub(crate) type SegmentSums = (u64, u32, f64, f64);

/// Measured frames, per-segment weighted and unweighted power sums, the raw
/// PCM later measurements still need, and the running true peak.
pub(crate) struct LoudnessResume {
    pub(crate) segment: NonZeroU32,
    pub(crate) layout: Option<ChannelLayout>,
    pub(crate) measured: Vec<Range<u64>>,
    pub(crate) retained: Vec<RetainedBlock>,
    pub(crate) segments: Vec<SegmentSums>,
    pub(crate) peak: f32,
}

impl LoudnessResume {
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let segment = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let layout = read_layout(reader)?;
        let peak = reader.read_f32()?;
        let measured = read_measured(reader)?;
        let segments = read_segments(reader)?;
        let retained = read_retained(reader)?;
        let resume = Self {
            segment,
            layout,
            measured,
            retained,
            segments,
            peak,
        };
        resume.validate()?;
        Ok(resume)
    }

    /// Source frames of each retained block, in order.
    fn retained_spans(&self) -> impl Iterator<Item = Option<Range<u64>>> + '_ {
        let channels = self
            .layout
            .map_or(0, |layout| usize::from(layout.channels()));
        self.retained.iter().map(move |(start, block)| {
            block
                .len()
                .checked_div(channels)
                .and_then(|frames| frames.to_u64())
                .and_then(|frames| start.checked_add(frames))
                .map(|end| *start..end)
        })
    }

    fn validate(&self) -> Result<(), BlobError> {
        let channels = self
            .layout
            .map_or(0, |layout| usize::from(layout.channels()));
        let empty =
            self.measured.is_empty() && self.retained.is_empty() && self.segments.is_empty();
        let mut previous_end = None;
        let mut overlapping = false;
        for span in self.retained_spans() {
            let span = span.ok_or(BlobError::Corrupt)?;
            overlapping |= span.is_empty() || previous_end.is_some_and(|end| end > span.start);
            previous_end = Some(span.end);
        }
        if !self.peak.is_finite()
            || self.peak < 0.0
            || (!empty && channels == 0)
            || overlapping
            || self
                .retained
                .iter()
                .any(|(_, block)| !block.len().is_multiple_of(channels))
            || self.segments.iter().any(|(_, frames, k_power, raw_power)| {
                *frames == 0
                    || *frames > self.segment.get()
                    || [k_power, raw_power]
                        .iter()
                        .any(|power| !power.is_finite() || **power < 0.0)
            })
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    /// Measured and retained frames lie in the snapshot's coverage, and every
    /// segment holds exactly the measured frames inside it.
    #[cfg(feature = "analysis-loudness")]
    pub(crate) fn validate_snapshot(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        let coverage = analysis.coverage();
        for span in self.retained_spans() {
            if !span.is_some_and(|span| coverage.covers(&span)) {
                return Err(BlobError::Corrupt);
            }
        }
        let segment = u64::from(self.segment.get());
        let mut counted: BTreeMap<u64, u64> = BTreeMap::new();
        for run in &self.measured {
            if !coverage.covers(run) {
                return Err(BlobError::Corrupt);
            }
            let mut start = run.start;
            while start < run.end {
                let index = start / segment;
                let stop = run.end.min((index + 1) * segment);
                *counted.entry(index).or_default() += stop - start;
                start = stop;
            }
        }
        let stored: BTreeMap<u64, u64> = self
            .segments
            .iter()
            .map(|(index, frames, ..)| (*index, u64::from(*frames)))
            .collect();
        if stored != counted {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

fn read_measured(reader: &mut Reader<'_>) -> Result<Vec<Range<u64>>, BlobError> {
    let count = reader.read_count(16)?;
    let mut measured: Vec<Range<u64>> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        let start = match measured.last() {
            Some(run) => reader.read_ordered(Some(run.end))?,
            None => reader.read_u64()?,
        };
        let end = reader.read_ordered(Some(start))?;
        measured.push(start..end);
    }
    Ok(measured)
}

fn read_retained(reader: &mut Reader<'_>) -> Result<Vec<RetainedBlock>, BlobError> {
    let count = reader.read_count(16)?;
    let mut retained: Vec<RetainedBlock> = Vec::with_capacity(Reader::capacity_for(count));
    let mut previous = None;
    for _ in 0..count {
        let start = reader.read_ordered(previous)?;
        previous = Some(start);
        retained.push((start, reader.read_samples()?));
    }
    Ok(retained)
}

fn read_segments(reader: &mut Reader<'_>) -> Result<Vec<SegmentSums>, BlobError> {
    let count = reader.read_count(28)?;
    let mut segments: Vec<SegmentSums> = Vec::with_capacity(Reader::capacity_for(count));
    let mut previous = None;
    for _ in 0..count {
        let index = reader.read_ordered(previous)?;
        previous = Some(index);
        segments.push((
            index,
            reader.read_u32()?,
            reader.read_f64()?,
            reader.read_f64()?,
        ));
    }
    Ok(segments)
}
