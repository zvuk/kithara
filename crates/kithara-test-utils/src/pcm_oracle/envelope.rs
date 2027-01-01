use std::ops::Range;

use num_traits::AsPrimitive as _;

mod consts {
    pub(super) const MAX_TONE_FACTOR: f64 = 2.0;
    pub(super) const MIN_PERIOD: usize = 2;
    pub(super) const PAIR_CENTER_OFFSET: f64 = 2.0;
    pub(super) const PAIR_ORDER: usize = 4;
    pub(super) const SECOND_ORDER: usize = 2;
    pub(super) const TREND_FRAMES: usize = 6;
}

/// Sliding sums of squares. Each difference uses samples from one flank only.
#[derive(Default)]
pub(super) struct Envelope {
    frames: Range<usize>,
    level: f64,
    slope: f64,
    curvature: f64,
    trend: Trend,
}

impl Envelope {
    pub(super) fn slide(&mut self, pcm: &[f64], next: Range<usize>) {
        for i in self.frames.start..next.start.min(self.frames.end) {
            self.level -= pcm[i].powi(2);
            if i + 1 < self.frames.end {
                self.slope -= (pcm[i + 1] - pcm[i]).powi(2);
            }
            let tail = &pcm[i..self.frames.end];
            if let Some([a, b, c]) = tail.first_chunk::<3>() {
                self.curvature -= (c - 2.0 * b + a).powi(2);
            }
            if let Some(samples) = tail.first_chunk() {
                self.trend.update(samples, -1.0);
            }
        }
        for i in next.start.max(self.frames.end)..next.end {
            self.level += pcm[i].powi(2);
            if i > next.start {
                self.slope += (pcm[i] - pcm[i - 1]).powi(2);
            }
            let head = &pcm[next.start..=i];
            if let Some([a, b, c]) = head.last_chunk::<3>() {
                self.curvature += (c - 2.0 * b + a).powi(2);
            }
            if let Some(samples) = head.last_chunk() {
                self.trend.update(samples, 1.0);
            }
        }
        self.frames = next;
    }

    pub(super) fn rms(&self) -> f64 {
        root_mean(self.level, self.frames.len())
    }

    pub(super) fn slope_rms(&self) -> f64 {
        root_mean(self.slope, self.frames.len().saturating_sub(1))
    }

    pub(super) fn curvature_rms(&self) -> f64 {
        let count = self.frames.len().saturating_sub(consts::SECOND_ORDER);
        root_mean(self.curvature, count)
    }

    pub(super) fn predict(&self, after: &Self, pcm: &[f64], at: usize) -> (Prediction, Prediction) {
        let left = self.frames.len();
        let right = after.frames.len();
        let mut past = self.trend.prediction(left);
        let mut future = after.trend.prediction(right);
        let left_pair = matches!(past.model, Model::Pair { .. });
        let right_pair = matches!(future.model, Model::Pair { .. });
        if left_pair || right_pair {
            let span = &pcm[self.frames.start..after.frames.end];
            let gap = left.saturating_sub(1)..span.len() - right;
            if let Some((lag, noise)) = repeated_period(span, gap, self.slope + after.slope) {
                let cycle = Prediction {
                    model: Model::Cycle(lag),
                    noise,
                };
                if left_pair && at >= lag {
                    past = cycle;
                }
                if right_pair && pcm.len() - at >= lag {
                    future = cycle;
                }
            }
        }
        (past, future)
    }

    pub(super) fn has_trend_window(&self) -> bool {
        self.frames.len() >= consts::TREND_FRAMES
    }
}

fn root_mean(sum: f64, count: usize) -> f64 {
    let divisor: f64 = count.max(1).as_();
    (sum.max(0.0) / divisor).sqrt()
}

/// Moments of first differences at the center and at symmetric pairs one and two frames away.
#[derive(Default)]
struct Trend {
    power: f64,
    cross: f64,
    outer: f64,
    far_center: f64,
    far_outer: f64,
    far_power: f64,
}

impl Trend {
    fn update(&mut self, pcm: &[f64; consts::TREND_FRAMES], weight: f64) {
        let [left, left_mid, left_inner, right_inner, right_mid, right] = *pcm;
        let middle = right_inner - left_inner;
        let outer = (left_inner - left_mid) + (right_mid - right_inner);
        let far = (left_mid - left) + (right - right_mid);
        self.power += weight * middle * middle;
        self.cross += weight * middle * outer;
        self.outer += weight * outer * outer;
        self.far_center += weight * middle * far;
        self.far_outer += weight * outer * far;
        self.far_power += weight * far * far;
    }

    fn prediction(&self, length: usize) -> Prediction {
        let count = length.saturating_sub(consts::TREND_FRAMES - 1);
        let fit = |model, error| Prediction {
            model,
            noise: root_mean(error, count),
        };
        let clamp = |factor: f64| factor.clamp(-consts::MAX_TONE_FACTOR, consts::MAX_TONE_FACTOR);
        if count == 0 || self.power <= 0.0 {
            return fit(Model::Constant, self.outer);
        }
        let ratio = self.cross / self.power;
        let residual = self.outer - ratio * self.cross;
        if residual <= f64::from(f32::EPSILON) * self.power {
            return fit(Model::Tone(clamp(ratio)), residual);
        }
        let sum = (self.far_outer - ratio * self.far_center) / residual;
        let product = sum * ratio - self.far_center / self.power - consts::PAIR_CENTER_OFFSET;
        let separation = (sum * sum - 4.0 * product).max(0.0).sqrt();
        let high = clamp((sum + separation) * 0.5);
        let low = clamp((sum - separation) * 0.5);
        let outer = high + low;
        let center = -consts::PAIR_CENTER_OFFSET - high * low;
        let error = self.far_power
            + center * (center * self.power - 2.0 * self.far_center)
            + outer * (outer * self.outer + 2.0 * (center * self.cross - self.far_outer));
        fit(Model::Pair { outer, center }, error)
    }
}

/// Compare slopes outside the gap. Check a change first to reject lags across flat regions.
fn repeated_period(pcm: &[f64], gap: Range<usize>, power: f64) -> Option<(usize, f64)> {
    let limit = f64::from(f32::EPSILON) * power;
    let slopes = pcm.len().saturating_sub(1);
    let slope = |i: usize| pcm[i + 1] - pcm[i];
    let edge = (0..slopes).find(|&i| !gap.contains(&i) && slope(i).powi(2) > limit);
    (consts::MIN_PERIOD..=pcm.len() / 2).find_map(|lag| {
        if let Some(i) = edge {
            let j = i.checked_sub(lag).unwrap_or(i + lag);
            if j < slopes && !gap.contains(&j) && (slope(i) - slope(j)).powi(2) > limit {
                return None;
            }
        }
        let mut error = 0.0;
        let mut count = 0;
        for i in 0..slopes - lag {
            let j = i + lag;
            if gap.contains(&i) || gap.contains(&j) {
                continue;
            }
            error += (slope(i) - slope(j)).powi(2);
            if error > limit {
                return None;
            }
            count += 1;
        }
        (count >= consts::TREND_FRAMES).then(|| (lag, root_mean(error, count)))
    })
}

/// Each tone contributes a factor `z^2 - 2 cos(w) z + 1` to the recurrence.
#[derive(Clone, Copy)]
enum Model {
    Constant,
    Cycle(usize),
    Tone(f64),
    Pair { outer: f64, center: f64 },
}

#[derive(Clone, Copy)]
pub(super) struct Prediction {
    model: Model,
    pub(super) noise: f64,
}

impl Prediction {
    pub(super) fn can_extrapolate(&self, rms: f64) -> bool {
        !matches!(self.model, Model::Constant) && self.noise <= f64::from(f32::EPSILON).sqrt() * rms
    }

    pub(super) fn fits_head(&self, flank: &[f64], rms: f64) -> bool {
        let width = consts::TREND_FRAMES;
        let mut seed = flank.windows(width).take(width);
        let limit = f64::from(f32::EPSILON).sqrt() * rms;
        self.can_extrapolate(rms)
            || matches!(self.model, Model::Tone(_) | Model::Pair { .. })
                && seed.len() == width
                && seed.clone().any(|w| (w[1] - w[0]).abs() > limit)
                && seed.all(|w| {
                    let delta = |i: usize| w[i + 1] - w[i];
                    (delta(0) - self.slope(delta)).abs() <= limit
                })
    }

    pub(super) fn slope<F: Fn(usize) -> f64>(&self, lag: F) -> f64 {
        match self.model {
            Model::Constant => 0.0,
            Model::Cycle(period) => lag(period),
            Model::Tone(factor) => factor * lag(1) - lag(consts::SECOND_ORDER),
            Model::Pair { outer, center } => {
                let mid = consts::PAIR_ORDER / 2;
                outer * (lag(mid + 1) + lag(mid - 1)) + center * lag(mid) - lag(consts::PAIR_ORDER)
            }
        }
    }

    /// Mirrored sample differences follow the same recurrence and exclude the DC offset.
    pub(super) fn ac_sum<F: Fn(usize) -> f64>(&self, lag: F, frames: usize) -> f64 {
        match self.model {
            Model::Constant => return 0.0,
            Model::Cycle(period) => {
                let mut pair = lag(period);
                return (0..frames % period)
                    .map(|i| {
                        if i > 0 {
                            pair += lag(i) + lag(period - i);
                        }
                        pair
                    })
                    .sum();
            }
            Model::Tone(_) | Model::Pair { .. } => {}
        }
        let first = self.slope(&lag);
        let next = self.slope(|i| if i == 1 { first } else { lag(i - 1) });
        let second = lag(1) + first + next;
        let mut pairs = [-second, -first, first, second];
        (0..frames)
            .map(|_| {
                let [_, previous, value, next] = pairs;
                let slope = self.slope(|i| pairs[pairs.len() - i]);
                pairs = [previous, value, next, slope];
                value
            })
            .sum()
    }
}
