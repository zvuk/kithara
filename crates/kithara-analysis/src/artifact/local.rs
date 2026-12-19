use std::{num::NonZeroU32, ops::Range};

use kithara_signal::ChannelLayout;
use rangemap::RangeSet;

use crate::BlobError;

/// Required oversampling factor of the canonical local peak/RMS profile.
pub(crate) const OVERSAMPLE: u32 = 4;
/// Native frames already compensated so processed frame 0 maps to source 0.
pub(crate) const DELAY_FRAMES: u64 = 34;
/// Processed-to-source mapping offset after delay compensation.
pub(crate) const MAPPING_OFFSET: u64 = 0;
/// Measurement method identity.
pub(crate) const METHOD: &str = "local-peak-rms";
/// Canonical oversampling profile identity.
pub(crate) const PROFILE: &str = "sinc-kaiser-66:cutoff0.97:beta9:tp4:v1";
/// Largest integer that `f64` still represents exactly.
const MAX_EXACT: u64 = 1 << 53;
/// Relative slack when a stored power sits a few ulps above `peak^2`.
const POWER_SLACK: f64 = 1e-12;

/// One measured half-second peak and power on the processed clock.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LocalPeakRmsBlock {
    processed: Range<u64>,
    peak: f64,
    power: f64,
}

impl LocalPeakRmsBlock {
    /// Validate a nonempty processed range and finite peak and power.
    ///
    /// # Errors
    /// Returns corruption for an empty range, a nonfinite or negative sample,
    /// a bound past the exact `f64` integer limit, or power above `peak^2`.
    pub fn new(processed: Range<u64>, peak: f64, power: f64) -> Result<Self, BlobError> {
        if processed.start >= processed.end
            || processed.end > MAX_EXACT
            || !peak.is_finite()
            || !power.is_finite()
            || peak < 0.0
            || power < 0.0
            || power_exceeds_peak(peak, power)
        {
            return Err(BlobError::Corrupt);
        }
        Ok(Self {
            processed,
            peak,
            power,
        })
    }

    /// Linear peak of the block. Silence is `0.0`.
    #[must_use]
    pub const fn peak(&self) -> f64 {
        self.peak
    }

    /// Peak in dBFS. Silence has no logarithm.
    #[must_use]
    pub fn peak_dbfs(&self) -> Option<f64> {
        (self.peak > 0.0).then(|| 20.0 * self.peak.log10())
    }

    /// Mean-channel power of the block. Silence is `0.0`.
    #[must_use]
    pub const fn power(&self) -> f64 {
        self.power
    }

    /// Processed-frame bounds of this block.
    #[must_use]
    pub fn range(&self) -> Range<u64> {
        self.processed.clone()
    }

    /// RMS of the stored mean-channel power.
    #[must_use]
    pub fn rms(&self) -> f64 {
        self.power.sqrt()
    }

    /// RMS in dBFS. Silence has no logarithm.
    #[must_use]
    pub fn rms_dbfs(&self) -> Option<f64> {
        (self.power > 0.0).then(|| 10.0 * self.power.log10())
    }
}

/// Immutable unweighted local peak and RMS blocks for one source.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LocalPeakRms {
    source_rate: NonZeroU32,
    processed_rate: NonZeroU32,
    layout: ChannelLayout,
    source_frames: u64,
    processed_frames: u64,
    coverage: RangeSet<u64>,
    blocks: Vec<LocalPeakRmsBlock>,
}

impl LocalPeakRms {
    /// Section id of this artifact in a snapshot document.
    pub(crate) const TLV: u8 = 10;

    /// Rebuild a publication from persisted parts.
    ///
    /// # Errors
    /// Returns corruption for a zero-channel layout, a rate or frame count
    /// that cannot use the four-times clock, inexact `f64` frame math, or
    /// blocks that overlap, leave a half-second boundary, or are not full
    /// except for the actual final tail. Sparse missing blocks are valid.
    pub fn new(
        source_rate: NonZeroU32,
        layout: ChannelLayout,
        source_frames: u64,
        blocks: Vec<LocalPeakRmsBlock>,
    ) -> Result<Self, BlobError> {
        let channels = layout.channels();
        let processed_rate = processed_rate(source_rate)?;
        let processed_frames = processed_frames(source_frames)?;
        if channels == 0 || source_frames > MAX_EXACT {
            return Err(BlobError::Corrupt);
        }
        let coverage = validate_blocks(
            processed_rate,
            processed_frames,
            source_frames,
            channels,
            &blocks,
        )?;
        Ok(Self {
            source_rate,
            processed_rate,
            layout,
            source_frames,
            processed_frames,
            coverage,
            blocks,
        })
    }

    /// Measured blocks in processed order. A missing block is a source hole.
    #[must_use]
    pub fn blocks(&self) -> &[LocalPeakRmsBlock] {
        &self.blocks
    }

    /// Source ranges covered by the measured blocks.
    #[must_use]
    pub const fn coverage(&self) -> &RangeSet<u64> {
        &self.coverage
    }

    /// Native delay already compensated so processed frame 0 maps to source 0.
    #[must_use]
    pub const fn delay_frames(&self) -> u64 {
        let _ = self.source_frames;
        DELAY_FRAMES
    }

    #[must_use]
    pub const fn layout(&self) -> ChannelLayout {
        self.layout
    }

    /// Processed-to-source mapping offset on the zero-aligned clock.
    #[must_use]
    pub const fn mapping_offset(&self) -> u64 {
        let _ = self.source_frames;
        MAPPING_OFFSET
    }

    /// Measurement method identity.
    #[must_use]
    pub const fn method(&self) -> &'static str {
        let _ = self.source_frames;
        METHOD
    }

    /// Canonical oversampling profile identity.
    #[must_use]
    pub const fn profile(&self) -> &'static str {
        let _ = self.source_frames;
        PROFILE
    }

    /// Processed frame count of the four-times clock.
    #[must_use]
    pub const fn processed_frames(&self) -> u64 {
        self.processed_frames
    }

    /// Processed sample rate of the four-times clock.
    #[must_use]
    pub const fn processed_sample_rate(&self) -> NonZeroU32 {
        self.processed_rate
    }

    /// Map a processed frame onto the zero-aligned source clock.
    #[must_use]
    pub fn source_frame(&self, processed: u64) -> Option<u64> {
        (processed < self.processed_frames).then_some(processed / u64::from(OVERSAMPLE))
    }

    /// Source frame count this series describes.
    #[must_use]
    pub const fn source_frames(&self) -> u64 {
        self.source_frames
    }

    /// Map processed bounds onto the zero-aligned source clock.
    #[must_use]
    pub fn source_range(&self, processed: Range<u64>) -> Option<Range<u64>> {
        let mapped = source_span(processed);
        (mapped.start < mapped.end && mapped.end <= self.source_frames).then_some(mapped)
    }

    /// Native source sample rate.
    #[must_use]
    pub const fn source_sample_rate(&self) -> NonZeroU32 {
        self.source_rate
    }
}

fn processed_rate(source_rate: NonZeroU32) -> Result<NonZeroU32, BlobError> {
    source_rate
        .get()
        .checked_mul(OVERSAMPLE)
        .and_then(NonZeroU32::new)
        .ok_or(BlobError::Corrupt)
}

fn processed_frames(source_frames: u64) -> Result<u64, BlobError> {
    source_frames
        .checked_mul(u64::from(OVERSAMPLE))
        .filter(|frames| *frames <= MAX_EXACT)
        .ok_or(BlobError::Corrupt)
}

fn validate_blocks(
    processed_rate: NonZeroU32,
    processed_frames: u64,
    source_frames: u64,
    channels: u16,
    blocks: &[LocalPeakRmsBlock],
) -> Result<RangeSet<u64>, BlobError> {
    let block_len = u64::from(processed_rate.get()) / 2;
    if block_len == 0 {
        return Err(BlobError::Corrupt);
    }
    let mut coverage = RangeSet::new();
    let mut previous_end = None;
    for block in blocks {
        let range = block.range();
        let frames = range.end - range.start;
        if range.start % block_len != 0
            || range.end > processed_frames
            || previous_end.is_some_and(|end| range.start < end)
            || frames
                .checked_mul(u64::from(channels))
                .is_none_or(|count| count > MAX_EXACT)
        {
            return Err(BlobError::Corrupt);
        }
        let full_end = range.start.saturating_add(block_len);
        let expect_end = if full_end <= processed_frames {
            full_end
        } else {
            processed_frames
        };
        if range.end != expect_end {
            return Err(BlobError::Corrupt);
        }
        let mapped = source_span(range);
        if mapped.start >= mapped.end || mapped.end > source_frames {
            return Err(BlobError::Corrupt);
        }
        coverage.insert(mapped);
        previous_end = Some(block.range().end);
    }
    Ok(coverage)
}

fn source_span(processed: Range<u64>) -> Range<u64> {
    (processed.start / u64::from(OVERSAMPLE))..processed.end.div_ceil(u64::from(OVERSAMPLE))
}

fn power_exceeds_peak(peak: f64, power: f64) -> bool {
    let limit = peak * peak;
    let slack = (limit.abs() * POWER_SLACK).max(f64::EPSILON);
    power > limit + slack
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;

    use super::{LocalPeakRms, LocalPeakRmsBlock, PROFILE};

    fn hz(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).expect("rate")
    }

    fn block(start: u64, end: u64, peak: f64, power: f64) -> LocalPeakRmsBlock {
        LocalPeakRmsBlock::new(start..end, peak, power).expect("block")
    }

    #[kithara::test]
    fn series_keeps_sparse_silence_tail_and_identity() {
        let series = LocalPeakRms::new(
            hz(100),
            ChannelLayout::STEREO,
            150,
            vec![block(0, 200, 0.0, 0.0), block(400, 600, 1.5, 1.0)],
        )
        .expect("sparse series");
        assert_eq!(series.processed_sample_rate().get(), 400);
        assert_eq!(series.processed_frames(), 600);
        assert_eq!(series.profile(), PROFILE);
        assert_eq!(series.delay_frames(), 34);
        assert_eq!(series.mapping_offset(), 0);
        assert_eq!(series.source_frame(8), Some(2));
        assert_eq!(series.blocks()[0].rms(), 0.0);
        assert_eq!(series.blocks()[0].peak_dbfs(), None);
        assert_eq!(series.blocks()[0].rms_dbfs(), None);
        assert!(series.blocks()[1].peak() > 1.0);
        assert_eq!(
            series.coverage().iter().cloned().collect::<Vec<_>>(),
            vec![0..50, 100..150]
        );
    }

    #[kithara::test]
    fn constructors_reject_overlap_nonfinite_and_invalid_power() {
        assert!(LocalPeakRmsBlock::new(0..0, 0.0, 0.0).is_err());
        assert!(LocalPeakRmsBlock::new(0..10, f64::NAN, 0.0).is_err());
        assert!(LocalPeakRmsBlock::new(0..10, 1.0, f64::INFINITY).is_err());
        assert!(LocalPeakRmsBlock::new(0..10, 1.0, 1.1).is_err());
        assert!(LocalPeakRmsBlock::new(0..10, -0.1, 0.0).is_err());
        let ok = LocalPeakRmsBlock::new(0..200, 1.0, 1.0 + 1e-15).expect("float slack");
        assert!(ok.power() > 1.0);

        let rate = hz(100);
        let layout = ChannelLayout::MONO;
        assert!(
            LocalPeakRms::new(
                rate,
                layout,
                100,
                vec![block(0, 200, 0.5, 0.1), block(100, 200, 0.5, 0.1)]
            )
            .is_err()
        );
        assert!(LocalPeakRms::new(rate, layout, 100, vec![block(0, 100, 0.5, 0.1)]).is_err());
        assert!(LocalPeakRms::new(rate, layout, 100, vec![block(50, 200, 0.5, 0.1)]).is_err());
        assert!(
            LocalPeakRms::new(
                rate,
                layout,
                100,
                vec![block(0, 200, 0.5, 0.1), block(0, 200, 0.4, 0.1)]
            )
            .is_err()
        );
        assert!(LocalPeakRms::new(rate, ChannelLayout::unspecified(0), 100, Vec::new()).is_err());
        assert!(LocalPeakRms::new(rate, layout, (1 << 53) / 4 + 1, Vec::new()).is_err());
    }
}
