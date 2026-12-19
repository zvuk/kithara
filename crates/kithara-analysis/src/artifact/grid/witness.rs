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

#[derive(Clone, Copy)]
pub(crate) enum BeatSpan<'a> {
    Placed(&'a [(u64, GridBeat)]),
    Retimed {
        slice: &'a [(u64, GridBeat)],
        pin_ord: i64,
        pin_at: f64,
        period: f64,
    },
    Archived(&'a [GridBeat]),
}

impl BeatSpan<'_> {
    const fn len(&self) -> usize {
        match *self {
            Self::Placed(slice) | Self::Retimed { slice, .. } => slice.len(),
            Self::Archived(beats) => beats.len(),
        }
    }

    fn map_placed(
        (frame, beat): PlacedBeat,
        retime: Option<(i64, f64, f64)>,
        origin: u64,
        rate: f64,
    ) -> Option<PlacedBeat> {
        match retime {
            None => Some((frame, beat)),
            Some((pin_ord, pin_at, period)) => {
                let beat = retime_beat(beat, pin_ord, pin_at, period)?;
                Some((grid_frame(beat, origin, rate)?, beat))
            }
        }
    }

    fn endpoints(self, origin: u64, rate: f64) -> Option<(PlacedBeat, PlacedBeat)> {
        match self {
            Self::Placed(slice) => Some((*slice.first()?, *slice.last()?)),
            Self::Retimed {
                slice,
                pin_ord,
                pin_at,
                period,
            } => {
                let params = Some((pin_ord, pin_at, period));
                let first = Self::map_placed(*slice.first()?, params, origin, rate)?;
                let last = Self::map_placed(*slice.last()?, params, origin, rate)?;
                Some((first, last))
            }
            Self::Archived(beats) => {
                let first = *beats.first()?;
                let last = *beats.last()?;
                Some((
                    (grid_frame(first, origin, rate)?, first),
                    (grid_frame(last, origin, rate)?, last),
                ))
            }
        }
    }

    fn first_at_or_after(self, lo_ord: i64, origin: u64, rate: f64) -> Option<PlacedBeat> {
        match self {
            Self::Placed(slice) => slice.iter().copied().find(|(_, b)| b.ordinal >= lo_ord),
            Self::Retimed {
                slice,
                pin_ord,
                pin_at,
                period,
            } => {
                let entry = slice.iter().copied().find(|(_, b)| b.ordinal >= lo_ord)?;
                Self::map_placed(entry, Some((pin_ord, pin_at, period)), origin, rate)
            }
            Self::Archived(beats) => {
                let beat = beats.iter().copied().find(|b| b.ordinal >= lo_ord)?;
                Some((grid_frame(beat, origin, rate)?, beat))
            }
        }
    }

    fn last_before(self, hi_ord: i64, origin: u64, rate: f64) -> Option<PlacedBeat> {
        match self {
            Self::Placed(slice) => slice
                .iter()
                .copied()
                .rev()
                .find(|(_, b)| b.ordinal < hi_ord),
            Self::Retimed {
                slice,
                pin_ord,
                pin_at,
                period,
            } => {
                let entry = slice
                    .iter()
                    .copied()
                    .rev()
                    .find(|(_, b)| b.ordinal < hi_ord)?;
                Self::map_placed(entry, Some((pin_ord, pin_at, period)), origin, rate)
            }
            Self::Archived(beats) => {
                let beat = beats.iter().copied().rev().find(|b| b.ordinal < hi_ord)?;
                Some((grid_frame(beat, origin, rate)?, beat))
            }
        }
    }
}

fn retime_beat(beat: GridBeat, pin_ord: i64, pin_at: f64, period: f64) -> Option<GridBeat> {
    let delta = beat.ordinal.checked_sub(pin_ord)?.to_f64()?;
    let mut out = beat;
    out.at = super::fit::TempoLine::round_nanos(pin_at + delta * period);
    Some(out)
}

fn grid_frame(beat: GridBeat, origin: u64, rate: f64) -> Option<u64> {
    if !beat.at.is_finite() || beat.at < 0.0 {
        return None;
    }
    origin.checked_add((beat.at * rate).round().to_u64()?)
}

pub(crate) struct PeriodWitnessInput<'a> {
    pub(crate) observations: &'a PercussionObservations,
    pub(crate) stretch_beats: BeatSpan<'a>,
    pub(crate) nominal_period: f64,
    pub(crate) origin: u64,
    pub(crate) rate: f64,
    pub(crate) coverage: &'a RangeSet<u64>,
    pub(crate) boundaries: &'a SpanBoundaries,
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

pub(crate) fn verify_period_witness(ctx: &PeriodWitnessInput<'_>, witness: &PeriodWitness) -> bool {
    let Some((_, full, windows)) = prepared_windows(ctx) else {
        return false;
    };
    let p = witness.period_seconds();
    let p_lo = ctx.nominal_period * (1.0 - consts::PERIOD_WITNESS_SEARCH_RATIO);
    let p_hi = ctx.nominal_period * (1.0 + consts::PERIOD_WITNESS_SEARCH_RATIO);
    if !(p_lo..=p_hi).contains(&p) {
        return false;
    }
    evaluate_harmonic(&full, &windows, p, witness.harmonic()).is_some()
}

pub(crate) fn confirm_period(ctx: &PeriodWitnessInput<'_>) -> Option<PeriodWitness> {
    let (span_beats, full, windows) = prepared_windows(ctx)?;
    let bounds = (
        ctx.nominal_period * (1.0 - consts::PERIOD_WITNESS_SEARCH_RATIO),
        ctx.nominal_period * (1.0 + consts::PERIOD_WITNESS_SEARCH_RATIO),
    );
    consts::PERIOD_WITNESS_HARMONICS
        .into_iter()
        .find_map(|harmonic| {
            let p_star =
                search_harmonic_period(&full, &windows, bounds, span_beats, f64::from(harmonic))?;
            evaluate_harmonic(&full, &windows, p_star, harmonic)
        })
}

fn search_harmonic_period(
    full: &WitnessWindow,
    windows: &[WitnessWindow; consts::PERIOD_WITNESS_WINDOWS],
    (p_lo, p_hi): (f64, f64),
    span_beats: usize,
    h: f64,
) -> Option<f64> {
    const STEPS_PER_LOBE: f64 = 8.0;
    const MAX_COARSE_STEPS: usize = 16_384;
    const BRACKET_RADIUS: usize = 2;
    const TWO: f64 = 2.0;
    const HALF: f64 = 0.5;
    const PHI: f64 = 0.618_033_988_749_894_9;

    let steps =
        ((TWO * consts::PERIOD_WITNESS_SEARCH_RATIO) * STEPS_PER_LOBE * h * span_beats.to_f64()?)
            .ceil()
            .to_usize()?
            .clamp(consts::PERIOD_WITNESS_COARSE_STEPS, MAX_COARSE_STEPS);
    let step = (p_hi - p_lo) / steps.to_f64()?;
    let (mut best_idx, mut best_score) = (0_usize, f64::NEG_INFINITY);
    for i in 0..=steps {
        let p = p_lo + i.to_f64()? * step;
        let min_w = windows.iter().fold(f64::INFINITY, |acc, w| {
            acc.min(circular_stats(&w.onsets, p, h).0)
        });
        if min_w > best_score {
            let score = min_w.min(circular_stats(&full.onsets, p, h).0);
            if score > best_score {
                best_score = score;
                best_idx = i;
            }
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
    let (first, last) = ctx.stretch_beats.endpoints(ctx.origin, ctx.rate)?;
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
    const P75_NUM: usize = 3;
    const P75_DEN: usize = 4;

    let first = ctx
        .stretch_beats
        .first_at_or_after(lo_ord, ctx.origin, ctx.rate)?;
    let last = ctx
        .stretch_beats
        .last_before(hi_ord, ctx.origin, ctx.rate)?;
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
        if !event_edge_clean(ctx, ev.frame(), first.0, last.0) {
            continue;
        }
        let [kick, snare, _] = ev.raw_voices();
        let w = PercussionEvent::decode_amp(kick) + PercussionEvent::decode_amp(snare);
        if w > 0.0 {
            raw.push((t, w));
        }
    }
    if raw.is_empty() {
        return None;
    }
    let p75_idx = ((raw.len().saturating_mul(P75_NUM)) / P75_DEN).min(raw.len() - 1);
    let floor = raw
        .select_nth_unstable_by(p75_idx, |a, b| a.1.total_cmp(&b.1))
        .1
        .1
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
