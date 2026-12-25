use std::{num::NonZeroU32, ops::Range};

use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, ChannelLayout};
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use crate::{BlobError, consts};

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
    /// Rejects empty ranges and bounds above the exact `f64` integer limit.
    /// Peak and power must be finite and nonnegative. Only silence can have zero power.
    /// Power cannot exceed `peak^2`.
    pub fn new(processed: Range<u64>, peak: f64, power: f64) -> Result<Self, BlobError> {
        if processed.start >= processed.end
            || processed.end > consts::LOCAL_MAX_EXACT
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
    source_origin: u64,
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
    /// Rejects zero channels and inexact or invalid frame counts on the four-times clock.
    /// Blocks must start on half-second boundaries and cannot overlap.
    /// Only the final block can be short. Gaps are valid.
    /// The power sum must include at least one sample at the peak.
    pub fn new(
        source_rate: NonZeroU32,
        layout: ChannelLayout,
        source_origin: u64,
        source_frames: u64,
        blocks: Vec<LocalPeakRmsBlock>,
    ) -> Result<Self, BlobError> {
        let channels = layout.channels();
        let processed_rate = processed_rate(source_rate)?;
        let processed_frames = processed_frames(
            source_frames
                .checked_sub(source_origin)
                .ok_or(BlobError::Corrupt)?,
        )?;
        if channels == 0 || source_frames > consts::LOCAL_MAX_EXACT {
            return Err(BlobError::Corrupt);
        }
        let coverage = validate_blocks(
            processed_rate,
            processed_frames,
            source_frames,
            source_origin,
            channels,
            &blocks,
        )?;
        Ok(Self {
            source_rate,
            processed_rate,
            layout,
            source_frames,
            source_origin,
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

    /// Native start and end contexts that keep processed frame zero at source zero.
    #[must_use]
    pub fn delay_frames(&self) -> (u64, u64) {
        (
            u64::try_from(consts::LOCAL_CENTER).expect("fixed filter center"),
            u64::try_from(consts::LOCAL_LOOKAHEAD).expect("fixed filter lookahead"),
        )
    }

    #[must_use]
    pub const fn layout(&self) -> ChannelLayout {
        self.layout
    }

    /// Raw source frame for processed frame zero.
    #[must_use]
    pub const fn mapping_offset(&self) -> u64 {
        self.source_origin
    }

    /// Measurement method identity.
    #[must_use]
    pub const fn method(&self) -> &'static str {
        consts::LOCAL_METHOD
    }

    /// Canonical oversampling profile identity.
    #[must_use]
    pub const fn profile(&self) -> &'static str {
        consts::LOCAL_PROFILE
    }

    /// End of the processed clock. Coverage can exclude unmeasured frames.
    #[must_use]
    pub const fn processed_frames(&self) -> u64 {
        self.processed_frames
    }

    /// Number of processed frames in valid measured blocks.
    #[must_use]
    pub fn measured_frames(&self) -> u64 {
        self.blocks
            .iter()
            .map(|block| block.processed.end - block.processed.start)
            .sum()
    }

    /// Processed sample rate of the four-times clock.
    #[must_use]
    pub const fn processed_sample_rate(&self) -> NonZeroU32 {
        self.processed_rate
    }

    /// Raw native frame and quarter-frame phase for a processed frame.
    #[must_use]
    pub fn source_frame(&self, processed: u64) -> Option<(u64, u64)> {
        let ratio = u64::from(consts::LOCAL_OVERSAMPLE);
        (processed < self.processed_frames)
            .then_some((self.source_origin + processed / ratio, processed % ratio))
    }

    /// Raw source frontier admitted by this series.
    #[must_use]
    pub const fn source_frames(&self) -> u64 {
        self.source_frames
    }

    /// Map processed bounds onto the zero-aligned source clock.
    #[must_use]
    pub fn source_range(&self, processed: Range<u64>) -> Option<Range<u64>> {
        if processed.is_empty() || processed.end > self.processed_frames {
            return None;
        }
        let mapped = source_span(processed, self.source_origin);
        (mapped.start < mapped.end && mapped.end <= self.source_frames).then_some(mapped)
    }

    /// Native source sample rate.
    #[must_use]
    pub const fn source_sample_rate(&self) -> NonZeroU32 {
        self.source_rate
    }
}

pub(crate) fn media_frame(rate: NonZeroU32, time: Duration) -> Option<u64> {
    let spec = AudioSpec::new(ChannelLayout::MONO, rate);
    let frame = spec.frame_at(time).ok()?;
    (time.abs_diff(spec.duration_for(frame).ok()?) <= Duration::from_nanos(1)).then_some(frame)
}

fn processed_rate(source_rate: NonZeroU32) -> Result<NonZeroU32, BlobError> {
    source_rate
        .get()
        .checked_mul(consts::LOCAL_OVERSAMPLE)
        .and_then(NonZeroU32::new)
        .ok_or(BlobError::Corrupt)
}

fn processed_frames(source_frames: u64) -> Result<u64, BlobError> {
    source_frames
        .checked_mul(u64::from(consts::LOCAL_OVERSAMPLE))
        .filter(|frames| *frames <= consts::LOCAL_MAX_EXACT)
        .ok_or(BlobError::Corrupt)
}

fn validate_blocks(
    processed_rate: NonZeroU32,
    processed_frames: u64,
    source_frames: u64,
    source_origin: u64,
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
        let samples = frames
            .checked_mul(u64::from(channels))
            .filter(|count| *count <= consts::LOCAL_MAX_EXACT)
            .and_then(|count| count.to_f64())
            .ok_or(BlobError::Corrupt)?;
        if range.start % block_len != 0
            || range.end > processed_frames
            || previous_end.is_some_and(|end| range.start < end)
            || !valid_power_sum(block.peak, block.power * samples, samples)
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
        let mapped = source_span(range, source_origin);
        if mapped.start >= mapped.end || mapped.end > source_frames {
            return Err(BlobError::Corrupt);
        }
        coverage.insert(mapped);
        previous_end = Some(block.range().end);
    }
    Ok(coverage)
}

fn source_span(processed: Range<u64>, origin: u64) -> Range<u64> {
    (origin + processed.start / u64::from(consts::LOCAL_OVERSAMPLE))
        ..(origin + processed.end.div_ceil(u64::from(consts::LOCAL_OVERSAMPLE)))
}

fn power_exceeds_peak(peak: f64, power: f64) -> bool {
    let limit = peak * peak;
    let slack = limit.abs() * consts::LOCAL_POWER_SLACK;
    (peak == 0.0) != (power == 0.0) || !limit.is_finite() || power > limit + slack
}

pub(crate) fn valid_power_sum(peak: f64, sum: f64, samples: f64) -> bool {
    if samples == 0.0 || peak == 0.0 {
        return peak == 0.0 && sum == 0.0;
    }
    let square = peak * peak;
    peak > 0.0
        && square > 0.0
        && sum.is_finite()
        && sum >= square - square * consts::LOCAL_POWER_SLACK
        && !power_exceeds_peak(peak, sum / samples)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;

    use super::{LocalPeakRms, LocalPeakRmsBlock, consts};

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
            0,
            150,
            vec![block(0, 200, 0.0, 0.0), block(400, 600, 1.5, 1.0)],
        )
        .expect("sparse series");
        assert_eq!(series.processed_sample_rate().get(), 400);
        assert_eq!(series.processed_frames(), 600);
        assert_eq!(series.profile(), consts::LOCAL_PROFILE);
        assert_eq!(series.delay_frames(), (31, 32));
        assert_eq!(series.mapping_offset(), 0);
        assert_eq!(series.source_frame(8), Some((2, 0)));
        assert_eq!(series.source_frame(11), Some((2, 3)));
        assert_eq!(series.source_range(1..1), None);
        assert_eq!(series.source_range(1..601), None);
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
    fn block_power_accounts_for_each_channel_and_the_actual_tail() {
        let series = |power| {
            LocalPeakRms::new(
                hz(100),
                ChannelLayout::STEREO,
                0,
                1,
                vec![block(0, 4, 1.0, power)],
            )
        };
        assert!(series(0.125).is_ok());
        assert!(series(0.125 - 1e-16).is_ok());
        assert!(series(0.1).is_err());
        assert!(series(1.0).is_ok());
        assert!(LocalPeakRmsBlock::new(0..4, 1.0, 0.0).is_err());
        assert!(LocalPeakRmsBlock::new(0..4, 0.0, f64::MIN_POSITIVE).is_err());
        assert!(LocalPeakRmsBlock::new(0..4, f64::MAX, 1.0).is_err());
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
                0,
                100,
                vec![block(0, 200, 0.5, 0.1), block(100, 200, 0.5, 0.1)]
            )
            .is_err()
        );
        assert!(LocalPeakRms::new(rate, layout, 0, 100, vec![block(0, 100, 0.5, 0.1)]).is_err());
        assert!(LocalPeakRms::new(rate, layout, 0, 100, vec![block(50, 200, 0.5, 0.1)]).is_err());
        assert!(
            LocalPeakRms::new(
                rate,
                layout,
                0,
                100,
                vec![block(0, 200, 0.5, 0.1), block(0, 200, 0.4, 0.1)]
            )
            .is_err()
        );
        assert!(
            LocalPeakRms::new(rate, ChannelLayout::unspecified(0), 0, 100, Vec::new()).is_err()
        );
        assert!(LocalPeakRms::new(rate, layout, 0, (1 << 53) / 4 + 1, Vec::new()).is_err());
    }
}
