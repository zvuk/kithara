use kithara_beat::GridBeat;
use num_traits::ToPrimitive;

use super::fit::window_ols_period;
use crate::consts::{self, STEADY_WINDOW_DRIFT_SECONDS};

/// Steady-fit class of one immutable publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GridSupportClass {
    /// All measured `32`-beat windows keep drift at most `10` ms.
    /// The largest measured residual stays at most `40` ms (`STEADY_TOLERANCE_SECONDS`).
    /// Measured grid geometry follows the selected lattice.
    Steady,
    /// Measured windows, global residuals, or lattice geometry reject the selected lattice.
    NonSteady,
    /// The publication lacks a selected lattice, measured windows, or a measured residual.
    Insufficient,
}

pub(super) fn selected_period_seconds(bpm: f64) -> Option<f64> {
    (bpm.is_finite() && bpm > 0.0).then_some(consts::SECONDS_PER_MINUTE / bpm)
}

pub(super) fn selected_phase_seconds(beat: GridBeat, period_seconds: f64) -> Option<f64> {
    let ordinal = beat.ordinal.to_f64()?;
    let phase = beat.at - ordinal * period_seconds;
    phase.is_finite().then_some(phase)
}

pub(super) fn lattice_residual_seconds(
    observed_at: f64,
    ordinal: i64,
    phase_seconds: f64,
    period_seconds: f64,
) -> Option<f64> {
    let ordinal = ordinal.to_f64()?;
    let residual = (observed_at - (phase_seconds + ordinal * period_seconds)).abs();
    residual.is_finite().then_some(residual)
}

/// Measures each complete window of one measured run and appends the periods.
/// A window wider than `DRIFT_WINDOW_BEATS` measures nothing.
pub(super) fn collect_window_periods(
    observations: &[(u64, f64)],
    window_beats: usize,
    step_beats: usize,
    out: &mut Vec<f64>,
) {
    if observations.len() <= window_beats
        || step_beats == 0
        || window_beats > consts::DRIFT_WINDOW_BEATS
    {
        return;
    }
    let last = observations.len() - 1 - window_beats;
    let starts = (0..=last)
        .step_by(step_beats)
        .chain((!last.is_multiple_of(step_beats)).then_some(last));
    let mut times = [0.0; consts::DRIFT_WINDOW_BEATS + 1];
    for start in starts {
        for (slot, (_, at)) in times
            .iter_mut()
            .zip(&observations[start..=start + window_beats])
        {
            *slot = *at;
        }
        if let Some(period) = window_ols_period(&times[..=window_beats], window_beats) {
            out.push(period);
        }
    }
}

pub(super) fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

pub(super) fn classify(
    period_seconds: Option<f64>,
    max_window_drift_seconds: Option<f64>,
    max_residual_seconds: Option<f64>,
    geometry_matches: bool,
) -> GridSupportClass {
    match (
        period_seconds,
        max_window_drift_seconds,
        max_residual_seconds,
    ) {
        (Some(_), Some(drift), Some(residual))
            if geometry_matches
                && drift <= STEADY_WINDOW_DRIFT_SECONDS
                && residual <= consts::STEADY_TOLERANCE_SECONDS =>
        {
            GridSupportClass::Steady
        }
        (Some(_), Some(_), Some(_)) => GridSupportClass::NonSteady,
        _ => GridSupportClass::Insufficient,
    }
}

pub(super) fn continues_measured_run(
    previous_at: f64,
    observed_at: f64,
    period_seconds: Option<f64>,
) -> bool {
    let gap = observed_at - previous_at;
    if !gap.is_finite() || gap <= 0.0 {
        return false;
    }
    period_seconds.is_none_or(|period| gap <= period * 1.5)
}

/// Two measured observations name the same lattice beat when their nearest
/// ordinals are equal.
pub(super) fn repeats_lattice_beat(previous: Option<i64>, ordinal: Option<i64>) -> bool {
    previous
        .zip(ordinal)
        .is_some_and(|(previous, ordinal)| previous == ordinal)
}
