use std::{
    collections::BTreeSet,
    f64::consts::{PI, TAU},
    ops::Range,
};

use kithara_beat::GridBeat;
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use crate::{
    artifact::{PercussionEvent, PercussionObservations, meter::SpanBoundaries},
    consts,
};

/// Verified physical clock-period witness derived from sparse percussion events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeriodWitness {
    period_seconds: f64,
    coherence: f32,
    spread_seconds: f32,
    harmonic: u8,
}

impl PeriodWitness {
    /// Confirmed tempo in beats per minute (`60 / period_seconds`).
    #[must_use]
    pub fn bpm(&self) -> f64 {
        consts::SECONDS_PER_MINUTE / self.period_seconds
    }

    /// Minimum mean resultant coherence across the full span and separated windows.
    #[must_use]
    pub const fn coherence(&self) -> f32 {
        self.coherence
    }

    /// Lowest qualifying subdivision harmonic (`1`, `2`, `3`, `4`, or `6`).
    #[must_use]
    pub const fn harmonic(&self) -> u8 {
        self.harmonic
    }

    /// Confirmed quarter-note period in media seconds.
    #[must_use]
    pub const fn period_seconds(&self) -> f64 {
        self.period_seconds
    }

    /// Worst dispersion and phase spread across full span and separated windows, in seconds.
    #[must_use]
    pub const fn spread_seconds(&self) -> f32 {
        self.spread_seconds
    }

    #[must_use]
    pub(crate) fn try_new(
        period_seconds: f64,
        coherence: f32,
        spread_seconds: f32,
        harmonic: u8,
    ) -> Option<Self> {
        let valid_period = period_seconds.is_finite()
            && (consts::PERIOD_WITNESS_MIN_PERIOD_SECONDS
                ..=consts::PERIOD_WITNESS_MAX_PERIOD_SECONDS)
                .contains(&period_seconds);
        let valid_coherence = coherence.is_finite()
            && f64::from(coherence) >= consts::PERIOD_WITNESS_MIN_COHERENCE
            && coherence <= 1.0;
        let valid_spread = spread_seconds.is_finite()
            && spread_seconds >= 0.0
            && f64::from(spread_seconds) <= consts::PERIOD_WITNESS_MAX_SPREAD_SECONDS;
        let valid_harmonic = consts::PERIOD_WITNESS_HARMONICS.contains(&harmonic);
        (valid_period && valid_coherence && valid_spread && valid_harmonic).then_some(Self {
            period_seconds,
            coherence,
            spread_seconds,
            harmonic,
        })
    }
}

type PlacedBeat = (u64, GridBeat);

pub(crate) struct PeriodWitnessInput<'a> {
    pub(crate) observations: &'a PercussionObservations,
    pub(crate) stretch_beats: &'a [PlacedBeat],
    pub(crate) nominal_period: f64,
    pub(crate) origin: u64,
    pub(crate) rate: f64,
    pub(crate) coverage: &'a RangeSet<u64>,
    pub(crate) boundaries: &'a SpanBoundaries,
    pub(crate) search_budget: Option<usize>,
}

struct WitnessWindow {
    onsets: Vec<(f64, f64)>,
    quarters: usize,
}

fn input_ready(ctx: &PeriodWitnessInput<'_>) -> bool {
    const MIN_STRETCH_BEATS: usize = 2;
    ctx.observations.is_available()
        && !ctx.observations.is_empty()
        && ctx.nominal_period.is_finite()
        && ctx.nominal_period > 0.0
        && ctx.stretch_beats.len() >= MIN_STRETCH_BEATS
}

fn collect_windows(
    ctx: &PeriodWitnessInput<'_>,
    (first_ord, last_ord, span_beats): (i64, i64, usize),
) -> Option<(
    WitnessWindow,
    [WitnessWindow; consts::PERIOD_WITNESS_WINDOWS],
)> {
    let win_beats =
        (span_beats / consts::PERIOD_WITNESS_WINDOWS).min(consts::PERIOD_WITNESS_MAX_WINDOW_BEATS);
    let win_i64 = i64::try_from(win_beats).ok()?;
    let end_ord = last_ord.checked_add(1)?;
    let mid_start = first_ord.checked_add(i64::try_from((span_beats - win_beats) / 2).ok()?)?;
    let first_end = first_ord.checked_add(win_i64)?;
    let mid_end = mid_start.checked_add(win_i64)?;
    let tail_start = end_ord.checked_sub(win_i64)?;
    let full = collect_window(ctx, first_ord, end_ord)?;
    let windows = [
        collect_window(ctx, first_ord, first_end)?,
        collect_window(ctx, mid_start, mid_end)?,
        collect_window(ctx, tail_start, end_ord)?,
    ];
    let min_quarters = (win_beats / consts::PERIOD_WITNESS_MIN_QUARTER_DIVISOR)
        .max(consts::PERIOD_WITNESS_MIN_WINDOW_QUARTERS);
    if windows.iter().any(|w| w.quarters < min_quarters) {
        return None;
    }
    Some((full, windows))
}

fn prepared_windows(
    ctx: &PeriodWitnessInput<'_>,
) -> Option<(
    usize,
    WitnessWindow,
    [WitnessWindow; consts::PERIOD_WITNESS_WINDOWS],
)> {
    if !input_ready(ctx) {
        return None;
    }
    let (first, last) = stretch_endpoints(ctx)?;
    let (first_ord, last_ord) = (first.1.ordinal, last.1.ordinal);
    let span_beats = usize::try_from(last_ord.checked_sub(first_ord)?.checked_add(1)?).ok()?;
    let min_span = consts::PERIOD_WITNESS_WINDOWS * consts::PERIOD_WITNESS_MIN_WINDOW_BEATS;
    if span_beats < min_span {
        return None;
    }
    let (full, windows) = collect_windows(ctx, (first_ord, last_ord, span_beats))?;
    Some((span_beats, full, windows))
}

pub(crate) fn confirm_period(ctx: &PeriodWitnessInput<'_>) -> Option<PeriodWitness> {
    let (span_beats, full, windows) = prepared_windows(ctx)?;
    let bounds = (
        ctx.nominal_period * (1.0 - consts::PERIOD_WITNESS_SEARCH_RATIO),
        ctx.nominal_period * (1.0 + consts::PERIOD_WITNESS_SEARCH_RATIO),
    );
    let mut budget = ctx.search_budget;
    consts::PERIOD_WITNESS_HARMONICS
        .into_iter()
        .find_map(|harmonic| {
            let p_star = search_harmonic_period(
                (&full, &windows),
                bounds,
                (span_beats, f64::from(harmonic)),
                &mut budget,
            )?;
            evaluate_harmonic(&full, &windows, p_star, harmonic)
        })
}

fn search_harmonic_period(
    (full, windows): (
        &WitnessWindow,
        &[WitnessWindow; consts::PERIOD_WITNESS_WINDOWS],
    ),
    (p_lo, p_hi): (f64, f64),
    (span_beats, h): (usize, f64),
    budget: &mut Option<usize>,
) -> Option<f64> {
    const STEPS_PER_LOBE: f64 = 8.0;
    const MAX_COARSE_STEPS: usize = 16_384;
    const BRACKET_RADIUS: usize = 2;
    const TWO: f64 = 2.0;
    const HALF: f64 = 0.5;
    const PHI: f64 = 0.618_033_988_749_894_9;
    /// One coarse endpoint, two refinement seeds, and final coherence and dispersion.
    const FIXED_PASSES: usize = 5;

    let steps =
        ((TWO * consts::PERIOD_WITNESS_SEARCH_RATIO) * STEPS_PER_LOBE * h * span_beats.to_f64()?)
            .ceil()
            .to_usize()?
            .clamp(consts::PERIOD_WITNESS_COARSE_STEPS, MAX_COARSE_STEPS);
    if let Some(remaining) = budget.as_mut() {
        let events = full.onsets.len() + windows.iter().map(|w| w.onsets.len()).sum::<usize>();
        let cost = steps
            .checked_add(FIXED_PASSES)
            .and_then(|s| s.checked_add(consts::PERIOD_WITNESS_REFINE_ITERS))
            .and_then(|s| s.checked_mul(events));
        let Some(cost) = cost.filter(|&c| c <= *remaining) else {
            *remaining = 0;
            return None;
        };
        *remaining -= cost;
    }
    let step = (p_hi - p_lo) / steps.to_f64()?;
    let (mut best_idx, mut best_score) = (0_usize, f64::NEG_INFINITY);
    for i in 0..=steps {
        let p = p_lo + i.to_f64()? * step;
        let scores = windows
            .iter()
            .map(|w| circular_stats(&w.onsets, p, h).0)
            .chain(std::iter::once_with(|| {
                circular_stats(&full.onsets, p, h).0
            }));
        if let Some(score) = improving_coherence(scores, best_score) {
            best_score = score;
            best_idx = i;
        }
    }
    let mut a = (p_lo + best_idx.saturating_sub(BRACKET_RADIUS).to_f64()? * step).max(p_lo);
    let mut b = (p_lo + (best_idx + BRACKET_RADIUS).min(steps).to_f64()? * step).min(p_hi);
    let score_p = |p: f64| {
        let s_full = circular_stats(&full.onsets, p, h).0;
        windows
            .iter()
            .fold(s_full, |acc, w| acc.min(circular_stats(&w.onsets, p, h).0))
    };
    let (mut c, mut d) = (b - PHI * (b - a), a + PHI * (b - a));
    let (mut fc, mut fd) = (score_p(c), score_p(d));
    for _ in 0..consts::PERIOD_WITNESS_REFINE_ITERS {
        if fc < fd {
            (a, c, fc) = (c, d, fd);
            d = a + PHI * (b - a);
            fd = score_p(d);
        } else {
            (b, d, fd) = (d, c, fc);
            c = b - PHI * (b - a);
            fc = score_p(c);
        }
    }
    Some(HALF * (a + b))
}

fn improving_coherence(mut scores: impl Iterator<Item = f64>, best_score: f64) -> Option<f64> {
    scores.try_fold(f64::INFINITY, |minimum, score| {
        let minimum = minimum.min(score);
        (minimum > best_score).then_some(minimum)
    })
}

fn evaluate_harmonic(
    full: &WitnessWindow,
    windows: &[WitnessWindow; consts::PERIOD_WITNESS_WINDOWS],
    p_star: f64,
    harmonic: u8,
) -> Option<PeriodWitness> {
    let h = f64::from(harmonic);
    let sec_per_rad = p_star / (TAU * h);
    let (r_full, theta_full) = circular_stats(&full.onsets, p_star, h);
    let mut min_coh = r_full;
    let mut max_spread = rms_dispersion(&full.onsets, p_star, h, theta_full);
    let mut thetas = [0.0_f64; consts::PERIOD_WITNESS_WINDOWS];
    for (w, theta_out) in windows.iter().zip(&mut thetas) {
        let (r, theta) = circular_stats(&w.onsets, p_star, h);
        min_coh = min_coh.min(r);
        max_spread = max_spread
            .max(rms_dispersion(&w.onsets, p_star, h, theta))
            .max(wrap_angle(theta - theta_full).abs() * sec_per_rad);
        *theta_out = theta;
    }
    for i in 0..consts::PERIOD_WITNESS_WINDOWS {
        for j in (i + 1)..consts::PERIOD_WITNESS_WINDOWS {
            max_spread = max_spread.max(wrap_angle(thetas[i] - thetas[j]).abs() * sec_per_rad);
        }
    }
    if min_coh < consts::PERIOD_WITNESS_MIN_COHERENCE
        || max_spread > consts::PERIOD_WITNESS_MAX_SPREAD_SECONDS
    {
        return None;
    }
    PeriodWitness::try_new(p_star, min_coh.to_f32()?, max_spread.to_f32()?, harmonic)
}

fn span_clean(ctx: &PeriodWitnessInput<'_>, span: &Range<u64>) -> bool {
    ctx.boundaries.clean(ctx.coverage, span)
}

fn stretch_endpoints(ctx: &PeriodWitnessInput<'_>) -> Option<(PlacedBeat, PlacedBeat)> {
    let first = *ctx.stretch_beats.first()?;
    let last = *ctx.stretch_beats.last()?;
    let end = last.0.checked_add(1)?;
    (first.0 < last.0 && span_clean(ctx, &(first.0..end))).then_some((first, last))
}

fn event_edge_clean(ctx: &PeriodWitnessInput<'_>, frame: u64, first: u64, last: u64) -> bool {
    if frame < first {
        first
            .checked_add(1)
            .is_some_and(|end| span_clean(ctx, &(frame..end)))
    } else if frame > last {
        frame
            .checked_add(1)
            .is_some_and(|end| span_clean(ctx, &(last..end)))
    } else {
        true
    }
}

fn collect_window(ctx: &PeriodWitnessInput<'_>, lo_ord: i64, hi_ord: i64) -> Option<WitnessWindow> {
    const HALF: f64 = 0.5;

    let first = ctx
        .stretch_beats
        .iter()
        .copied()
        .find(|(_, b)| b.ordinal >= lo_ord)?;
    let last = ctx
        .stretch_beats
        .iter()
        .copied()
        .rev()
        .find(|(_, b)| b.ordinal < hi_ord)?;
    if last.1.ordinal < first.1.ordinal {
        return None;
    }
    let t_lo = first.1.at - HALF * ctx.nominal_period;
    let t_hi = last.1.at + HALF * ctx.nominal_period;
    let mut raw: Vec<(f64, f64)> = Vec::new();
    for ev in ctx.observations.events() {
        let Some(rel) = ev.frame().checked_sub(ctx.origin) else {
            continue;
        };
        let t = rel.to_f64()? / ctx.rate;
        if t < t_lo || t >= t_hi {
            continue;
        }
        let [kick, snare, _] = ev.raw_voices();
        let w = PercussionEvent::decode_amp(kick) + PercussionEvent::decode_amp(snare);
        if w > 0.0 && event_edge_clean(ctx, ev.frame(), first.0, last.0) {
            raw.push((t, w));
        }
    }
    let floor = upper_quartile_by(&mut raw, |a, b| a.1.total_cmp(&b.1))?.1
        * consts::PERIOD_WITNESS_GHOST_RATIO;
    raw.retain(|&(_, w)| w >= floor);
    raw.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut seen = BTreeSet::new();
    for &(t, _) in &raw {
        seen.insert(((t - first.1.at) / ctx.nominal_period).round().to_i64()?);
    }
    Some(WitnessWindow {
        quarters: seen.len(),
        onsets: raw,
    })
}

fn upper_quartile_by<T>(
    values: &mut [T],
    compare: impl FnMut(&T, &T) -> std::cmp::Ordering,
) -> Option<&T> {
    const NUM: usize = 3;
    const DEN: usize = 4;
    let index = (values.len().saturating_mul(NUM) / DEN).min(values.len().saturating_sub(1));
    // Equal weights must keep a bounded comparison count in size-optimized builds.
    values.sort_unstable_by(compare);
    values.get(index)
}

fn circular_stats(onsets: &[(f64, f64)], period: f64, harmonic: f64) -> (f64, f64) {
    let (mut sin_sum, mut cos_sum, mut w_sum) = (0.0_f64, 0.0_f64, 0.0_f64);
    let scale = TAU * harmonic / period;
    for &(t, w) in onsets {
        let (s, c) = (t * scale).sin_cos();
        sin_sum += w * s;
        cos_sum += w * c;
        w_sum += w;
    }
    if w_sum <= 0.0 {
        return (0.0, 0.0);
    }
    (sin_sum.hypot(cos_sum) / w_sum, sin_sum.atan2(cos_sum))
}

fn rms_dispersion(onsets: &[(f64, f64)], period: f64, harmonic: f64, theta: f64) -> f64 {
    let scale = TAU * harmonic / period;
    let sec_per_rad = period / (TAU * harmonic);
    let (mut err_sum, mut w_sum) = (0.0_f64, 0.0_f64);
    for &(t, w) in onsets {
        let r = wrap_angle(t * scale - theta) * sec_per_rad;
        err_sum += w * r * r;
        w_sum += w;
    }
    if w_sum <= 0.0 {
        f64::INFINITY
    } else {
        (err_sum / w_sum).sqrt()
    }
}

fn wrap_angle(angle: f64) -> f64 {
    (angle + PI).rem_euclid(TAU) - PI
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use rangemap::RangeSet;

    use super::*;

    #[kithara::test]
    fn upper_quartile_bounds_comparisons_for_equal_weights() {
        for count in [128, 512, 2_048] {
            let mut weights = vec![1.0_f64; count];
            let mut comparisons = 0;
            let selected = upper_quartile_by(&mut weights, |a, b| {
                comparisons += 1;
                a.total_cmp(b)
            })
            .copied();
            assert_eq!(selected, Some(1.0));
            assert!(
                comparisons <= 32 * count,
                "{count} weights took {comparisons} comparisons"
            );
        }
    }

    #[kithara::test]
    fn upper_quartile_keeps_the_rank_across_weight_plateaus() {
        for (mut values, expected) in [
            (vec![], None),
            (vec![2.0], Some(2.0)),
            (vec![3.0, 1.0, 2.0], Some(3.0)),
            (vec![4.0, 1.0, 2.0, 3.0], Some(4.0)),
            (vec![1.0, 1.0, 2.0, 2.0, 2.0, 2.0, 3.0, 3.0], Some(3.0)),
            (vec![4.0, 1.0, 2.0, 2.0, 2.0, 1.0, 2.0, 2.0], Some(2.0)),
        ] {
            assert_eq!(
                upper_quartile_by(&mut values, f64::total_cmp).copied(),
                expected
            );
        }
    }

    #[kithara::test]
    fn coarse_scoring_stops_at_ties_and_preserves_exhaustive_selection() {
        for (scores, best, visited) in [
            ([0.75, 1.0, 1.0, 1.0], 0.8, 1),
            ([0.8, 1.0, 1.0, 1.0], 0.8, 1),
            ([1.0, 0.8, 1.0, 1.0], 0.8, 2),
            ([1.0, 1.0, 0.8, 1.0], 0.8, 3),
            ([1.0, 1.0, 1.0, 0.8], 0.8, 4),
            ([0.9, 0.85, 0.95, 0.875], 0.8, 4),
            ([f64::NAN, 0.9, 0.95, 1.0], 0.8, 4),
            ([1.0, f64::NAN, 0.9, 1.0], 0.8, 4),
            (
                [f64::NEG_INFINITY, f64::NAN, 1.0, 1.0],
                f64::NEG_INFINITY,
                1,
            ),
            ([f64::INFINITY; 4], f64::INFINITY, 1),
            ([f64::NAN; 4], f64::NEG_INFINITY, 4),
            ([-0.0, 1.0, 1.0, 1.0], 0.0, 1),
            ([0.0, 1.0, 1.0, 1.0], -0.0, 1),
            ([-0.0, 0.0, 1.0, 1.0], -1.0, 4),
            ([0.0, -0.0, 1.0, 1.0], -1.0, 4),
            ([1.0; 4], f64::NAN, 1),
        ] {
            let min_window = scores[..3].iter().fold(f64::INFINITY, |m, &s| m.min(s));
            let expected = if min_window > best {
                let score = min_window.min(scores[3]);
                (score > best).then_some(score)
            } else {
                None
            };
            let mut evaluated = 0;
            let actual = improving_coherence(scores.into_iter().inspect(|_| evaluated += 1), best);
            assert_eq!(actual, expected);
            assert_eq!(evaluated, visited);
        }
    }

    fn test_beats_and_obs(
        ord_start: i64,
    ) -> (Vec<PlacedBeat>, PercussionObservations, RangeSet<u64>) {
        let step = 22_050_u64;
        let extent = 64 * step;
        let beats = (0_u64..64)
            .map(|i| {
                let beat = GridBeat {
                    at: i.to_f64().expect("i") * 0.5,
                    ordinal: ord_start + i64::try_from(i).expect("ord"),
                };
                (i * step, beat)
            })
            .collect();
        let events = (0_u64..64)
            .map(|i| PercussionEvent::from_raw(i * step, [32_000, 0, 0]))
            .collect();
        (
            beats,
            PercussionObservations::new(events, extent, true),
            std::iter::once(0..extent).collect(),
        )
    }

    #[kithara::test]
    fn confirm_period_handles_maximal_ordinals_without_overflow() {
        let (beats, observations, coverage) = test_beats_and_obs(i64::MAX - 63);
        let boundaries = SpanBoundaries::new(&[], &[]);
        let input = PeriodWitnessInput {
            observations: &observations,
            stretch_beats: &beats,
            nominal_period: 0.5,
            origin: 0,
            rate: 44_100.0,
            coverage: &coverage,
            boundaries: &boundaries,
            search_budget: None,
        };
        assert_eq!(confirm_period(&input), None);
    }

    #[kithara::test]
    fn confirm_period_respects_search_budget() {
        // 64 full-span onsets plus three 21-onset windows, each visited at most
        // 161 coarse points, two seeds, 18 refinement points, and two final passes.
        const REQUIRED: usize = 23_241;
        let (beats, observations, coverage) = test_beats_and_obs(0);
        let boundaries = SpanBoundaries::new(&[], &[]);
        let make = |search_budget| PeriodWitnessInput {
            observations: &observations,
            stretch_beats: &beats,
            nominal_period: 0.5,
            origin: 0,
            rate: 44_100.0,
            coverage: &coverage,
            boundaries: &boundaries,
            search_budget,
        };
        assert_eq!(confirm_period(&make(Some(10))), None);
        assert_eq!(confirm_period(&make(Some(REQUIRED - 1))), None);
        let exact = confirm_period(&make(Some(REQUIRED))).expect("exact budget admits the witness");
        assert_eq!(exact.harmonic(), 1);
        let ok = confirm_period(&make(Some(consts::ARCHIVE_WITNESS_MAX_WITNESS_EVALS)));
        assert_eq!(ok, Some(exact));
        assert_eq!(ok, confirm_period(&make(None)));
    }
}
