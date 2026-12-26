use std::num::NonZeroU32;

use kithara_signal::ChannelLayout;
use num_traits::ToPrimitive;

use crate::{
    BlobError,
    blob::{Reader, Writer},
};

/// Bounded reconstruction history and unweighted block sums at a checkpoint.
#[derive(Clone)]
pub(crate) struct LocalResume {
    pub(crate) origin: Option<u64>,
    pub(crate) next: u64,
    pub(crate) output: u64,
    pub(crate) history: std::collections::VecDeque<f32>,
    pub(crate) blocks: Vec<crate::LocalPeakRmsBlock>,
    pub(crate) frames: u64,
    pub(crate) peak: f64,
    pub(crate) sum: f64,
}

impl LocalResume {
    pub(crate) fn validate(
        &self,
        rate: NonZeroU32,
        layout: Option<ChannelLayout>,
    ) -> Result<(), BlobError> {
        let channels = layout.map_or(0, |layout| usize::from(layout.channels()));
        let samples = self.samples(channels)?;
        let lookahead =
            u64::try_from(crate::consts::LOCAL_LOOKAHEAD).map_err(|_| BlobError::TooLarge)?;
        let taps = u64::try_from(crate::consts::LOCAL_TAPS).map_err(|_| BlobError::TooLarge)?;
        self.validate_clock(rate, lookahead)?;
        self.validate_blocks(rate)?;
        self.validate_payload(channels, samples, taps)?;
        self.validate_layout(rate, layout)
    }

    fn samples(&self, channels: usize) -> Result<f64, BlobError> {
        Ok(self.frames.to_f64().ok_or(BlobError::Corrupt)?
            * channels.to_f64().ok_or(BlobError::Corrupt)?)
    }

    fn validate_clock(&self, rate: NonZeroU32, lookahead: u64) -> Result<(), BlobError> {
        let origin = self.origin.unwrap_or(0);
        let span = u64::from(rate.get()) * 2;
        if (self.next > 0 && self.origin.is_none())
            || self.next > crate::consts::LOCAL_MAX_SOURCE_FRAMES
            || self.output != self.next.saturating_sub(origin).saturating_sub(lookahead) * 4
            || !self.output.is_multiple_of(4)
            || self.frames != self.output % span
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    fn validate_blocks(&self, rate: NonZeroU32) -> Result<(), BlobError> {
        let span = u64::from(rate.get()) * 2;
        if u64::try_from(self.blocks.len()).map_err(|_| BlobError::TooLarge)? != self.output / span
            || self.blocks.iter().enumerate().any(|(index, block)| {
                u64::try_from(index)
                    .ok()
                    .is_none_or(|index| block.range() != (index * span..(index + 1) * span))
            })
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    fn validate_payload(&self, channels: usize, samples: f64, taps: u64) -> Result<(), BlobError> {
        let origin = self.origin.unwrap_or(0);
        if !crate::artifact::local::valid_power_sum(self.peak, self.sum, samples)
            || self.history.iter().any(|sample| !sample.is_finite())
            || self.history.len()
                != usize::try_from(self.next.saturating_sub(origin).min(taps))
                    .map_err(|_| BlobError::TooLarge)?
                    * channels
            || (self.next > 0 && channels == 0)
            || self
                .blocks
                .last()
                .is_some_and(|block| block.range().end > self.output.saturating_sub(self.frames))
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    fn validate_layout(
        &self,
        rate: NonZeroU32,
        layout: Option<ChannelLayout>,
    ) -> Result<(), BlobError> {
        let origin = self.origin.unwrap_or(0);
        if let Some(layout) = layout {
            if self.next >= origin {
                crate::LocalPeakRms::new(rate, layout, origin, self.next, self.blocks.clone())?;
            }
        } else if !self.blocks.is_empty() {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }

    #[cfg(feature = "analysis-loudness")]
    pub(crate) fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bool(self.origin.is_some());
        if let Some(origin) = self.origin {
            writer.write_u64(origin);
        }
        writer.write_u64(self.next);
        writer.write_u64(self.output);
        writer.write_len(self.history.len());
        for sample in &self.history {
            writer.write_f32(*sample);
        }
        writer.write_len(self.blocks.len());
        for block in &self.blocks {
            let range = block.range();
            writer.write_u64(range.start);
            writer.write_u64(range.end);
            writer.write_f64(block.peak());
            writer.write_f64(block.power());
        }
        writer.write_u64(self.frames);
        writer.write_f64(self.peak);
        writer.write_f64(self.sum);
    }

    pub(super) fn decode(reader: &mut Reader<'_>) -> Result<Self, BlobError> {
        let origin = reader.read_bool()?.then(|| reader.read_u64()).transpose()?;
        let next = reader.read_u64()?;
        let output = reader.read_u64()?;
        let count = reader.read_count(4)?;
        if count > 64 * usize::from(u16::MAX) {
            return Err(BlobError::Corrupt);
        }
        let history = (0..count)
            .map(|_| reader.read_f32())
            .collect::<Result<_, _>>()?;
        let count = reader.read_count(32)?;
        let blocks = (0..count)
            .map(|_| {
                let start = reader.read_u64()?;
                let end = reader.read_u64()?;
                let peak = reader.read_f64()?;
                crate::LocalPeakRmsBlock::new(start..end, peak, reader.read_f64()?)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            origin,
            next,
            output,
            history,
            blocks,
            frames: reader.read_u64()?,
            peak: reader.read_f64()?,
            sum: reader.read_f64()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{ChannelLayout, LocalResume};

    #[kithara::test]
    fn partial_power_matches_peak_and_sample_count() {
        let rate = std::num::NonZeroU32::new(100).expect("test rate");
        let valid = |peak, sum| {
            LocalResume {
                origin: Some(0),
                next: 33,
                output: 4,
                history: vec![0.0; 66].into(),
                blocks: Vec::new(),
                frames: 4,
                peak,
                sum,
            }
            .validate(rate, Some(ChannelLayout::STEREO))
            .is_ok()
        };
        assert!(valid(0.0, 0.0));
        assert!(valid(1.0, 1.0 - 1e-15));
        assert!(valid(1.0, 8.0 + 1e-14));
        assert!(!valid(1.0, 0.99));
        assert!(!valid(1.0, 8.01));
        assert!(!valid(1.0, 0.0));
        assert!(!valid(0.0, f64::MIN_POSITIVE));
    }
}
