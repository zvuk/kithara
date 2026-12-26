use std::ops::Range;

use kithara_signal::ChannelLayout;

use crate::{
    BlobError,
    blob::{Blob, Reader, Writer},
};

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
    pub(super) fn sane(&self, layout: Option<ChannelLayout>) -> bool {
        let channels = layout.map_or(0, ChannelLayout::channels);
        let finite = |value: f64| value.is_finite() && value >= 0.0;
        (if self.cursor == 0 {
            self.delays.is_empty()
        } else {
            usize::from(channels) == self.delays.len()
        }) && self.delays.iter().flatten().all(|state| state.is_finite())
            && self.lead.iter().all(|sample| sample.is_finite())
            && self.lead.len()
                == usize::try_from(self.cursor)
                    .unwrap_or(usize::MAX)
                    .min(crate::consts::LOCAL_TAPS - 1)
                    * usize::from(channels)
            && self.bars.iter().all(|(_, sum)| finite(*sum))
            && self.samples.iter().all(|sample| finite(*sample))
            && self.windows.iter().all(|(_, power)| finite(*power))
    }

    pub(super) fn read(reader: &mut Reader<'_>) -> Result<Option<Self>, BlobError> {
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
