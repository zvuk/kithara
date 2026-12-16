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
    blob::{Blob, Reader, Writer, energy::read_layout},
};

/// Raw interleaved PCM from its first source frame.
pub(crate) type RetainedBlock = (u64, Box<[f32]>);

/// A segment index, its measured frames and their weighted and unweighted power sums.
pub(crate) type SegmentSums = (u64, u32, f64, f64);

/// Measured frames, per-segment weighted and unweighted power sums, the raw
/// PCM later measurements still need, and the running true peak.
pub(crate) struct LoudnessResume {
    pub(crate) sample_rate: NonZeroU32,
    pub(crate) layout: Option<ChannelLayout>,
    pub(crate) measured: Vec<Range<u64>>,
    pub(crate) retained: Vec<RetainedBlock>,
    pub(crate) segments: Vec<SegmentSums>,
    pub(crate) peak: f32,
    pub(crate) continuous: Option<ContinuousResume>,
}

impl LoudnessResume {
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let sample_rate = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let layout = read_layout(reader)?;
        let peak = reader.read_f32()?;
        let measured = read_measured(reader)?;
        let segments = read_segments(reader)?;
        let retained = read_retained(reader)?;
        let continuous = ContinuousResume::read(reader)?;
        let resume = Self {
            sample_rate,
            layout,
            measured,
            retained,
            segments,
            peak,
            continuous,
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
                    || *frames > self.sample_rate.get().div_ceil(10)
                    || [k_power, raw_power]
                        .iter()
                        .any(|power| !power.is_finite() || **power < 0.0)
            })
            || self.continuous.as_ref().is_some_and(|state| {
                state.cursor > 0 && self.layout.is_none() || !state.sane(self.layout)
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
        if self.sample_rate != analysis.source_sample_rate() {
            return Err(BlobError::Corrupt);
        }
        let rate = u64::from(self.sample_rate.get());
        let mut counted: BTreeMap<u64, u64> = BTreeMap::new();
        for run in &self.measured {
            if !coverage.covers(run) {
                return Err(BlobError::Corrupt);
            }
            let mut start = run.start;
            while start < run.end {
                let index = crate::artifact::weighted::segment_index(start, rate)
                    .ok_or(BlobError::Corrupt)?;
                let span = crate::artifact::weighted::segment_range(index, rate)
                    .ok_or(BlobError::Corrupt)?;
                let stop = run.end.min(span.end);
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
        self.validate_continuous_prefix(analysis)
    }

    /// Continuous filter state must stand at the snapshot's measured source prefix.
    #[cfg(feature = "analysis-loudness")]
    fn validate_continuous_prefix(&self, analysis: &TrackAnalysis) -> Result<(), BlobError> {
        if let Some(state) = &self.continuous {
            let prefix = match self.measured.as_slice() {
                [] => 0,
                [run] if run.start == 0 => run.end,
                _ => return Err(BlobError::Corrupt),
            };
            if state.cursor != prefix
                || !self.retained.is_empty()
                || !analysis.coverage().covers(&(0..state.cursor))
            {
                return Err(BlobError::Corrupt);
            }
        }
        Ok(())
    }
}

type StoredPower = (Range<u64>, f64);

/// Filter delays, bounded power history and declared bar sums of an ordered K pass.
pub(crate) struct ContinuousResume {
    pub(crate) revision: u64,
    pub(crate) cursor: u64,
    pub(crate) bars: Vec<StoredPower>,
    pub(crate) samples: Box<[f64]>,
    pub(crate) windows: Vec<StoredPower>,
    pub(crate) delays: Vec<[f64; 4]>,
    pub(crate) lead: Box<[f32]>,
}

impl ContinuousResume {
    fn sane(&self, layout: Option<ChannelLayout>) -> bool {
        let channels = layout.map_or(0, ChannelLayout::channels);
        let finite = |value: f64| value.is_finite() && value >= 0.0;
        (if self.cursor == 0 {
            self.delays.is_empty()
        } else {
            usize::from(channels) == self.delays.len()
        }) && self.delays.iter().flatten().all(|state| state.is_finite())
            && self.lead.iter().all(|sample| sample.is_finite())
            && self.lead.len()
                == usize::try_from(self.cursor.min(15)).unwrap_or(0) * usize::from(channels)
            && self.bars.iter().all(|(_, sum)| finite(*sum))
            && self.samples.iter().all(|sample| finite(*sample))
            && self.windows.iter().all(|(_, power)| finite(*power))
    }

    fn read(reader: &mut Reader<'_>) -> Result<Option<Self>, BlobError> {
        let bytes = reader.read_slice(reader.remaining())?;
        if bytes.is_empty() {
            Ok(None)
        } else {
            crate::blob::from_bytes(bytes).map(Some)
        }
    }
}

impl Blob for ContinuousResume {
    const VERSION: u32 = 1;

    fn encode(&self, writer: &mut Writer<'_>) {
        writer.write_u64(self.revision);
        writer.write_u64(self.cursor);
        writer.write_len(self.bars.len());
        for (range, sum) in &self.bars {
            writer.write_u64(range.start);
            writer.write_u64(range.end);
            writer.write_f64(*sum);
        }
        writer.write_len(self.samples.len());
        for sample in &self.samples {
            writer.write_f64(*sample);
        }
        writer.write_len(self.windows.len());
        for (range, power) in &self.windows {
            writer.write_u64(range.start);
            writer.write_u64(range.end);
            writer.write_f64(*power);
        }
        writer.write_len(self.delays.len());
        for delay in &self.delays {
            for state in delay {
                writer.write_f64(*state);
            }
        }
        writer.write_samples(&self.lead);
    }

    fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let revision = reader.read_u64()?;
        let cursor = reader.read_u64()?;
        let bars = read_windows(reader)?;
        let samples = read_series(reader)?;
        let windows = read_windows(reader)?;
        let delays = read_delays(reader)?;
        let lead = reader.read_samples()?;
        Ok(Self {
            revision,
            cursor,
            bars,
            samples,
            windows,
            delays,
            lead,
        })
    }
}

/// Owned immutable rolling powers in a retained checkpoint.
fn read_series(reader: &mut Reader<'_>) -> Result<Box<[f64]>, BlobError> {
    let count = reader.read_count(8)?;
    (0..count).map(|_| reader.read_f64()).collect()
}

fn read_windows(reader: &mut Reader<'_>) -> Result<Vec<StoredPower>, BlobError> {
    let count = reader.read_count(24)?;
    let mut windows: Vec<StoredPower> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        let start = reader.read_u64()?;
        let end = reader.read_u64()?;
        windows.push((start..end, reader.read_f64()?));
    }
    Ok(windows)
}

fn read_delays(reader: &mut Reader<'_>) -> Result<Vec<[f64; 4]>, BlobError> {
    let count = reader.read_count(32)?;
    let mut delays: Vec<[f64; 4]> = Vec::with_capacity(Reader::capacity_for(count));
    for _ in 0..count {
        delays.push([
            reader.read_f64()?,
            reader.read_f64()?,
            reader.read_f64()?,
            reader.read_f64()?,
        ]);
    }
    Ok(delays)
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{ChannelLayout, ContinuousResume};

    #[kithara::test]
    fn source_zero_requires_empty_filter_delays() {
        let mut state = ContinuousResume {
            revision: 1,
            cursor: 0,
            bars: Vec::new(),
            samples: Box::new([]),
            windows: Vec::new(),
            delays: vec![[0.0; 4]],
            lead: Box::new([]),
        };
        assert!(!state.sane(Some(ChannelLayout::MONO)));
        state.delays.clear();
        assert!(state.sane(Some(ChannelLayout::MONO)));
    }
}
