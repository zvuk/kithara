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

    pub(super) fn prediction(&self) -> Prediction {
        self.trend.prediction(self.frames.len())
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

    fn prediction(&self, frames: usize) -> Prediction {
        let count = frames.saturating_sub(5);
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

/// Each tone contributes a factor `z^2 - 2 cos(w) z + 1` to the recurrence.
enum Model {
    Constant,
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
        trend.prediction(pcm.len())
    }

    pub(super) fn slope(&self, [a, b, c, d]: [f64; 4]) -> f64 {
        match self.model {
            Model::Constant => 0.0,
            Model::Tone(factor) => factor * d - c,
            Model::Pair { outer, center } => outer * (b + d) + center * c - a,
        }
    }

    /// Mirrored sample differences follow the same recurrence and exclude the DC offset.
    pub(super) fn ac_sum(&self, history: [f64; 4], frames: usize) -> f64 {
        if matches!(self.model, Model::Constant) {
            return 0.0;
        }
        let [_, b, c, d] = history;
        let first = self.slope(history);
        let second = d + first + self.slope([b, c, d, first]);
        let mut pairs = [-second, -first, first, second];
        (0..frames)
            .map(|_| {
                let value = pairs[2];
                pairs = [pairs[1], pairs[2], pairs[3], self.slope(pairs)];
                value
            })
            .sum()
    }
}
