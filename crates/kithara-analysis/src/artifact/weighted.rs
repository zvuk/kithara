use std::{num::NonZeroU32, ops::Range};

use kithara_platform::sync::Arc;
use kithara_signal::ChannelLayout;

use crate::{BlobError, consts};

/// First cadence index that can close a three-second window.
#[must_use]
pub(crate) const fn first_window_step() -> u64 {
    consts::K_WINDOW_SECONDS * consts::K_CADENCE_STEPS_PER_SECOND
}

/// Ties-to-even end frame of cadence step `step` at `rate`.
///
/// `k * rate / 10` is rounded with half ties toward an even quotient. Steps stop
/// at `floor(10 * frames / rate)`; a later step whose rounded end still lies on
/// that plateau is not a window.
#[must_use]
pub(crate) fn window_end(step: u64, rate: u64) -> Option<u64> {
    if rate == 0 {
        return None;
    }
    let product = step.checked_mul(rate)?;
    let quot = product / consts::K_CADENCE_STEPS_PER_SECOND;
    let rem = product % consts::K_CADENCE_STEPS_PER_SECOND;
    if rem > 5 || (rem == 5 && quot % 2 == 1) {
        quot.checked_add(1)
    } else {
        Some(quot)
    }
}

/// Cadence cell containing a source frame, including rounded-down boundaries.
#[cfg(feature = "analysis-loudness")]
pub(crate) fn segment_index(frame: u64, rate: u64) -> Option<u64> {
    let mut index = frame
        .checked_mul(consts::K_CADENCE_STEPS_PER_SECOND)?
        .checked_div(rate)?;
    while window_end(index.checked_add(1)?, rate)? <= frame {
        index = index.checked_add(1)?;
    }
    Some(index)
}

/// Absolute source boundaries of one 100 ms cell.
#[cfg(feature = "analysis-loudness")]
pub(crate) fn segment_range(index: u64, rate: u64) -> Option<Range<u64>> {
    Some(window_end(index, rate)?..window_end(index.checked_add(1)?, rate)?)
}

fn validate_windows(rate: u64, covered: u64, windows: &[WeightedPower]) -> Result<(), BlobError> {
    let last = covered
        .checked_mul(consts::K_CADENCE_STEPS_PER_SECOND)
        .ok_or(BlobError::TooLarge)?
        / rate;
    let count = usize::try_from(last.saturating_sub(first_window_step() - 1))
        .map_err(|_| BlobError::TooLarge)?;
    if windows.len() != count {
        return Err(BlobError::Corrupt);
    }
    let span = rate * consts::K_WINDOW_SECONDS;
    for (offset, window) in windows.iter().enumerate() {
        let step = first_window_step() + u64::try_from(offset).map_err(|_| BlobError::TooLarge)?;
        let end = window_end(step, rate).ok_or(BlobError::Corrupt)?;
        if window.range != (end - span..end) {
            return Err(BlobError::Corrupt);
        }
    }
    Ok(())
}

fn validate_ranges<'a>(ranges: impl IntoIterator<Item = &'a Range<u64>>) -> Result<(), BlobError> {
    let mut previous_end = None;
    for range in ranges {
        if range.start >= range.end || previous_end.is_some_and(|end| range.start < end) {
            return Err(BlobError::Corrupt);
        }
        previous_end = Some(range.end);
    }
    Ok(())
}

/// Confirmed source-clock bars for one ordered K pass.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct WeightedPreparation {
    revision: u64,
    bars: Vec<Range<u64>>,
}

impl WeightedPreparation {
    /// Validate sorted, disjoint, nonempty source-frame bars.
    ///
    /// # Errors
    /// Returns corruption when a range is empty, reversed, unsorted, or overlapping.
    pub fn new(revision: u64, bars: Vec<Range<u64>>) -> Result<Self, BlobError> {
        validate_ranges(&bars)?;
        Ok(Self { revision, bars })
    }

    #[must_use]
    pub fn bars(&self) -> &[Range<u64>] {
        &self.bars
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

/// Mean-channel K power of one bar or one three-second window.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct WeightedPower {
    range: Range<u64>,
    power: Option<f64>,
    channels: u16,
}

impl WeightedPower {
    /// `power` is `None` while the range is incomplete and `Some(0.0)` for measured silence.
    ///
    /// # Errors
    /// Returns corruption for an empty range, a nonfinite or negative power, or zero channels.
    pub(crate) fn new(
        range: Range<u64>,
        power: Option<f64>,
        channels: u16,
    ) -> Result<Self, BlobError> {
        if range.start >= range.end
            || channels == 0
            || power.is_some_and(|power| !(power * f64::from(channels)).is_finite() || power < 0.0)
        {
            return Err(BlobError::Corrupt);
        }
        Ok(Self {
            range,
            power,
            channels,
        })
    }

    /// Channel-summed loudness of the mean-channel power. Silence and gaps stay `None`.
    #[must_use]
    pub fn lufs(&self) -> Option<f64> {
        self.power.filter(|power| *power > 0.0).map(|power| {
            consts::LOUDNESS_OFFSET + 10.0 * (f64::from(self.channels) * power).log10()
        })
    }

    /// Incomplete ranges are `None`. Measured silence is `Some(0.0)`.
    #[must_use]
    pub const fn power(&self) -> Option<f64> {
        self.power
    }

    #[must_use]
    pub fn range(&self) -> Range<u64> {
        self.range.clone()
    }
}

/// Immutable native-rate K powers for one source revision.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct WeightedLoudness {
    sample_rate: NonZeroU32,
    layout: ChannelLayout,
    revision: u64,
    covered_frames: u64,
    bars: Arc<[WeightedPower]>,
    windows: Arc<[WeightedPower]>,
}

impl WeightedLoudness {
    /// Rebuild a publication from persisted parts.
    ///
    /// # Errors
    /// Returns corruption when bars, windows, coverage, or channel identity disagree.
    pub(crate) fn new(
        rate: NonZeroU32,
        layout: ChannelLayout,
        revision: u64,
        covered: u64,
        bars: Vec<WeightedPower>,
        windows: Vec<WeightedPower>,
    ) -> Result<Self, BlobError> {
        let channels = layout.channels();
        if channels == 0 {
            return Err(BlobError::Corrupt);
        }
        validate_ranges(bars.iter().map(|bar| &bar.range))?;
        validate_windows(u64::from(rate.get()), covered, &windows)?;
        if windows
            .iter()
            .any(|window| window.channels != channels || window.power.is_none())
        {
            return Err(BlobError::Corrupt);
        }
        for bar in &bars {
            if bar.channels != channels || bar.power.is_some() != (bar.range.end <= covered) {
                return Err(BlobError::Corrupt);
            }
        }
        Ok(Self {
            sample_rate: rate,
            layout,
            revision,
            covered_frames: covered,
            bars: bars.into(),
            windows: windows.into(),
        })
    }

    /// The prepared bar when `revision` matches. Any other bound or revision is absent.
    #[must_use]
    pub fn bar(&self, range: Range<u64>, revision: u64) -> Option<&WeightedPower> {
        if revision != self.revision {
            return None;
        }
        self.bars.iter().find(|bar| bar.range == range)
    }

    #[must_use]
    pub fn bars(&self) -> &[WeightedPower] {
        &self.bars
    }

    #[must_use]
    pub const fn covered_frames(&self) -> u64 {
        self.covered_frames
    }

    #[must_use]
    pub const fn layout(&self) -> ChannelLayout {
        self.layout
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub const fn sample_rate(&self) -> NonZeroU32 {
        self.sample_rate
    }

    #[must_use]
    pub fn windows(&self) -> &[WeightedPower] {
        &self.windows
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::WeightedPreparation;

    #[kithara::test]
    fn preparation_rejects_unsorted_overlapping_and_empty_ranges() {
        let ok = WeightedPreparation::new(3, vec![0..10, 10..12, 20..21]).expect("adjacent bars");
        assert_eq!(ok.bars(), &[0..10, 10..12, 20..21]);
        for bars in [
            std::iter::once(std::ops::Range { start: 5, end: 4 }).collect(),
            std::iter::once(std::ops::Range { start: 5, end: 5 }).collect(),
            vec![0..2, 1..3],
            vec![4..6, 0..1],
        ] {
            assert!(WeightedPreparation::new(0, bars).is_err());
        }
    }
}
