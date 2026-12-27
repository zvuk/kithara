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
            if i + 3 < self.frames.end {
                self.trend.update(&pcm[i..i + 4], -1.0);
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
            if i > next.start + 2 {
                self.trend.update(&pcm[i - 3..=i], 1.0);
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

/// Fit the recurrence `d[i-1] + d[i+1] = 2 cos(w) d[i]` to first differences.
/// A constant offset on either flank has no effect on the fit.
#[derive(Default)]
struct Trend {
    power: f64,
    cross: f64,
    outer: f64,
}

impl Trend {
    fn update(&mut self, pcm: &[f64], weight: f64) {
        let middle = pcm[2] - pcm[1];
        let outer = (pcm[1] - pcm[0]) + (pcm[3] - pcm[2]);
        self.power += weight * middle * middle;
        self.cross += weight * middle * outer;
        self.outer += weight * outer * outer;
    }

    fn prediction(&self, frames: usize) -> Prediction {
        let coefficient = (frames >= 4 && self.power > 0.0)
            .then(|| (self.cross / self.power).clamp(-2.0, 2.0));
        let error = coefficient.map_or(self.outer, |factor| {
            self.outer - factor * (2.0 * self.cross - factor * self.power)
        });
        Prediction {
            coefficient,
            noise: root_mean(error, frames.saturating_sub(3)),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Prediction {
    coefficient: Option<f64>,
    pub(super) noise: f64,
}

impl Prediction {
    pub(super) fn fit(pcm: &[f64]) -> Self {
        let mut trend = Trend::default();
        for samples in pcm.windows(4) {
            trend.update(samples, 1.0);
        }
        trend.prediction(pcm.len())
    }

    pub(super) fn slope(self, a: f64, b: f64, c: f64) -> f64 {
        self.coefficient
            .map_or(0.0, |factor| factor * (c - b) - (b - a))
    }

    /// The differences of mirrored sample pairs follow the same recurrence.
    /// Their sum gives the AC contribution to the difference of the two sums.
    pub(super) fn ac_sum(self, slope: f64, frames: usize) -> f64 {
        let Some(factor) = self.coefficient else {
            return 0.0;
        };
        let mut previous = -slope;
        let mut current = slope;
        (0..frames)
            .map(|_| {
                let value = current;
                (previous, current) = (current, factor * current - previous);
                value
            })
            .sum()
    }
}
