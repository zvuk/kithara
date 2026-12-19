use kithara_beat::GridBeat;
use num_traits::ToPrimitive;

use crate::consts;

/// Maximum measured window drift admitted as a steady lattice, in seconds.
pub(super) const STEADY_WINDOW_DRIFT_SECONDS: f64 = 0.010;

/// Steady-fit class of one immutable publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum GridSupportClass {
    /// All measured `32`-beat windows keep drift at most `10` ms.
    Steady,
    /// Measured windows or global residuals reject the selected lattice.
    NonSteady,
    /// The publication lacks a selected lattice or enough measured windows.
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

pub(super) fn measured_window_drift_seconds(
    times: &[f64],
    window_beats: usize,
    period_seconds: f64,
) -> Option<f64> {
    if window_beats < 2 || times.len() <= window_beats || period_seconds <= 0.0 {
        return None;
    }
    let mean = window_beats.to_f64()? / 2.0;
    let (variance, covariance) = times[..=window_beats].iter().enumerate().try_fold(
        (0.0, 0.0),
        |(variance, covariance), (index, at)| {
            let centered = index.to_f64()? - mean;
            Some((
                variance + centered * centered,
                covariance + centered * (at - times[0]),
            ))
        },
    )?;
    let window_period = covariance / variance;
    let drift = window_beats.to_f64()? * (window_period - period_seconds).abs();
    drift.is_finite().then_some(drift)
}

pub(super) fn collect_window_drifts(
    times: &[f64],
    window_beats: usize,
    step_beats: usize,
    period_seconds: Option<f64>,
    out: &mut Vec<f64>,
) {
    let Some(period_seconds) = period_seconds else {
        return;
    };
    if times.len() <= window_beats || step_beats == 0 {
        return;
    }
    let last = times.len() - 1 - window_beats;
    let starts = (0..=last)
        .step_by(step_beats)
        .chain((last % step_beats != 0).then_some(last));
    for start in starts {
        if let Some(drift) =
            measured_window_drift_seconds(&times[start..], window_beats, period_seconds)
        {
            out.push(drift);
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
