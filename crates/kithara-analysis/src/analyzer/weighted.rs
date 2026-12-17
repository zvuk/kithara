use std::{collections::VecDeque, f64::consts::PI, num::NonZeroU32, ops::Range};

use kithara_dsp::filter::Coefficients;
use kithara_signal::ChannelLayout;
use num_traits::ToPrimitive;

use crate::{
    BlobError,
    artifact::{WeightedLoudness, WeightedPower, WeightedPreparation, weighted},
    consts::K_WINDOW_SECONDS,
    progress::ContinuousResume,
};

type PowerSeries = Vec<(Range<u64>, f64)>;

pub(super) fn coefficients(rate_hz: f64) -> [Coefficients<f64>; 2] {
    const SHELF_HZ: f64 = 1_681.974_450_955_533;
    const SHELF_Q: f64 = 0.707_175_236_955_419_6;
    const SHELF_GAIN_DB: f64 = 3.999_843_853_973_347;
    const SHELF_VB_EXPONENT: f64 = 0.499_666_774_154_541_6;
    const RLB_HZ: f64 = 38.135_470_876_024_44;
    const RLB_Q: f64 = 0.500_327_037_323_877_3;

    let shelf = {
        let k = (PI * SHELF_HZ / rate_hz).tan();
        let vh = 10.0_f64.powf(SHELF_GAIN_DB / 20.0);
        let vb = vh.powf(SHELF_VB_EXPONENT);
        let q = SHELF_Q;
        let a0 = 1.0 + k / q + k * k;
        Coefficients {
            b0: (vh + vb * k / q + k * k) / a0,
            b1: 2.0 * (k * k - vh) / a0,
            b2: (vh - vb * k / q + k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
        }
    };
    let highpass = {
        let k = (PI * RLB_HZ / rate_hz).tan();
        let q = RLB_Q;
        let a0 = 1.0 + k / q + k * k;
        Coefficients {
            b0: 1.0,
            b1: -2.0,
            b2: 1.0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
        }
    };
    [shelf, highpass]
}

fn frames_f64(frames: u64) -> Result<f64, BlobError> {
    frames
        .to_f64()
        .filter(|_| frames > 0 && frames < 1 << 53)
        .ok_or(BlobError::TooLarge)
}

fn apply(coef: Coefficients<f64>, x: f64, s0: &mut f64, s1: &mut f64) -> f64 {
    let y = coef.b0.mul_add(x, *s0);
    let next_s0 = coef.b1.mul_add(x, *s1 - coef.a1 * y);
    *s1 = coef.b2.mul_add(x, -(coef.a2 * y));
    *s0 = next_s0;
    y
}

struct DirectForm {
    coeffs: [Coefficients<f64>; 2],
    delays: Vec<[f64; 4]>,
}

impl DirectForm {
    fn new(rate_hz: f64) -> Self {
        Self {
            coeffs: coefficients(rate_hz),
            delays: Vec::new(),
        }
    }

    fn frame(
        &mut self,
        input: &[f32],
        weight: impl Fn(usize) -> f64,
    ) -> Result<(f64, f64, f64), BlobError> {
        if self.delays.is_empty() {
            self.delays.resize(input.len(), [0.0; 4]);
        }
        if input.is_empty() || input.len() != self.delays.len() {
            return Err(BlobError::Corrupt);
        }
        let (mut raw, mut weighted, mut sum) = (0.0, 0.0, 0.0);
        for (channel, (sample, delay)) in input.iter().zip(&mut self.delays).enumerate() {
            let [s0, s1, s2, s3] = delay;
            let sample = f64::from(*sample);
            let value = apply(self.coeffs[0], sample, s0, s1);
            let value = apply(self.coeffs[1], value, s2, s3);
            let square = value * value;
            raw += sample * sample;
            sum += square;
            weighted += weight(channel) * square;
        }
        Ok((raw, weighted, sum))
    }

    fn restore(&mut self, delays: Vec<[f64; 4]>) -> Result<(), BlobError> {
        if delays.iter().flatten().any(|state| !state.is_finite()) {
            return Err(BlobError::Corrupt);
        }
        self.delays = delays;
        Ok(())
    }
}

/// A bounded three-second power history, plus one rounding-context frame.
struct PowerRing {
    rate: u64,
    span: u64,
    frames: u64,
    next_k: u64,
    samples: VecDeque<f64>,
}

impl PowerRing {
    fn new(rate: u64) -> Self {
        Self {
            rate,
            span: rate * K_WINDOW_SECONDS,
            frames: 0,
            next_k: weighted::first_window_step(),
            samples: VecDeque::new(),
        }
    }

    fn push(&mut self, q: f64) -> Result<PowerSeries, BlobError> {
        if !q.is_finite() || q < 0.0 {
            return Err(BlobError::Corrupt);
        }
        self.frames = self.frames.checked_add(1).ok_or(BlobError::TooLarge)?;
        self.samples.push_back(q);
        let cap = usize::try_from(self.span + 1).map_err(|_| BlobError::TooLarge)?;
        if self.samples.len() > cap {
            self.samples.pop_front();
        }
        let last = self.frames.checked_mul(10).ok_or(BlobError::TooLarge)? / self.rate;
        let mut windows: PowerSeries = Vec::new();
        while self.next_k <= last {
            let end = weighted::window_end(self.next_k, self.rate).ok_or(BlobError::Corrupt)?;
            let start = end.checked_sub(self.span).ok_or(BlobError::Corrupt)?;
            let tail = usize::try_from(self.frames - end).map_err(|_| BlobError::TooLarge)?;
            let len = usize::try_from(self.span).map_err(|_| BlobError::TooLarge)?;
            let sum: f64 = self.samples.iter().rev().skip(tail).take(len).sum();
            windows.push((start..end, sum / frames_f64(self.span)?));
            self.next_k += 1;
        }
        Ok(windows)
    }
}

struct BarAcc {
    range: Range<u64>,
    sum: f64,
}

impl BarAcc {
    fn note(&mut self, frame: u64, q: f64) {
        if self.range.contains(&frame) {
            self.sum += q;
        }
    }

    fn power(&self, cursor: u64) -> Result<Option<f64>, BlobError> {
        if cursor < self.range.end {
            return Ok(None);
        }
        Ok(Some(
            self.sum / frames_f64(self.range.end - self.range.start)?,
        ))
    }
}

pub(super) struct WeightedStream {
    rate: NonZeroU32,
    preparation: WeightedPreparation,
    bars: Vec<BarAcc>,
    bar_at: usize,
    ring: PowerRing,
    filter: DirectForm,
    windows: PowerSeries,
}

impl WeightedStream {
    pub(super) fn capture(&self, lead: &[f32]) -> ContinuousResume {
        ContinuousResume {
            revision: self.preparation.revision(),
            cursor: self.cursor(),
            bars: self
                .bars
                .iter()
                .map(|bar| (bar.range.clone(), bar.sum))
                .collect(),
            samples: self.ring.samples.iter().copied().collect::<Box<[_]>>(),
            windows: self.windows.clone(),
            delays: self.filter.delays.clone(),
            lead: lead.to_vec().into_boxed_slice(),
        }
    }

    pub(super) fn cursor(&self) -> u64 {
        self.ring.frames
    }

    pub(super) fn filter_frame(
        &mut self,
        input: &[f32],
        weight: impl Fn(usize) -> f64,
    ) -> Result<(f64, f64, f64), BlobError> {
        self.filter.frame(input, weight)
    }

    pub(super) fn observe(&mut self, q: f64) -> Result<(), BlobError> {
        let frame = self.ring.frames;
        while self.bar_at < self.bars.len() && self.bars[self.bar_at].range.end <= frame {
            self.bar_at += 1;
        }
        if let Some(bar) = self.bars.get_mut(self.bar_at) {
            bar.note(frame, q);
        }
        self.windows.extend(self.ring.push(q)?);
        Ok(())
    }

    pub(super) fn prepare(rate: NonZeroU32, preparation: WeightedPreparation) -> Self {
        let ring = PowerRing::new(u64::from(rate.get()));
        let bars = preparation
            .bars()
            .iter()
            .cloned()
            .map(|range| BarAcc { range, sum: 0.0 })
            .collect();
        Self {
            filter: DirectForm::new(f64::from(rate.get())),
            rate,
            preparation,
            bars,
            bar_at: 0,
            ring,
            windows: Vec::new(),
        }
    }

    pub(super) fn restore(&mut self, state: ContinuousResume) -> Result<(), BlobError> {
        if state.revision != self.preparation.revision()
            || state.bars.len() != self.bars.len()
            || state
                .bars
                .iter()
                .zip(&self.bars)
                .any(|(saved, bar)| saved.0 != bar.range)
        {
            return Err(BlobError::Corrupt);
        }
        let cap = self.ring.span + 1;
        let samples = u64::try_from(state.samples.len()).map_err(|_| BlobError::TooLarge)?;
        if samples != state.cursor.min(cap)
            || !state.samples.iter().all(|q| q.is_finite() && *q >= 0.0)
        {
            return Err(BlobError::Corrupt);
        }
        self.bars = state
            .bars
            .into_iter()
            .map(|(range, sum)| {
                if !sum.is_finite() || sum < 0.0 || (range.start >= state.cursor && sum != 0.0) {
                    return Err(BlobError::Corrupt);
                }
                Ok(BarAcc { range, sum })
            })
            .collect::<Result<_, _>>()?;
        self.bar_at = self
            .bars
            .partition_point(|bar| bar.range.end <= state.cursor);
        self.windows = state.windows;
        self.ring.frames = state.cursor;
        self.ring.next_k =
            (state.cursor.checked_mul(10).ok_or(BlobError::TooLarge)? / self.ring.rate + 1)
                .max(weighted::first_window_step());
        self.ring.samples = state.samples.into_vec().into();
        self.filter.restore(state.delays)?;
        Ok(())
    }

    pub(super) fn snapshot(&self, layout: ChannelLayout) -> Result<WeightedLoudness, BlobError> {
        let channels = layout.channels();
        if !self.filter.delays.is_empty() && usize::from(channels) != self.filter.delays.len() {
            return Err(BlobError::Corrupt);
        }
        let bars = self
            .bars
            .iter()
            .map(|bar| WeightedPower::new(bar.range.clone(), bar.power(self.cursor())?, channels))
            .collect::<Result<Vec<_>, _>>()?;
        let windows = self
            .windows
            .iter()
            .map(|(range, power)| WeightedPower::new(range.clone(), Some(*power), channels))
            .collect::<Result<Vec<_>, _>>()?;
        WeightedLoudness::new(
            self.rate,
            layout,
            self.preparation.revision(),
            self.cursor(),
            bars,
            windows,
        )
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{
        ChannelLayout, NonZeroU32, PowerRing, PowerSeries, WeightedPreparation, WeightedStream,
    };

    #[kithara::test]
    fn mono_filter_state_cannot_publish_a_stereo_snapshot() {
        let rate = NonZeroU32::new(48_000).expect("native rate");
        let mut stream = WeightedStream::prepare(
            rate,
            WeightedPreparation::new(1, Vec::new()).expect("no bars"),
        );
        assert!(stream.snapshot(ChannelLayout::STEREO).is_ok());
        stream.filter_frame(&[0.0], |_| 1.0).expect("mono frame");
        stream.observe(0.0).expect("power");
        assert!(stream.snapshot(ChannelLayout::STEREO).is_err());
        assert!(stream.snapshot(ChannelLayout::MONO).is_ok());
    }

    #[kithara::test]
    fn loud_energy_leaves_an_all_zero_window_at_exactly_zero() {
        let mut ring = PowerRing::new(10);
        for _ in 0..30 {
            ring.push(1.0e16).expect("loud");
        }
        let mut last = None;
        for _ in 0..30 {
            if let Some(window) = ring.push(0.0).expect("silence").pop() {
                last = Some(window);
            }
        }
        let (_, power) = last.expect("window");
        assert_eq!(power, 0.0);
    }

    #[kithara::test]
    fn a_one_hertz_plateau_emits_only_k_through_the_floor() {
        let mut ring = PowerRing::new(1);
        let mut windows: PowerSeries = Vec::new();
        for _ in 0..4 {
            windows.extend(ring.push(0.0).expect("sample"));
        }
        assert_eq!(windows.len(), 11);
        assert!(
            windows[..5]
                .iter()
                .all(|(range, power)| *range == (0..3) && *power == 0.0)
        );
        assert!(
            windows[5..]
                .iter()
                .all(|(range, power)| *range == (1..4) && *power == 0.0)
        );
    }
}
