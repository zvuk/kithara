use std::{f64::consts::TAU, ops::Range};

use kithara_beat::GridBeat;
use num_traits::ToPrimitive;

use super::ORDINAL_TOLERANCE_BEATS;
use crate::consts::{self, STEADY_WINDOW_DRIFT_SECONDS};

type Stretch<'a> = (&'a [(u64, GridBeat)], TempoLine);

#[derive(Clone, Copy, fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(super) struct TempoLine {
    intercept: f64,
    #[field(get, set(chain = false, const_fn = true), copy, vis = "pub(super)")]
    period: f64,
}

pub(in crate::artifact) struct PlacedStretch {
    /// The lattice of the published beats, read in their published ordinals.
    pub(super) line: TempoLine,
    pub(in crate::artifact) range: Range<usize>,
}

pub(super) struct Placement {
    pub(super) measured: Vec<(u64, GridBeat)>,
    pub(super) seams: Vec<GridBeat>,
    pub(super) stretches: Vec<PlacedStretch>,
    pub(super) bpm: f64,
    /// Ordinal of the first published beat of the longest stretch. That
    /// stretch states `bpm`.
    pub(super) anchor: Option<i64>,
    pub(super) archive_witness_eligible: bool,
}

struct SearchBudget {
    limit: Option<usize>,
    used: usize,
    exceeded: bool,
}

impl SearchBudget {
    const fn new(limit: Option<usize>) -> Self {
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

impl TempoLine {
    /// The lattice time of a whole beat, rounded to nanoseconds.
    pub(super) fn at(self, ordinal: i64) -> Option<f64> {
        Some(Self::round_nanos(
            self.intercept + ordinal.to_f64()? * self.period,
        ))
    }

    fn coordinate(self, at: f64) -> f64 {
        (at - self.intercept) / self.period
    }

    fn phase(markers: &[(u64, GridBeat)], period: f64) -> Self {
        let origin = markers[0].1.at;
        let (sin, cos) = markers.iter().fold((0.0, 0.0), |(sin, cos), (_, beat)| {
            let angle = TAU * (beat.at - origin) / period;
            let (s, c) = angle.sin_cos();
            (sin + s, cos + c)
        });
        Self {
            intercept: origin + sin.atan2(cos) * period / TAU,
            period,
        }
    }

    fn refine(self, markers: &[(u64, GridBeat)]) -> Self {
        let (count, x, y) = markers
            .iter()
            .filter(|(_, beat)| self.supports(beat.at))
            .fold((0.0, 0.0, 0.0), |(n, x, y), (_, beat)| {
                (n + 1.0, x + self.coordinate(beat.at).round(), y + beat.at)
            });
        if count < 2.0 {
            return self;
        }
        let mean_x = x / count;
        let mean_y = y / count;
        let (variance, covariance) = markers
            .iter()
            .filter(|(_, beat)| self.supports(beat.at))
            .fold((0.0, 0.0), |(variance, covariance), (_, beat)| {
                let dx = self.coordinate(beat.at).round() - mean_x;
                (variance + dx * dx, covariance + dx * (beat.at - mean_y))
            });
        if variance <= 0.0 {
            return self;
        }
        let period = covariance / variance;
        if !period.is_finite() || period <= 0.0 {
            return self;
        }
        Self {
            intercept: mean_y - period * mean_x,
            period,
        }
    }

    fn residual(self, at: f64) -> f64 {
        let beat = self.coordinate(at);
        (beat - beat.round()).abs() * self.period
    }

    pub(super) fn round_nanos(at: f64) -> f64 {
        (at * consts::NANOS_PER_SECOND).round() / consts::NANOS_PER_SECOND
    }

    fn score(self, markers: &[(u64, GridBeat)]) -> (usize, f64) {
        markers.iter().fold((0, 0.0), |(count, error), (_, beat)| {
            let residual = self.residual(beat.at);
            if residual <= consts::STEADY_TOLERANCE_SECONDS {
                (count + 1, error + residual * residual)
            } else {
                (count, error)
            }
        })
    }

    fn snap(self, mut beat: GridBeat) -> Option<GridBeat> {
        let coordinate = self.coordinate(beat.at);
        if (coordinate - coordinate.round()).abs() > ORDINAL_TOLERANCE_BEATS {
            return None;
        }
        beat.ordinal = coordinate.round().to_i64()?;
        beat.at = self.at(beat.ordinal)?;
        (beat.at >= 0.0).then_some(beat)
    }

    fn supports(self, at: f64) -> bool {
        self.residual(at) <= consts::STEADY_TOLERANCE_SECONDS
    }

    /// The same period through the published beat `ordinal` at `at`.
    pub(super) fn through(self, ordinal: i64, at: f64) -> Option<Self> {
        let intercept = at - ordinal.to_f64()? * self.period;
        intercept.is_finite().then_some(Self { intercept, ..self })
    }
}

fn search(markers: &[(u64, GridBeat)], seed: f64, budget: &mut SearchBudget) -> Option<TempoLine> {
    const SEARCH_DRIFT_FRACTION: f64 = 0.25;

    if !budget.charge(Some(markers.len())) {
        return None;
    }
    let mut best = TempoLine::phase(markers, seed);
    let mut score = best.score(markers);
    let span = markers[markers.len() - 1].1.at - markers[0].1.at;
    if span > 0.0 {
        let step = consts::STEADY_TOLERANCE_SECONDS * seed / span * SEARCH_DRIFT_FRACTION;
        if !budget.charge_loop((span, seed, step), markers.len()) {
            return None;
        }
        let mut period = seed * (1.0 - consts::FIT_PERIOD_SEARCH_RATIO);
        while period <= seed * (1.0 + consts::FIT_PERIOD_SEARCH_RATIO) {
            let line = TempoLine::phase(markers, period);
            let candidate = line.score(markers);
            if candidate.0 > score.0 || (candidate.0 == score.0 && candidate.1 < score.1) {
                best = line;
                score = candidate;
            }
            let next = period + step;
            if next <= period {
                break;
            }
            period = next;
        }
    }
    Some(best.refine(markers))
}

fn departure(markers: &[(u64, GridBeat)], line: TempoLine) -> Option<Range<usize>> {
    let window = consts::MIN_STEADY_BEATS;
    let mut run: Option<Range<usize>> = None;
    let mut longest: Option<Range<usize>> = None;
    let mut on_line = 0;
    for (index, (_, beat)) in markers.iter().enumerate() {
        on_line += usize::from(line.supports(beat.at));
        if index >= window {
            on_line -= usize::from(line.supports(markers[index - window].1.at));
        }
        if index + 1 >= window && on_line * 2 <= window {
            let start = index + 1 - window;
            let range = run.get_or_insert(start..index + 1);
            range.end = index + 1;
            if longest.as_ref().is_none_or(|best| range.len() > best.len()) {
                longest = Some(range.clone());
            }
        } else {
            run = None;
        }
    }
    longest
}

fn separate(markers: &[(u64, GridBeat)], parent: TempoLine, child: TempoLine) -> Range<usize> {
    let mut start = 0;
    let mut gain = 0.0;
    let mut best_gain = 0.0;
    let mut best = 0..markers.len();
    for (index, (_, beat)) in markers.iter().enumerate() {
        let old = parent
            .residual(beat.at)
            .min(consts::STEADY_TOLERANCE_SECONDS);
        let new = child
            .residual(beat.at)
            .min(consts::STEADY_TOLERANCE_SECONDS);
        gain += old * old - new * new;
        if gain > best_gain {
            best_gain = gain;
            best = start..index + 1;
        }
        if gain < 0.0 {
            start = index + 1;
            gain = 0.0;
        }
    }
    best
}

fn seam_supported(at: f64, line: TempoLine, other: TempoLine) -> bool {
    other.supports(at)
        && line.supports(other.intercept + other.coordinate(at).round() * other.period)
}

fn omitted_left_seam(
    prev_line_at: f64,
    first_other_at: f64,
    line: TempoLine,
    other: TempoLine,
) -> bool {
    let seam = other.intercept + (other.coordinate(first_other_at).round() - 1.0) * other.period;
    seam.is_finite()
        && seam > prev_line_at
        && seam < first_other_at
        && line.supports(seam)
        && (line.coordinate(seam).round() - line.coordinate(prev_line_at).round()) == 1.0
}

fn omitted_right_seam(
    last_other_at: f64,
    next_line_at: f64,
    line: TempoLine,
    other: TempoLine,
) -> bool {
    let seam = other.intercept + (other.coordinate(last_other_at).round() + 1.0) * other.period;
    seam.is_finite()
        && seam > last_other_at
        && seam < next_line_at
        && line.supports(seam)
        && (line.coordinate(next_line_at).round() - line.coordinate(seam).round()) == 1.0
}

fn connects_at_seam(
    markers: &[(u64, GridBeat)],
    abs_range: &Range<usize>,
    (line, other): (TempoLine, TempoLine),
) -> bool {
    if abs_range.is_empty() {
        return false;
    }
    let base_seam =
        other.intercept + other.coordinate(markers[abs_range.start].1.at).round() * other.period;
    if line.supports(base_seam) {
        return true;
    }
    let left = abs_range.start > 0
        && (seam_supported(markers[abs_range.start - 1].1.at, line, other)
            || omitted_left_seam(
                markers[abs_range.start - 1].1.at,
                markers[abs_range.start].1.at,
                line,
                other,
            ));
    let right = abs_range.end < markers.len()
        && (seam_supported(markers[abs_range.end - 1].1.at, line, other)
            || seam_supported(markers[abs_range.end].1.at, line, other)
            || omitted_right_seam(
                markers[abs_range.end - 1].1.at,
                markers[abs_range.end].1.at,
                line,
                other,
            ));
    left || right
}

fn claims_trailing_beat(
    markers: &[(u64, GridBeat)],
    end: usize,
    (line, other): (TempoLine, TempoLine),
) -> bool {
    if end == 0 || end + 1 >= markers.len() {
        return false;
    }
    let (prev_at, cur_at, next_at) = (
        markers[end - 1].1.at,
        markers[end].1.at,
        markers[end + 1].1.at,
    );
    let tolerance = consts::STEADY_TOLERANCE_SECONDS;
    other.supports(cur_at)
        && (cur_at - prev_at - other.period).abs() <= tolerance
        && (next_at - cur_at - line.period).abs() > tolerance
}

fn departure_range(
    markers: &[(u64, GridBeat)],
    range: &Range<usize>,
    changed: &[(u64, GridBeat)],
    (line, other): (TempoLine, TempoLine),
) -> Range<usize> {
    let mut bounds = separate(changed, line, other);
    if bounds.start > 0 {
        let previous = changed[bounds.start - 1].1.at;
        let precision = 1e-9 + 8.0 * f64::EPSILON * previous.abs();
        if line.residual(previous) <= precision && other.residual(previous) <= precision {
            bounds.start -= 1;
        }
    }
    let mut abs_range = range.start + bounds.start..range.start + bounds.end;
    if claims_trailing_beat(markers, abs_range.end, (line, other)) {
        abs_range.end += 1;
    }
    abs_range
}

fn departure_period_seed(changed: &[(u64, GridBeat)], line: TempoLine) -> Option<f64> {
    let mut gaps: Vec<_> = changed
        .windows(2)
        .filter(|pair| !line.supports(pair[0].1.at) || !line.supports(pair[1].1.at))
        .map(|pair| pair[1].1.at - pair[0].1.at)
        .filter(|&gap| gap.is_finite() && gap > 0.0)
        .collect();
    gaps.sort_by(f64::total_cmp);
    gaps.get(gaps.len() / 2).copied()
}

/// Measure adjacent observations around departures. Keep parent-line matches
/// so they do not become missing-beat gaps.
fn stretches<'a>(
    markers: &'a [(u64, GridBeat)],
    seed: f64,
    budget: &mut SearchBudget,
    out: &mut Vec<Stretch<'a>>,
) -> bool {
    if markers.is_empty() {
        return true;
    }
    let Some(line) = search(markers, seed, budget) else {
        return false;
    };
    if let Some(range) = departure(markers, line)
        && range.len() < markers.len()
    {
        let changed = &markers[range.clone()];
        let departures: Vec<_> = changed
            .iter()
            .copied()
            .filter(|(_, beat)| !line.supports(beat.at))
            .collect();
        if departures.len() >= 2
            && let Some(departure_seed) = departure_period_seed(changed, line)
        {
            let Some(other) = search(&departures, departure_seed, budget) else {
                return false;
            };
            let support = other.score(changed).0;
            let abs_range = departure_range(markers, &range, changed, (line, other));
            if support >= consts::MIN_STEADY_BEATS
                && support > line.score(changed).0
                && connects_at_seam(markers, &abs_range, (line, other))
            {
                if !stretches(&markers[..abs_range.start], line.period, budget, out) {
                    return false;
                }
                out.push((
                    &markers[abs_range.clone()],
                    other.refine(&markers[abs_range.clone()]),
                ));
                return stretches(&markers[abs_range.end..], line.period, budget, out);
            }
        }
    }
    match split_window_drift(markers, line, budget, out) {
        Some(true) => true,
        Some(false) => {
            out.push((markers, line));
            true
        }
        None => false,
    }
}

fn ols_period(times: impl IntoIterator<Item = f64>, window_beats: usize) -> Option<f64> {
    if window_beats < 2 {
        return None;
    }
    let mean = window_beats.to_f64()? / 2.0;
    let mut times = times.into_iter();
    let origin = times.next()?;
    let (count, variance, covariance) = std::iter::once(origin).chain(times).enumerate().try_fold(
        (0_usize, 0.0, 0.0),
        |(count, variance, covariance), (index, at)| {
            let centered = index.to_f64()? - mean;
            Some((
                count + 1,
                variance + centered * centered,
                covariance + centered * (at - origin),
            ))
        },
    )?;
    if count <= window_beats || variance <= 0.0 {
        return None;
    }
    let period = covariance / variance;
    (period.is_finite() && period > 0.0).then_some(period)
}

pub(super) fn window_ols_period(times: &[f64], window_beats: usize) -> Option<f64> {
    if window_beats < 2 || times.len() <= window_beats {
        return None;
    }
    let times = &times[..=window_beats];
    let correction = isolated_phase_step(times);
    ols_period(
        times.iter().enumerate().map(|(index, at)| {
            at - correction.map_or(
                0.0,
                |(start, delta)| {
                    if index >= start { delta } else { 0.0 }
                },
            )
        }),
        window_beats,
    )
}

/// The period a window's intervals correct around: the median of its first,
/// middle and last interval.
fn reference_period(times: &[f64]) -> Option<f64> {
    let intervals = times.len().checked_sub(1)?;
    if intervals < 2 {
        return None;
    }
    let mut candidates =
        [0, intervals / 2, intervals - 1].map(|index| times[index + 1] - times[index]);
    candidates.sort_by(f64::total_cmp);
    Some(candidates[1])
}

/// One large interval correction between equal periods changes phase, not tempo.
fn isolated_phase_step(times: &[f64]) -> Option<(usize, f64)> {
    let period = reference_period(times)?;
    let mut correction = None;
    for (index, pair) in times.windows(2).enumerate() {
        let delta = pair[1] - pair[0] - period;
        let precision = 1e-9 + 8.0 * f64::EPSILON * pair[0].abs().max(pair[1].abs());
        if delta.abs() <= precision {
            continue;
        }
        if correction.is_some() {
            return None;
        }
        correction = Some((index + 1, delta));
    }
    correction.filter(|(_, delta)| delta.abs() > STEADY_WINDOW_DRIFT_SECONDS)
}

/// A detector reports beats on its frame grid. One frame inside a 32-beat
/// window moves its period by 20 ms over those beats. That is twice the drift
/// limit, so a run on one detector-frame phase carries no window tempo
/// evidence. Its geometry follows the departure rule. A run that leaves that
/// phase keeps its measured periods, so a tempo step under observation jitter
/// or near a whole frame count still splits.
fn frame_quantized(run: &[(usize, f64)]) -> bool {
    let Some((_, first)) = run.first() else {
        return false;
    };
    run.iter().all(|(_, at)| {
        let offset = at - first;
        let frames = (offset / consts::DETECTOR_FRAME_SECONDS).round();
        (offset - frames * consts::DETECTOR_FRAME_SECONDS).abs()
            <= consts::DETECTOR_FRAME_TOLERANCE_SECONDS
    })
}

/// Windows of a supported run. A marker that names the same lattice beat as
/// the last kept marker adds no window evidence and leaves the run intact.
fn supported_windows(markers: &[(u64, GridBeat)], line: TempoLine) -> Vec<(usize, f64)> {
    let window = consts::DRIFT_WINDOW_BEATS;
    let step = consts::DRIFT_STEP_BEATS;
    let mut run: Vec<(usize, f64)> = Vec::new();
    let mut windows = Vec::new();
    let mut previous: Option<f64> = None;
    for (index, (_, beat)) in markers.iter().enumerate() {
        let supports = line.supports(beat.at);
        let broken = previous.is_some_and(|at| {
            let gap = beat.at - at;
            !gap.is_finite() || gap <= 0.0 || gap > line.period * 1.5
        });
        if !supports || broken {
            push_run_windows(&run, window, step, &mut windows);
            run.clear();
        }
        let repeated = run.last().is_some_and(|(_, at)| {
            line.coordinate(*at).round() == line.coordinate(beat.at).round()
        });
        if supports && !repeated {
            run.push((index, beat.at));
        }
        previous = Some(beat.at);
    }
    push_run_windows(&run, window, step, &mut windows);
    windows
}

/// Appends the period of each window of a supported run. A window wider than
/// `DRIFT_WINDOW_BEATS` measures nothing. A run on one detector-frame phase
/// measures no tempo.
fn push_run_windows(run: &[(usize, f64)], window: usize, step: usize, out: &mut Vec<(usize, f64)>) {
    if run.len() <= window
        || step == 0
        || window > consts::DRIFT_WINDOW_BEATS
        || frame_quantized(run)
    {
        return;
    }
    let last = run.len() - 1 - window;
    let mut times = [0.0; consts::DRIFT_WINDOW_BEATS + 1];
    for start in (0..=last)
        .step_by(step)
        .chain((!last.is_multiple_of(step)).then_some(last))
    {
        for (slot, (_, at)) in times.iter_mut().zip(&run[start..=start + window]) {
            *slot = *at;
        }
        if let Some(period) = window_ols_period(&times[..=window], window) {
            out.push((run[start].0, period));
        }
    }
}

/// Drift between two window periods over `DRIFT_WINDOW_BEATS`, rounded to
/// nanoseconds so a drift at the stated limit equals the limit.
pub(super) fn window_drift_seconds(window_period: f64, period: f64) -> Option<f64> {
    let drift = TempoLine::round_nanos(
        consts::DRIFT_WINDOW_BEATS.to_f64()? * (window_period - period).abs(),
    );
    drift.is_finite().then_some(drift)
}

/// Largest drift between the extremes of the measured window periods and the
/// selected period.
pub(super) fn maximum_window_drift(
    periods: impl IntoIterator<Item = f64>,
    selected_period: f64,
) -> Option<f64> {
    if !selected_period.is_finite() || selected_period <= 0.0 {
        return None;
    }
    let (minimum, maximum, observed) = periods.into_iter().try_fold(
        (selected_period, selected_period, false),
        |(minimum, maximum, _), period| {
            (period.is_finite() && period > 0.0).then_some((
                minimum.min(period),
                maximum.max(period),
                true,
            ))
        },
    )?;
    if !observed {
        return None;
    }
    window_drift_seconds(maximum, minimum)
}

/// The first window that drifts from the opening window states the split. A
/// window start with fewer than `MIN_STEADY_BEATS` markers on either side falls
/// back to the middle of the stretch. The split never separates a repeated
/// marker from its beat.
fn period_change_split(
    markers: &[(u64, GridBeat)],
    windows: &[(usize, f64)],
    line: TempoLine,
) -> Option<usize> {
    let min = consts::MIN_STEADY_BEATS;
    if markers.len() < min.saturating_mul(2) {
        return None;
    }
    let opening = windows.first()?.1;
    let legal = min..=markers.len() - min;
    let changed = windows.iter().skip(1).find(|(_, period)| {
        window_drift_seconds(*period, opening)
            .is_some_and(|drift| drift > STEADY_WINDOW_DRIFT_SECONDS)
    });
    let split = changed
        .filter(|(start, _)| legal.contains(start))
        .map_or(markers.len() / 2, |(start, _)| *start);
    let beat = |index: usize| line.coordinate(markers[index].1.at).round();
    let starts_new_beat = |split: usize| beat(split) != beat(split - 1);
    (split..=*legal.end())
        .chain((*legal.start()..split).rev())
        .find(|&split| starts_new_beat(split))
}

/// Split a stretch that drifts. The result is `None` when the search budget
/// is exceeded, `Some(true)` when both halves are placed, and `Some(false)`
/// when the stretch stays whole.
fn split_window_drift<'a>(
    markers: &'a [(u64, GridBeat)],
    line: TempoLine,
    budget: &mut SearchBudget,
    out: &mut Vec<Stretch<'a>>,
) -> Option<bool> {
    let windows = supported_windows(markers, line);
    let Some(drift) = maximum_window_drift(windows.iter().map(|(_, period)| *period), line.period)
    else {
        return Some(false);
    };
    if drift <= STEADY_WINDOW_DRIFT_SECONDS {
        return Some(false);
    }
    let Some(split) = period_change_split(markers, &windows, line) else {
        return Some(false);
    };
    if !stretches(&markers[..split], line.period, budget, out) {
        return None;
    }
    if !stretches(&markers[split..], line.period, budget, out) {
        return None;
    }
    Some(true)
}

pub(super) fn place(
    markers: &[(u64, GridBeat)],
    bpm: f64,
    duration: Option<f64>,
    budget: Option<usize>,
) -> Option<Placement> {
    let seed = consts::SECONDS_PER_MINUTE / bpm;
    let mut pieces = Vec::new();
    let mut search_budget = SearchBudget::new(budget);
    if !stretches(markers, seed, &mut search_budget, &mut pieces) {
        return None;
    }
    let mut measured: Vec<(u64, GridBeat)> = Vec::with_capacity(markers.len());
    let mut seams: Vec<GridBeat> = Vec::new();
    let mut placed_stretches: Vec<PlacedStretch> = Vec::with_capacity(pieces.len());
    let mut longest = 0;
    let mut tempo = bpm;
    let mut anchor = None;
    for (piece_markers, line) in pieces {
        let prev_line = placed_stretches.last().map(|stretch| stretch.line);
        if let Some((stretch, seam)) =
            append(piece_markers, line, prev_line, duration, &mut measured)
        {
            if let Some(seam) = seam.filter(|seam| {
                markers.iter().all(|(_, marker)| {
                    (marker.at - seam.at).abs() > consts::STEADY_TOLERANCE_SECONDS
                })
            }) {
                seams.push(seam);
            }
            let count = stretch.range.len();
            if count > longest {
                longest = count;
                tempo = consts::SECONDS_PER_MINUTE / stretch.line.period();
                anchor = measured
                    .get(stretch.range.start)
                    .map(|(_, beat)| beat.ordinal);
            }
            placed_stretches.push(stretch);
        }
    }
    Some(Placement {
        measured,
        seams,
        stretches: placed_stretches,
        bpm: tempo,
        anchor,
        archive_witness_eligible: !search_budget.exceeded,
    })
}

struct SeamStep {
    inferred_at: Option<f64>,
    step: i64,
}

fn eval_seam_candidate(
    last: GridBeat,
    prev: TempoLine,
    (first_at, first_coord): (f64, f64),
    line: TempoLine,
    (prev_steps, next_steps): (i64, i64),
) -> Option<(f64, SeamStep)> {
    let tolerance = consts::STEADY_TOLERANCE_SECONDS;
    let prev_seam = last.at + prev_steps.to_f64()? * prev.period;
    if prev_seam > first_at + tolerance || !line.supports(prev_seam) {
        return None;
    }
    let seam_coord = line.coordinate(prev_seam).round();
    if (first_coord - seam_coord).to_i64()? != next_steps {
        return None;
    }
    let inferred_at = (prev_steps == 1 && next_steps == 1).then(|| {
        let line_seam = line.intercept + seam_coord * line.period;
        TempoLine::round_nanos(0.5 * (prev_seam + line_seam))
    });
    Some((
        TempoLine::round_nanos(line.residual(prev_seam)),
        SeamStep {
            inferred_at,
            step: prev_steps + next_steps,
        },
    ))
}

fn best_seam_candidate(
    last: GridBeat,
    prev: TempoLine,
    first: (f64, f64),
    line: TempoLine,
    candidates: &[(i64, i64)],
) -> Option<(f64, SeamStep)> {
    candidates
        .iter()
        .filter_map(|&steps| eval_seam_candidate(last, prev, first, line, steps))
        .min_by(|left, right| left.0.total_cmp(&right.0))
}

fn seam_step(
    last: GridBeat,
    prev_line: Option<TempoLine>,
    first: GridBeat,
    line: TempoLine,
) -> Option<SeamStep> {
    let tolerance = consts::STEADY_TOLERANCE_SECONDS;
    let gap = first.at - last.at;
    if let Some(prev) = prev_line {
        let first_point = (first.at, line.coordinate(first.at).round());
        let primary_max = prev.period + line.period + 2.0 * tolerance;
        let primary = (0.0..=primary_max)
            .contains(&gap)
            .then(|| best_seam_candidate(last, prev, first_point, line, &[(0, 1), (1, 0), (1, 1)]))
            .flatten()
            .map(|(residual, step)| (residual, false, step));
        let two_beat_max = 2.0 * prev.period.max(line.period) + 2.0 * tolerance;
        let two_beat = (0.0..=two_beat_max)
            .contains(&gap)
            .then(|| best_seam_candidate(last, prev, first_point, line, &[(2, 0), (0, 2)]))
            .flatten()
            .map(|(residual, step)| (residual, true, step));
        if let Some((_, _, transition)) =
            [primary, two_beat]
                .into_iter()
                .flatten()
                .min_by(|left, right| {
                    left.0
                        .total_cmp(&right.0)
                        .then_with(|| left.1.cmp(&right.1))
                })
        {
            return Some(transition);
        }
    }
    Some(SeamStep {
        inferred_at: None,
        step: (gap / line.period).round().max(1.0).to_i64()?,
    })
}

fn verified_seam(
    last: GridBeat,
    first_at: f64,
    first_ordinal: i64,
    duration: Option<f64>,
    inferred_at: Option<f64>,
) -> Option<GridBeat> {
    let at = inferred_at?;
    let ordinal = last.ordinal.checked_add(1)?;
    let in_time = at > last.at && at < first_at && !duration.is_some_and(|limit| at > limit);
    (in_time && ordinal < first_ordinal).then_some(GridBeat { at, ordinal })
}

fn append(
    markers: &[(u64, GridBeat)],
    line: TempoLine,
    prev_line: Option<TempoLine>,
    duration: Option<f64>,
    kept: &mut Vec<(u64, GridBeat)>,
) -> Option<(PlacedStretch, Option<GridBeat>)> {
    let mut snapped = markers
        .iter()
        .filter_map(|(frame, beat)| line.snap(*beat).map(|beat| (*frame, beat)))
        .filter(|(_, beat)| !duration.is_some_and(|limit| beat.at > limit));
    let first = snapped.next()?;
    let (shift, inferred_seam) = match kept.last() {
        Some((_, last)) => {
            let transition = seam_step(*last, prev_line, first.1, line)?;
            let first_ordinal = last.ordinal.checked_add(transition.step)?;
            let shift = first_ordinal.checked_sub(first.1.ordinal)?;
            let seam = verified_seam(
                *last,
                first.1.at,
                first_ordinal,
                duration,
                transition.inferred_at,
            );
            (shift, seam)
        }
        None => (first.1.ordinal.checked_neg()?, None),
    };
    let start = kept.len();
    for (frame, mut beat) in std::iter::once(first).chain(snapped) {
        let Some(ordinal) = beat.ordinal.checked_add(shift) else {
            continue;
        };
        beat.ordinal = ordinal;
        if kept
            .last()
            .is_some_and(|(_, last)| beat.ordinal <= last.ordinal || beat.at <= last.at)
        {
            continue;
        }
        kept.push((frame, beat));
    }
    let end = kept.len();
    let line = line.through(shift, line.intercept)?;
    (end > start).then_some((
        PlacedStretch {
            line,
            range: start..end,
        },
        inferred_seam,
    ))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn place_aborts_before_search_when_budget_or_span_exceeded() {
        let extreme = [
            (
                0,
                GridBeat {
                    at: 0.0,
                    ordinal: 0,
                },
            ),
            (
                1,
                GridBeat {
                    at: 1e10,
                    ordinal: 0,
                },
            ),
        ];
        assert!(
            place(
                &extreme,
                120.0,
                None,
                Some(consts::ARCHIVE_WITNESS_MAX_FIT_EVALS)
            )
            .is_none()
        );

        let steady: Vec<_> = (0_u64..64)
            .map(|i| {
                (
                    i * 22_050,
                    GridBeat {
                        at: i.to_f64().expect("i") * 0.5,
                        ordinal: 0,
                    },
                )
            })
            .collect();
        assert!(place(&steady, 120.0, None, Some(10)).is_none());
        let bounded = place(
            &steady,
            120.0,
            None,
            Some(consts::ARCHIVE_WITNESS_MAX_FIT_EVALS),
        )
        .expect("steady fits budget");
        let live = place(&steady, 120.0, None, None).expect("live fits");
        assert!(bounded.archive_witness_eligible);
        assert_eq!(bounded.measured, live.measured);
    }

    #[kithara::test]
    #[case::early_forward(8, 0.02)]
    #[case::late_backward(24, -0.02)]
    fn one_phase_correction_does_not_change_the_measured_period(
        #[case] start: i32,
        #[case] correction: f64,
    ) {
        let times: Vec<_> = (0..=32)
            .map(|ordinal| {
                f64::from(ordinal) * 0.5 + if ordinal >= start { correction } else { 0.0 }
            })
            .collect();
        let period = window_ols_period(&times, 32).expect("measured window period");
        assert!((period - 0.5).abs() < 1e-12);
    }

    #[kithara::test]
    fn window_drift_at_the_limit_equals_the_limit() {
        assert_eq!(window_drift_seconds(0.500_312_5, 0.5), Some(0.010));
        assert_eq!(
            maximum_window_drift([0.500_312_5, 0.5], 0.500_156_25),
            Some(0.010)
        );
    }

    #[kithara::test]
    fn ninety_bpm_departure_retains_its_measured_period() {
        let markers: Vec<_> = (0..95_u32)
            .map(|ordinal| {
                let frame = if ordinal < 48 {
                    u64::from(ordinal) * 24_000
                } else {
                    47 * 24_000 + u64::from(ordinal - 47) * 32_000
                };
                let at = frame.to_f64().expect("fixture source frame") / 48_000.0;
                (frame, GridBeat { at, ordinal: 0 })
            })
            .collect();
        let placement = place(&markers, 120.0, None, None).expect("placement");
        assert_eq!(placement.measured.len(), markers.len());
        let last = placement.stretches.last().expect("closing stretch");
        assert!((last.line.period - 2.0 / 3.0).abs() < 1e-6);
    }

    /// Later stretches start at published ordinals above zero. Each line reads
    /// every published beat of its stretch and the next beat.
    #[kithara::test]
    fn a_placed_stretch_line_is_the_lattice_of_its_published_beats() {
        const BEATS: u32 = 96;
        const RATE: f64 = 48_000.0;
        const PERIOD: u64 = 24_000;
        const STEP_AT: u32 = 47;
        const STEP: u64 = 48;
        const TOLERANCE: f64 = 1e-9;
        let markers: Vec<_> = (0..BEATS)
            .map(|beat| {
                let frame =
                    u64::from(beat) * PERIOD + u64::from(beat.saturating_sub(STEP_AT)) * STEP;
                (
                    frame,
                    GridBeat {
                        at: frame.to_f64().expect("frame fits f64") / RATE,
                        ordinal: 0,
                    },
                )
            })
            .collect();
        let placement = place(&markers, consts::BPM, None, None).expect("placement");
        let starts: Vec<_> = placement
            .stretches
            .iter()
            .map(|stretch| placement.measured[stretch.range.start].1.ordinal)
            .collect();
        assert!(
            starts.len() > 1,
            "the tempo step splits the fixture: {starts:?}"
        );
        assert!(
            starts.last().is_some_and(|&start| start > 0),
            "a later stretch starts above zero: {starts:?}"
        );
        for (index, stretch) in placement.stretches.iter().enumerate() {
            let range = stretch.range.start..stretch.range.end;
            for (_, beat) in &placement.measured[range] {
                let at = stretch.line.at(beat.ordinal).expect("lattice time");
                assert!(
                    (at - beat.at).abs() <= TOLERANCE,
                    "stretch {index} reads beat {} at {at}, published {}",
                    beat.ordinal,
                    beat.at
                );
            }
            let last = placement.measured[stretch.range.end - 1].1;
            let next = stretch
                .line
                .at(last.ordinal + 1)
                .expect("next lattice time");
            assert!(
                (next - last.at - stretch.line.period()).abs() <= TOLERANCE,
                "stretch {index} continues past its last beat"
            );
        }
    }

    /// The period witness moves a stretch to a new period through one beat.
    /// The anchored line reads that beat and every other ordinal of the new
    /// lattice.
    #[kithara::test]
    fn a_line_through_a_published_beat_reads_the_retimed_lattice() {
        const PIN_ORDINAL: i64 = 16;
        const SPAN: i64 = 32;
        const REACH: i64 = 40;
        const OLD_PERIOD: f64 = 0.5;
        const PERIOD: f64 = 0.500_02;
        const PIN_AT: f64 = 10.000_020_833;
        const TOLERANCE: f64 = 1e-9;
        let pin_at = TempoLine::round_nanos(PIN_AT);
        let mut line = TempoLine {
            intercept: PIN_AT,
            period: OLD_PERIOD,
        };
        line.set_period(PERIOD);
        let line = line
            .through(PIN_ORDINAL, pin_at)
            .expect("the anchored line");
        assert_eq!(line.at(PIN_ORDINAL), Some(pin_at));
        for ordinal in [PIN_ORDINAL - SPAN, PIN_ORDINAL + 1, PIN_ORDINAL + REACH] {
            let delta = (ordinal - PIN_ORDINAL)
                .to_f64()
                .expect("ordinal delta fits f64");
            let expected = TempoLine::round_nanos(pin_at + delta * PERIOD);
            assert!(
                (line.at(ordinal).expect("lattice time") - expected).abs() <= TOLERANCE,
                "ordinal {ordinal}"
            );
        }
    }

    /// Markers on one detector-frame phase state the frame grid, a refined
    /// marker included. Markers that leave that phase leave the run measured,
    /// even when each gap sits near a whole frame count.
    #[kithara::test]
    fn a_run_on_one_detector_frame_phase_is_the_frame_grid() {
        const QUANTIZED: [f64; 4] = [0.46, 0.48, 0.46, 0.48];
        const REFINED: [f64; 3] = [0.46, 0.4799, 0.46];
        const OFF_GRID: [f64; 4] = [0.49, 0.51, 0.49, 0.51];
        const OFF_GRID_STEP: [f64; 3] = [0.5, 0.5, 0.5005];
        const NEAR_FRAME: [f64; 3] = [0.499_812_5, 0.499_812_5, 0.500_187_5];
        let run = |gaps: &[f64]| {
            let mut at = 0.0;
            let mut run = Vec::with_capacity(gaps.len() + 1);
            for (index, gap) in std::iter::once(&0.0).chain(gaps).enumerate() {
                at += gap;
                run.push((index, at));
            }
            run
        };
        assert!(frame_quantized(&run(&QUANTIZED)));
        assert!(frame_quantized(&run(&REFINED)));
        assert!(!frame_quantized(&run(&OFF_GRID)));
        assert!(!frame_quantized(&run(&OFF_GRID_STEP)));
        assert!(!frame_quantized(&run(&NEAR_FRAME)));
    }
}
