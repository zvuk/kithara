use std::{num::NonZeroU32, ops::Range};

use kithara_beat::BeatGridState;
use kithara_signal::{AudioSpec, ChannelLayout, FrameCoverage};
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use crate::{BeatSnapshot, EnergyMap, TrackAnalysis, WeightedPower};

/// Source-frame bar and its bass occupancy. Incomplete coverage gives `None`.
pub type BassBarOccupancy = (Range<u64>, Option<f64>);

/// Low-band windows of one [`EnergyMap`], clipped to measured coverage.
struct BassWindows<'map> {
    map: &'map EnergyMap,
    query: Range<u64>,
    bin: usize,
    last: usize,
    cursor: u64,
}

impl EnergyMap {
    /// Low-band `dBFS` windows in `range`, clipped to measured coverage.
    ///
    /// Each item is a covered source-frame span and the stored low-band level.
    /// An empty or reversed range yields no windows.
    pub fn bass_windows(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, f32)> + '_ {
        let step = u64::from(self.step_frames().get());
        let len = self.samples().len();
        let (bin, last) = if range.start >= range.end {
            (len, len)
        } else {
            let first = usize::try_from(range.start / step).unwrap_or(len).min(len);
            let last = usize::try_from(range.end.div_ceil(step))
                .unwrap_or(len)
                .min(len);
            (first, last)
        };
        BassWindows {
            map: self,
            query: range,
            bin,
            last,
            cursor: 0,
        }
    }

    /// Share of measured frames in `range` whose low-band level meets `threshold_db`.
    ///
    /// Occupancy weights each window by covered frames. `None` means the range
    /// has no measured frames, or `threshold_db` is not finite.
    #[must_use]
    pub fn bass_occupancy(&self, range: Range<u64>, threshold_db: f32) -> Option<f64> {
        occupancy(self.bass_windows(range), threshold_db)
    }
}

impl<Rate: Copy + Into<Option<NonZeroU32>>> TrackAnalysis<Rate> {
    /// Low-band `dBFS` windows of this snapshot, clipped to snapshot coverage.
    pub fn bass_windows(&self, range: Range<u64>) -> impl Iterator<Item = (Range<u64>, f32)> + '_ {
        self.source_energy()
            .into_iter()
            .flat_map(move |energy| energy.bass_windows(range.clone()))
            .flat_map(move |(span, db)| clip_coverage(self.coverage(), span, db))
    }

    /// Snapshot occupancy of low-band windows in `range` at `threshold_db`.
    #[must_use]
    pub fn bass_occupancy(&self, range: Range<u64>, threshold_db: f32) -> Option<f64> {
        occupancy(self.bass_windows(range), threshold_db)
    }

    /// Per-bar low-band occupancy on the confirmed source grid.
    ///
    /// The first value is the confirmed source-grid revision. Each bar is a
    /// source-frame range. Occupancy is `None` when that bar lacks full
    /// coverage. `None` means meter, origin, grid, or energy is missing.
    /// Only consecutive listed bar boundaries form a bar. No duration tail is added.
    ///
    /// Extrapolated endpoints do not form measured bars.
    #[must_use]
    pub fn bass_per_bar(&self, threshold_db: f32) -> Option<(u64, Vec<BassBarOccupancy>)> {
        if !threshold_db.is_finite() {
            return None;
        }
        let (revision, bars) = self.source_bars()?;
        let energy = self.source_energy()?;
        let measured = bars
            .into_iter()
            .map(|bar| {
                let occupancy = (self.coverage().covers(&bar) && energy.coverage().covers(&bar))
                    .then(|| energy.bass_occupancy(bar.clone(), threshold_db))
                    .flatten();
                (bar, occupancy)
            })
            .collect();
        Some((revision, measured))
    }

    /// This snapshot's bass occupancy with its native K power on `range`.
    ///
    /// Both readings keep their own methods. The join does not compute a
    /// K-weighted reference, a percentile, or candidate eligibility.
    /// Rates, layouts, and revisions must match. Incomplete bass coverage stays `None`.
    /// `revision` names prepared source geometry, independent of the publication counter.
    #[must_use]
    pub fn bass_weighted(
        &self,
        range: Range<u64>,
        revision: u64,
        threshold_db: f32,
    ) -> Option<(Option<f64>, &WeightedPower)> {
        let weighted = self.weighted_loudness()?;
        let energy = self.source_energy()?;
        if Some(weighted.sample_rate()) != self.source_sample_rate().into()
            || weighted.revision() != revision
            || energy.channel_layout() != Some(weighted.layout())
            || self
                .grid()
                .is_some_and(|grid| grid.as_raw().revision != weighted.revision())
        {
            return None;
        }
        let power = weighted
            .bars()
            .iter()
            .chain(weighted.windows())
            .find(|window| window.range() == range)?;
        let occupancy = (self.coverage().covers(&range) && energy.coverage().covers(&range))
            .then(|| self.bass_occupancy(range, threshold_db))
            .flatten();
        Some((occupancy, power))
    }

    fn source_energy(&self) -> Option<&EnergyMap> {
        self.energy()
            .filter(|energy| Some(energy.sample_rate()) == self.source_sample_rate().into())
    }

    /// Source-frame bars from confirmed meter, listed downbeats, and media origin.
    fn source_bars(&self) -> Option<(u64, Vec<Range<u64>>)> {
        let grid = self.grid()?;
        if grid.as_raw().state != BeatGridState::Final {
            return None;
        }
        let meter = grid.as_raw().meter?;
        let sample_rate = self.source_sample_rate().into()?;
        let origin = AudioSpec::new(ChannelLayout::unspecified(1), sample_rate)
            .frame_at(self.media_origin()?)
            .ok()?;
        let rate = f64::from(sample_rate.get());
        let geometry = grid.geometry();
        let evidence = self.beat().and_then(BeatSnapshot::evidence);
        let bars = geometry
            .downbeats()
            .windows(2)
            .filter(|pair| {
                pair[1].ordinal.checked_sub(pair[0].ordinal)
                    == Some(i64::from(meter.beats_per_bar.get()))
                    && pair.iter().all(|beat| {
                        !evidence.is_some_and(|evidence| evidence.is_extrapolated(beat.ordinal))
                    })
            })
            .filter_map(|pair| {
                let start = origin.checked_add(media_frame(pair[0].at, rate)?)?;
                let end = origin.checked_add(media_frame(pair[1].at, rate)?)?;
                (start < end).then_some(start..end)
            })
            .collect();
        Some((grid.as_raw().revision, bars))
    }
}

impl Iterator for BassWindows<'_> {
    type Item = (Range<u64>, f32);

    fn next(&mut self) -> Option<Self::Item> {
        let step = u64::from(self.map.step_frames().get());
        while self.bin < self.last {
            let index = self.bin;
            let start = u64::try_from(index).ok()?.checked_mul(step)?;
            let bin = start.max(self.query.start)..(start.saturating_add(step)).min(self.query.end);
            if bin.start >= bin.end {
                self.advance_bin();
                continue;
            }
            let Some(db) = self.map.band_db(EnergyMap::LOW_BAND_CHANNEL, index) else {
                self.advance_bin();
                continue;
            };
            let remaining = self.cursor.max(bin.start)..bin.end;
            if remaining.start < remaining.end
                && let Some(span) = self.map.coverage().overlapping(&remaining).next()
            {
                let clipped = span.start.max(remaining.start)..span.end.min(bin.end);
                if clipped.start < clipped.end {
                    self.cursor = clipped.end;
                    return Some((clipped, db));
                }
            }
            self.advance_bin();
        }
        None
    }
}

impl BassWindows<'_> {
    fn advance_bin(&mut self) {
        self.bin = self.bin.saturating_add(1);
        self.cursor = 0;
    }
}

fn occupancy(windows: impl Iterator<Item = (Range<u64>, f32)>, threshold_db: f32) -> Option<f64> {
    if !threshold_db.is_finite() {
        return None;
    }
    let mut occupied = 0_u64;
    let mut measured = 0_u64;
    for (span, db) in windows {
        let frames = span.end.saturating_sub(span.start);
        measured = measured.saturating_add(frames);
        if db >= threshold_db {
            occupied = occupied.saturating_add(frames);
        }
    }
    if measured == 0 {
        return None;
    }
    Some(occupied.to_f64()? / measured.to_f64()?)
}

fn clip_coverage(
    coverage: &RangeSet<u64>,
    mut span: Range<u64>,
    db: f32,
) -> impl Iterator<Item = (Range<u64>, f32)> + '_ {
    std::iter::from_fn(move || {
        if span.start >= span.end {
            return None;
        }
        let run = coverage.overlapping(&span).next()?;
        let clipped = run.start.max(span.start)..run.end.min(span.end);
        span.start = clipped.end;
        Some((clipped, db))
    })
}

fn media_frame(seconds: f64, rate: f64) -> Option<u64> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    (seconds * rate).round().to_u64()
}
