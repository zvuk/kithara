use std::f64::consts::TAU;

use kithara_beat::GridBeat;
use num_traits::ToPrimitive;

use super::TempoLine;
use crate::consts;

pub(super) struct SearchBudget {
    limit: Option<usize>,
    used: usize,
    pub(super) exceeded: bool,
}

impl SearchBudget {
    pub(super) const fn new(limit: Option<usize>) -> Self {
        Self {
            limit,
            used: 0,
            exceeded: false,
        }
    }

    fn charge(&mut self, cost: Option<usize>) -> bool {
        let ceiling = self.limit.unwrap_or(consts::ARCHIVE_WITNESS_MAX_FIT_EVALS);
        if let Some(n) = cost
            .and_then(|c| self.used.checked_add(c))
            .filter(|&n| n <= ceiling)
        {
            self.used = n;
            true
        } else {
            self.exceeded = true;
            self.limit.is_none()
        }
    }

    fn charge_loop(&mut self, (span, seed, step): (f64, f64, f64), markers: usize) -> bool {
        if !span.is_finite()
            || span > consts::ARCHIVE_WITNESS_MAX_SPAN_SECONDS
            || !step.is_finite()
            || step <= 0.0
        {
            self.exceeded = true;
            return self.limit.is_none();
        }
        let width = seed * (1.0 + consts::FIT_PERIOD_SEARCH_RATIO)
            - seed * (1.0 - consts::FIT_PERIOD_SEARCH_RATIO);
        let cost = (width / step)
            .ceil()
            .to_usize()
            .and_then(|n| n.checked_add(1))
            .and_then(|n| n.checked_mul(markers));
        self.charge(cost)
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    line: TempoLine,
    error: f64,
    resultant: f64,
    inliers: usize,
}

impl Candidate {
    fn new(markers: &[(u64, GridBeat)], period: f64) -> Self {
        let origin = markers[0].1.at;
        let (sin, cos) = markers.iter().fold((0.0, 0.0), |(sin, cos), (_, beat)| {
            let angle = TAU * (beat.at - origin) / period;
            let (s, c) = angle.sin_cos();
            (sin + s, cos + c)
        });
        let line = TempoLine {
            intercept: origin + sin.atan2(cos) * period / TAU,
            period,
        };
        let (inliers, error) = line.score(markers);
        Self {
            line,
            error,
            resultant: sin.hypot(cos),
            inliers,
        }
    }

    fn outranks(&self, other: &Self) -> bool {
        self.inliers
            .cmp(&other.inliers)
            .then_with(|| other.error.total_cmp(&self.error))
            .is_gt()
    }

    fn weighted_support(&self) -> f64 {
        self.inliers
            .to_f64()
            .expect("invariant: marker count fits f64")
            * self.resultant
    }

    fn outweighs(&self, other: &Self) -> bool {
        self.weighted_support()
            .total_cmp(&other.weighted_support())
            .then_with(|| other.error.total_cmp(&self.error))
            .is_gt()
    }

    /// The squared resultant minus the marker count sums the dot products
    /// of all distinct ordered pairs of unit phase vectors.
    const fn phases_agree(&self, count: f64) -> bool {
        self.resultant * self.resultant > count
    }
}

pub(super) fn refine(line: TempoLine, markers: &[(u64, GridBeat)]) -> TempoLine {
    let (count, x, y) = markers
        .iter()
        .filter(|(_, beat)| line.supports(beat.at))
        .fold((0.0, 0.0, 0.0), |(n, x, y), (_, beat)| {
            (n + 1.0, x + line.coordinate(beat.at).round(), y + beat.at)
        });
    if count <= 1.0 {
        return line;
    }
    let mean_x = x / count;
    let mean_y = y / count;
    let (variance, covariance) = markers
        .iter()
        .filter(|(_, beat)| line.supports(beat.at))
        .fold((0.0, 0.0), |(variance, covariance), (_, beat)| {
            let dx = line.coordinate(beat.at).round() - mean_x;
            (variance + dx * dx, covariance + dx * (beat.at - mean_y))
        });
    if variance <= 0.0 {
        return line;
    }
    let period = covariance / variance;
    if !period.is_finite() || period <= 0.0 {
        return line;
    }
    TempoLine {
        intercept: mean_y - period * mean_x,
        period,
    }
}

pub(super) fn search(
    markers: &[(u64, GridBeat)],
    seed: f64,
    budget: &mut SearchBudget,
) -> Option<TempoLine> {
    const SEARCH_DRIFT_FRACTION: f64 = 0.25;

    if !budget.charge(Some(markers.len())) {
        return None;
    }
    let mut best = Candidate::new(markers, seed);
    let mut weighted = best;
    let span = markers[markers.len() - 1].1.at - markers[0].1.at;
    if span > 0.0 {
        let step = consts::STEADY_TOLERANCE_SECONDS * seed / span * SEARCH_DRIFT_FRACTION;
        if !budget.charge_loop((span, seed, step), markers.len()) {
            return None;
        }
        let mut period = seed * (1.0 - consts::FIT_PERIOD_SEARCH_RATIO);
        while period <= seed * (1.0 + consts::FIT_PERIOD_SEARCH_RATIO) {
            let candidate = Candidate::new(markers, period);
            if candidate.outranks(&best) {
                best = candidate;
            }
            if candidate.outweighs(&weighted) {
                weighted = candidate;
            }
            let next = period + step;
            if next <= period {
                break;
            }
            period = next;
        }
    }
    let count = markers.len().to_f64()?;
    if !best.phases_agree(count) && weighted.phases_agree(count) {
        best = weighted;
    }
    Some(refine(best.line, markers))
}

#[cfg(test)]
mod tests {
    use kithara_beat::GridBeat;
    use kithara_test_utils::kithara;

    use super::{super::place, SearchBudget, search};
    use crate::consts;

    #[kithara::test]
    fn coherent_inlier_ties_keep_the_least_error_cue() {
        const MARKERS_MS: [u32; 11] = [
            400, 1_000, 1_500, 2_000, 2_500, 3_000, 3_500, 4_000, 4_500, 5_000, 5_600,
        ];
        const MS_PER_SECOND: u32 = 1_000;
        const PERIOD: f64 = 0.5;

        let markers = MARKERS_MS.map(|ms| {
            let at = f64::from(ms) / f64::from(MS_PER_SECOND);
            (u64::from(ms), GridBeat { at, ordinal: 0 })
        });
        let mut budget = SearchBudget::new(Some(consts::ARCHIVE_WITNESS_MAX_FIT_EVALS));
        let line = search(&markers, PERIOD, &mut budget).expect("bounded search");
        assert_eq!(line.at(1), Some(1.0));
    }

    #[kithara::test]
    fn alternating_half_cycles_do_not_discard_every_other_phrase() {
        const PICKUP_MS: u32 = 65;
        const PHRASES: u32 = 20;
        const BEATS: u32 = 12;
        const SPACING_MS: u32 = 970;
        const MS_PER_SECOND: u32 = 1_000;
        const PHRASE_MS: u32 = BEATS * MS_PER_SECOND;

        let frames = std::iter::once(PICKUP_MS).chain((0..PHRASES).flat_map(|phrase| {
            (1..=BEATS).map(move |beat| PHRASE_MS * phrase + SPACING_MS * beat)
        }));
        let markers: Vec<_> = frames
            .map(|frame| {
                let at = f64::from(frame) / f64::from(MS_PER_SECOND);
                (u64::from(frame), GridBeat { at, ordinal: 0 })
            })
            .collect();
        let placement = place(
            &markers,
            consts::SECONDS_PER_MINUTE,
            Some(f64::from(PHRASES * BEATS)),
            Some(consts::ARCHIVE_WITNESS_MAX_FIT_EVALS),
        )
        .expect("bounded placement");
        assert_eq!(placement.measured.len(), markers.len() - 1);
        assert!(
            placement
                .measured
                .windows(2)
                .all(|pair| pair[0].1.ordinal + 1 == pair[1].1.ordinal)
        );
    }
}
