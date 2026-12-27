use std::ops::Range;

use num_traits::AsPrimitive as _;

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
            if i + 2 < self.frames.end {
                self.curvature -= (pcm[i + 2] - 2.0 * pcm[i + 1] + pcm[i]).powi(2);
            }
            if i + 5 < self.frames.end {
                self.trend.update(&pcm[i..i + 6], -1.0);
            }
        }
        for i in next.start.max(self.frames.end)..next.end {
            self.level += pcm[i].powi(2);
            if i > next.start {
                self.slope += (pcm[i] - pcm[i - 1]).powi(2);
            }
            if i > next.start + 1 {
                self.curvature += (pcm[i] - 2.0 * pcm[i - 1] + pcm[i - 2]).powi(2);
            }
            if i > next.start + 4 {
                self.trend.update(&pcm[i - 5..=i], 1.0);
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
        root_mean(self.curvature, self.frames.len().saturating_sub(2))
    }

    pub(super) fn prediction(&self, pcm: &[f64]) -> Prediction {
        self.trend.prediction(&pcm[self.frames.clone()])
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
    fn update(&mut self, pcm: &[f64], weight: f64) {
        let middle = pcm[3] - pcm[2];
        let outer = (pcm[2] - pcm[1]) + (pcm[4] - pcm[3]);
        let far = (pcm[1] - pcm[0]) + (pcm[5] - pcm[4]);
        self.power += weight * middle * middle;
        self.cross += weight * middle * outer;
        self.outer += weight * outer * outer;
        self.far_center += weight * middle * far;
        self.far_outer += weight * outer * far;
        self.far_power += weight * far * far;
    }

    fn prediction(&self, pcm: &[f64]) -> Prediction {
        let count = pcm.len().saturating_sub(5);
        if count == 0 || self.power <= 0.0 {
            return Prediction {
                model: Model::Constant,
                noise: root_mean(self.outer, count),
            };
        }
        let ratio = self.cross / self.power;
        let residual = self.outer - ratio * self.cross;
        if residual <= f64::from(f32::EPSILON) * self.power {
            return Prediction {
                model: Model::Tone(ratio.clamp(-2.0, 2.0)),
                noise: root_mean(residual, count),
            };
        }
        if let Some(period) = repeated_period(pcm) {
            return Prediction {
                model: Model::Cycle(period),
                noise: 0.0,
            };
        }
        let sum = (self.far_outer - ratio * self.far_center) / residual;
        let product = sum * ratio - self.far_center / self.power - 2.0;
        let separation = (sum * sum - 4.0 * product).max(0.0).sqrt();
        let high = ((sum + separation) * 0.5).clamp(-2.0, 2.0);
        let low = ((sum - separation) * 0.5).clamp(-2.0, 2.0);
        let outer = high + low;
        let center = -2.0 - high * low;
        let error = self.far_power
            + center * (center * self.power - 2.0 * self.far_center)
            + outer * (outer * self.outer + 2.0 * (center * self.cross - self.far_outer));
        Prediction {
            model: Model::Pair { outer, center },
            noise: root_mean(error, count),
        }
    }
}

/// A measured period needs at least two cycles that agree to PCM precision.
fn repeated_period(pcm: &[f64]) -> Option<usize> {
    (2..=pcm.len() / 2).find(|&lag| {
        pcm.iter()
            .zip(&pcm[lag..])
            .all(|(a, b)| (a - b).abs() <= f64::from(f32::EPSILON))
    })
}

/// Each tone contributes a factor `z^2 - 2 cos(w) z + 1` to the recurrence.
enum Model {
    Constant,
    Cycle(usize),
    Tone(f64),
    Pair { outer: f64, center: f64 },
}

pub(super) struct Prediction {
    model: Model,
    pub(super) noise: f64,
}

impl Prediction {
    pub(super) fn fit(pcm: &[f64]) -> Self {
        let mut trend = Trend::default();
        for samples in pcm.windows(6) {
            trend.update(samples, 1.0);
        }
        trend.prediction(pcm)
    }

    pub(super) fn slope<F: Fn(usize) -> f64>(&self, lag: F) -> f64 {
        match self.model {
            Model::Constant => 0.0,
            Model::Cycle(period) => lag(period),
            Model::Tone(factor) => factor * lag(1) - lag(2),
            Model::Pair { outer, center } => outer * (lag(3) + lag(1)) + center * lag(2) - lag(4),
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
                let value = pairs[2];
                pairs = [pairs[1], pairs[2], pairs[3], self.slope(|i| pairs[4 - i])];
                value
            })
            .sum()
    }
}
