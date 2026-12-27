use std::{num::NonZeroU32, ops::Range};

use kithara_signal::ChannelLayout;
use num_traits::ToPrimitive;

use super::{continuous::ContinuousResume, local::LocalResume};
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
    pub(crate) sample_rate: NonZeroU32,
    pub(crate) layout: Option<ChannelLayout>,
    pub(crate) measured: Vec<Range<u64>>,
    pub(crate) retained: Vec<RetainedBlock>,
    pub(crate) segments: Vec<SegmentSums>,
    pub(crate) peak: f64,
    pub(crate) continuous: Option<ContinuousResume>,
    pub(crate) local: Option<LocalResume>,
}

impl LoudnessResume {
    pub(crate) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let sample_rate = NonZeroU32::new(reader.read_u32()?).ok_or(BlobError::Corrupt)?;
        let layout = read_layout(reader)?;
        let peak = reader.read_f64()?;
        let measured = read_measured(reader)?;
        let segments = read_segments(reader)?;
        let retained = read_retained(reader)?;
        let local = reader
            .read_bool()?
            .then(|| LocalResume::decode(reader))
            .transpose()?;
        let continuous = ContinuousResume::read(reader)?;
        let resume = Self {
            sample_rate,
            layout,
            measured,
            retained,
            segments,
            peak,
            continuous,
            local,
        };
        resume.validate()?;
        Ok(resume)
    }

    /// Source frames of each retained block, in order.
    pub(super) fn retained_spans(&self) -> impl Iterator<Item = Option<Range<u64>>> + '_ {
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
        self.validate_retained()?;
        if !self.peak.is_finite()
            || self.peak < 0.0
            || (!empty && channels == 0)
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
        if let Some(local) = &self.local {
            local.validate(self.sample_rate, self.layout)?;
        }
        Ok(())
    }

    fn validate_retained(&self) -> Result<(), BlobError> {
        let mut previous_end = None;
        for span in self.retained_spans() {
            let span = span.ok_or(BlobError::Corrupt)?;
            if span.is_empty() || previous_end.is_some_and(|end| end > span.start) {
                return Err(BlobError::Corrupt);
            }
            previous_end = Some(span.end);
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
