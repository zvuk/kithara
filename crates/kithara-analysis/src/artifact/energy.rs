use std::{num::NonZeroU32, ops::Range};

use kithara_platform::time::Duration;
use kithara_signal::{AudioSpec, ChannelLayout};
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use crate::{BeatGridModel, BlobError, consts};

/// Quantized source-addressed raw power, independent of analysis engines.
/// Each value is the mean per-channel power of the native mono or stereo source.
/// Channels are broadband followed by the layout's four or five bands in frequency order.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct EnergyMap {
    rate: NonZeroU32,
    step: NonZeroU32,
    layout: Option<ChannelLayout>,
    bands: usize,
    db: Range<f32>,
    coverage: RangeSet<u64>,
    values: Vec<[u8; consts::ENERGY_CHANNELS]>,
}

impl EnergyMap {
    /// Broadband plus the most bands any layout measures; slots past
    /// [`Self::channels`] stay zero.
    pub const CHANNELS: usize = consts::ENERGY_CHANNELS;

    /// Channel of the lowest measured band. Channel zero is broadband.
    pub const LOW_BAND_CHANNEL: usize = 1;

    /// Validate frame geometry, finite increasing dB limits and measured source ranges.
    /// `layout` is the pass's source layout, unknown until a range was admitted.
    ///
    /// # Errors
    /// Returns corruption for invalid geometry or coverage, or measured ranges
    /// without a measured layout. Also fails for band counts outside four or
    /// five, values in unmeasured slots, or oversized arrays.
    pub fn new(
        rate: NonZeroU32,
        layout: Option<ChannelLayout>,
        bands: usize,
        step: NonZeroU32,
        db: Range<f32>,
        values: Vec<[u8; Self::CHANNELS]>,
        coverage: RangeSet<u64>,
    ) -> Result<Self, BlobError> {
        if values.len() > consts::MAX_DECODED_ANALYSIS_BYTES / Self::CHANNELS {
            return Err(BlobError::TooLarge);
        }
        let horizon = u64::try_from(values.len())
            .ok()
            .and_then(|len| len.checked_mul(u64::from(step.get())))
            .ok_or(BlobError::Corrupt)?;
        if !db.start.is_finite()
            || !db.end.is_finite()
            || db.start >= db.end
            || !(db.end - db.start).is_finite()
            || coverage.iter().any(|span| span.end > horizon)
            || !matches!(bands, 4 | 5)
            || values
                .iter()
                .any(|value| value[bands + 1..].iter().any(|slot| *slot != 0))
            || layout.is_some_and(|layout| layout.channels() == 0)
            || (!coverage.is_empty() && !layout.is_some_and(Self::measures))
        {
            return Err(BlobError::Corrupt);
        }
        Ok(Self {
            rate,
            step,
            layout,
            bands,
            db,
            coverage,
            values,
        })
    }

    /// Read one channel: zero is broadband, band `n` in frequency order is `1 + n`.
    /// Unmeasured bins and out-of-range channel or bin indices return `None`.
    #[must_use]
    pub fn band_db(&self, channel: usize, index: usize) -> Option<f32> {
        let sample = *self
            .values
            .get(index)?
            .get(..self.channels())?
            .get(channel)?;
        let start = u64::try_from(index)
            .ok()?
            .checked_mul(u64::from(self.step.get()))?;
        self.coverage
            .overlapping(&(start..start + u64::from(self.step.get())))
            .next()?;
        Some(self.db.start + f32::from(sample) / 255.0 * (self.db.end - self.db.start))
    }

    /// Bands measured after the broadband channel: four or five.
    #[must_use]
    pub const fn bands(&self) -> usize {
        self.bands
    }

    #[must_use]
    pub const fn channel_layout(&self) -> Option<ChannelLayout> {
        self.layout
    }

    /// Native source layout the powers describe, or `None` before any admitted range.
    /// Broadband plus the measured bands.
    #[must_use]
    pub const fn channels(&self) -> usize {
        self.bands + 1
    }

    #[must_use]
    pub const fn coverage(&self) -> &RangeSet<u64> {
        &self.coverage
    }

    #[must_use]
    pub fn db_range(&self) -> Range<f32> {
        self.db.clone()
    }

    /// Summarize listed media-time bars after explicitly mapping media zero to source time.
    /// Each bounded listed bar yields a profile, or `None` when it is uncovered.
    #[must_use]
    pub fn energy_per_bar(
        &self,
        grid: &BeatGridModel,
        media_origin: Duration,
    ) -> Vec<Option<Vec<f32>>> {
        let Ok(origin) =
            AudioSpec::new(ChannelLayout::unspecified(1), self.rate).frame_at(media_origin)
        else {
            return Vec::new();
        };
        let Some(origin) = origin
            .to_f64()
            .map(|frame| frame / f64::from(self.rate.get()))
        else {
            return Vec::new();
        };
        let grid = grid.geometry();
        grid.downbeats()
            .iter()
            .enumerate()
            .filter_map(|(index, beat)| {
                let end = grid
                    .downbeats()
                    .get(index + 1)
                    .map(|next| next.at)
                    .or_else(|| grid.duration())?;
                (end > beat.at).then(|| self.mean_db_in_range(beat.at + origin..end + origin))
            })
            .collect()
    }

    /// Whether measured bin `index` holds the source's first frame. Its first
    /// window has no pre-roll to settle the band filters, so its band powers
    /// are lower bounds, unlike every later bin.
    #[must_use]
    pub fn is_context_limited(&self, index: usize) -> bool {
        index == 0 && self.band_db(0, 0).is_some()
    }

    /// Average linear power over covered source time, then return one dB level per channel.
    #[must_use]
    pub fn mean_db_in_range(&self, seconds: Range<f64>) -> Option<Vec<f32>> {
        let (range, bins) = self.query_range(seconds)?;
        let step = u64::from(self.step.get());
        let mut sum = [0.0_f64; Self::CHANNELS];
        let mut count = 0_u64;
        let mut scale = [f64::from(self.db.start); Self::CHANNELS];
        for index in bins {
            let start = u64::try_from(index).ok()?.checked_mul(step)?;
            let bin = start.max(range.start)..(start + step).min(range.end);
            let frames: u64 = self
                .coverage
                .overlapping(&bin)
                .map(|span| span.end.min(bin.end) - span.start.max(bin.start))
                .sum();
            if frames == 0 {
                continue;
            }
            count += frames;
            for (channel, target) in sum.iter_mut().enumerate().take(self.channels()) {
                if let Some(db) = self.band_db(channel, index) {
                    let db = f64::from(db);
                    let maximum = scale[channel].max(db);
                    *target = *target * 10.0_f64.powf((scale[channel] - maximum) / 10.0)
                        + frames.to_f64()? * 10.0_f64.powf((db - maximum) / 10.0);
                    scale[channel] = maximum;
                }
            }
        }
        if count == 0 {
            return None;
        }
        sum.iter()
            .zip(scale)
            .take(self.channels())
            .map(|(power, scale)| (scale + 10.0 * (power / count.to_f64()?).log10()).to_f32())
            .collect()
    }

    /// Whether the shared stereo window pass measures every channel of `layout`.
    pub(crate) const fn measures(layout: ChannelLayout) -> bool {
        matches!(layout.channels(), 1 | 2)
    }

    /// Validate seconds and map them to source frames and intersecting stored bins.
    fn query_range(&self, seconds: Range<f64>) -> Option<(Range<u64>, Range<usize>)> {
        if !seconds.start.is_finite()
            || !seconds.end.is_finite()
            || seconds.start < 0.0
            || seconds.start >= seconds.end
        {
            return None;
        }
        let rate = f64::from(self.rate.get());
        let range =
            (seconds.start * rate).floor().to_u64()?..(seconds.end * rate).ceil().to_u64()?;
        let step = u64::from(self.step.get());
        let first = usize::try_from(range.start / step)
            .ok()?
            .min(self.values.len());
        let last = usize::try_from(range.end.div_ceil(step))
            .ok()?
            .min(self.values.len());
        Some((range, first..last))
    }

    #[must_use]
    pub const fn sample_rate(&self) -> NonZeroU32 {
        self.rate
    }

    #[must_use]
    pub fn samples(&self) -> &[[u8; Self::CHANNELS]] {
        &self.values
    }

    #[must_use]
    pub const fn step_frames(&self) -> NonZeroU32 {
        self.step
    }
}
