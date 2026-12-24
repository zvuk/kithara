use std::{num::NonZeroU32, ops::Range};

use kithara_beat::GridBeat;
use kithara_signal::{AudioSpec, ChannelLayout, FrameCoverage};
use num_traits::ToPrimitive;

pub use super::support_lattice::GridSupportClass;
use super::{
    fit::{TempoLine, maximum_window_drift, window_drift_seconds},
    support_lattice::{
        classify, collect_window_periods, continues_measured_run, lattice_residual_seconds, median,
        repeats_lattice_beat, selected_period_seconds, selected_phase_seconds,
    },
};
use crate::{AnalysisFingerprint, AnalysisToken, TrackAnalysis, consts};

/// Measurements derived from one immutable publication, never an admission policy.
/// Source positions are raw source frames; confidence and finality remain on the
/// publication. An absent metric means insufficient observations or geometry.
#[derive(Clone, Debug, PartialEq, fieldwork::Fieldwork)]
#[non_exhaustive]
#[fieldwork(get)]
pub struct GridSupport<'analysis> {
    #[field(get, copy)]
    fingerprint: &'analysis AnalysisFingerprint,
    #[field(get, copy)]
    token: &'analysis AnalysisToken,
    #[field(get, copy)]
    source_sample_rate: NonZeroU32,
    /// Inliers divided by observed beats; absent without geometry or observations.
    #[field(get, copy)]
    coherence: Option<f64>,
    /// Detected markers within `inlier_tolerance_seconds` of published geometry.
    #[field(get, copy)]
    inlier_beats: Option<usize>,
    observed_bounds: Option<Range<u64>>,
    /// Maximum absolute phase departure in seconds over 32 beat intervals,
    /// sampled every 16 intervals within each clean span. For fitted times t,
    /// departure is |t[32] - 2*t[16] + t[0]|: the second half's departure from
    /// continuation of the first half's tempo. No full window means `None`.
    #[field(get, copy)]
    phase_drift_seconds: Option<f64>,
    clean_spans: Vec<Range<u64>>,
    /// Maximum absolute marker-to-grid displacement admitted as an inlier.
    #[field(get, copy)]
    inlier_tolerance_seconds: f64,
    #[field(get, copy)]
    revision: u64,
    #[field(get, copy)]
    drift_step_beats: usize,
    #[field(get, copy)]
    drift_window_beats: usize,
    #[field(get, copy)]
    observed_beats: usize,
    /// Period of the published lattice, taken from the existing fit.
    #[field(get, copy)]
    period_seconds: Option<f64>,
    /// Media time of lattice ordinal `0` on the published fit.
    #[field(get, copy)]
    phase_seconds: Option<f64>,
    /// Largest measured marker displacement from the selected lattice. Each
    /// residual is rounded to nanoseconds, as published beat times are.
    #[field(get, copy)]
    max_residual_seconds: Option<f64>,
    /// Root-mean-square measured marker displacement from the selected lattice.
    #[field(get, copy)]
    rms_residual_seconds: Option<f64>,
    /// Half-open hull of measured inliers that support the selected lattice.
    supported_bounds: Option<Range<u64>>,
    /// Median measured disagreement of `32`-beat windows with the selected period.
    /// Each drift is `32` times the window regression period error.
    /// Snapped geometry does not replace this measured value.
    #[field(get, copy)]
    median_window_drift_seconds: Option<f64>,
    /// Maximum accumulated drift, in seconds, across measured window periods and
    /// the selected period.
    #[field(get, copy)]
    max_window_drift_seconds: Option<f64>,
    /// Measured drift gate used for [`classification`](Self::classification).
    #[field(get, copy)]
    steady_drift_tolerance_seconds: f64,
    /// `Steady`, `NonSteady`, or `Insufficient` class of the selected lattice.
    #[field(get, copy)]
    classification: GridSupportClass,
}

impl TrackAnalysis {
    /// Measure covered observations against this publication's existing grid.
    /// No detector, refit, cache or scenario-specific threshold is run here.
    /// A grid-only publication has no observed support, even when final.
    #[must_use]
    pub fn grid_support(&self) -> GridSupport<'_> {
        let mut support = GridSupport::unmeasured(self);
        let Some(snapshot) = self.beat() else {
            return support;
        };
        let sample_rate = self.source_sample_rate();
        let spec = AudioSpec::new(ChannelLayout::unspecified(1), sample_rate);
        let origin = self
            .media_origin()
            .and_then(|origin| spec.frame_at(origin).ok());
        let has_grid_and_clock = self
            .grid()
            .is_some_and(|grid| !grid.as_raw().beats.is_empty())
            && origin.is_some();
        support.period_seconds = self
            .grid()
            .and_then(|grid| selected_period_seconds(grid.as_raw().bpm));
        let rate = f64::from(sample_rate.get());
        let tolerance_nanos = seconds_to_nanos(support.inlier_tolerance_seconds)
            .and_then(|nanos| u128::try_from(nanos).ok());
        let mut run: Vec<(u64, GridBeat)> = Vec::new();
        let mut measured_run: Vec<(u64, f64)> = Vec::new();
        let mut last_measured_frame: Option<u64> = None;
        let mut window_periods = Vec::new();
        let mut measured_observations: Vec<(u64, f64, Option<i64>)> = Vec::new();
        support.phase_seconds = support.period_seconds.and_then(|period| {
            selected_stretch_start(self, period)
                .and_then(|beat| selected_phase_seconds(beat, period))
        });
        for (&frame, confidence) in snapshot
            .artifact()
            .beats()
            .iter()
            .zip(snapshot.artifact().beat_confidence().iter())
        {
            let Some(end) = frame.checked_add(1) else {
                continue;
            };
            if confidence.is_none() || !measured(self, &(frame..end)) {
                finish_run(&mut support, &mut run);
                finish_measured_run(
                    &mut measured_run,
                    &mut window_periods,
                    support.drift_window_beats,
                    support.drift_step_beats,
                );
                last_measured_frame = None;
                continue;
            }
            support.observed_beats += 1;
            if has_grid_and_clock {
                support.inlier_beats.get_or_insert(0);
            }
            match &mut support.observed_bounds {
                Some(bounds) => {
                    bounds.start = bounds.start.min(frame);
                    bounds.end = bounds.end.max(end);
                }
                bounds @ None => *bounds = Some(frame..end),
            }
            let observed_at = origin
                .and_then(|origin| frame.checked_sub(origin))
                .and_then(|offset| offset.to_f64())
                .map(|offset| offset / rate);
            if let Some(observed_at) = observed_at {
                let nearest_ordinal = nearest(self, observed_at).map(|beat| beat.ordinal);
                let broken = last_measured_frame.is_some_and(|previous| {
                    previous >= frame
                        || !measured(self, &(previous..end))
                        || measured_run.last().is_some_and(|(_, previous_at)| {
                            !continues_measured_run(
                                *previous_at,
                                observed_at,
                                support.period_seconds,
                            )
                        })
                });
                let repeated = last_measured_frame.is_some()
                    && measured_observations
                        .last()
                        .is_some_and(|(_, _, previous)| {
                            repeats_lattice_beat(*previous, nearest_ordinal)
                        });
                if broken {
                    finish_measured_run(
                        &mut measured_run,
                        &mut window_periods,
                        support.drift_window_beats,
                        support.drift_step_beats,
                    );
                }
                if broken || !repeated {
                    measured_run.push((frame, observed_at));
                }
                last_measured_frame = Some(frame);
                measured_observations.push((frame, observed_at, nearest_ordinal));
            }
            let placed = origin
                .and_then(|origin| frame.checked_sub(origin))
                .zip(tolerance_nanos)
                .and_then(|(offset, tolerance_nanos)| {
                    placed_inlier(self, offset, sample_rate, tolerance_nanos)
                });
            let Some(beat) = placed else {
                finish_run(&mut support, &mut run);
                continue;
            };
            support.observe(self, &mut run, frame, beat);
        }
        finish_run(&mut support, &mut run);
        finish_measured_run(
            &mut measured_run,
            &mut window_periods,
            support.drift_window_beats,
            support.drift_step_beats,
        );
        support.coherence = support.inlier_beats.and_then(|inliers| {
            if support.observed_beats == 0 {
                return None;
            }
            Some(inliers.to_f64()? / support.observed_beats.to_f64()?)
        });
        support.measure_selected_lattice(self, &measured_observations, &window_periods);
        support
    }
}

impl<'analysis> GridSupport<'analysis> {
    /// The support of a publication before one observation is measured.
    fn unmeasured(analysis: &'analysis TrackAnalysis) -> Self {
        Self {
            fingerprint: analysis.fingerprint(),
            token: analysis.token(),
            source_sample_rate: analysis.source_sample_rate(),
            coherence: None,
            inlier_beats: None,
            observed_bounds: None,
            phase_drift_seconds: None,
            clean_spans: Vec::new(),
            inlier_tolerance_seconds: consts::STEADY_TOLERANCE_SECONDS,
            revision: analysis.revision(),
            drift_step_beats: consts::DRIFT_STEP_BEATS,
            drift_window_beats: consts::DRIFT_WINDOW_BEATS,
            observed_beats: 0,
            period_seconds: None,
            phase_seconds: None,
            max_residual_seconds: None,
            rms_residual_seconds: None,
            supported_bounds: None,
            median_window_drift_seconds: None,
            max_window_drift_seconds: None,
            steady_drift_tolerance_seconds: consts::STEADY_WINDOW_DRIFT_SECONDS,
            classification: GridSupportClass::Insufficient,
        }
    }
}

impl GridSupport<'_> {
    /// Measure residuals, window drift and the class of the selected lattice.
    fn measure_selected_lattice(
        &mut self,
        analysis: &TrackAnalysis,
        observations: &[(u64, f64, Option<i64>)],
        window_periods: &[f64],
    ) {
        if let (Some(period), Some(phase)) = (self.period_seconds, self.phase_seconds) {
            let mut max_residual: Option<f64> = None;
            let mut sum_sq = 0.0;
            let mut count = 0.0;
            for &(frame, observed_at, ordinal) in observations {
                let Some(ordinal) = ordinal else {
                    continue;
                };
                let Some(residual) = rounded_residual(observed_at, ordinal, phase, period) else {
                    continue;
                };
                if residual <= self.inlier_tolerance_seconds {
                    match &mut self.supported_bounds {
                        Some(bounds) => {
                            bounds.start = bounds.start.min(frame);
                            bounds.end = bounds.end.max(frame + 1);
                        }
                        bounds @ None => *bounds = Some(frame..frame + 1),
                    }
                }
                max_residual =
                    Some(max_residual.map_or(residual, |previous| previous.max(residual)));
                sum_sq += residual * residual;
                count += 1.0;
            }
            self.max_residual_seconds = max_residual;
            self.rms_residual_seconds =
                (count > 0.0 && sum_sq.is_finite()).then_some((sum_sq / count).sqrt());
        }
        if let Some(period) = self.period_seconds {
            self.max_window_drift_seconds =
                maximum_window_drift(window_periods.iter().copied(), period);
            let mut drifts: Vec<_> = window_periods
                .iter()
                .filter_map(|window| window_drift_seconds(*window, period))
                .collect();
            self.median_window_drift_seconds = median(&mut drifts);
        }
        self.classification = classify(
            self.period_seconds,
            self.max_window_drift_seconds,
            self.max_residual_seconds,
            follows_selected_lattice(analysis, self.period_seconds, self.phase_seconds),
        );
    }

    fn observe(
        &mut self,
        analysis: &TrackAnalysis,
        run: &mut Vec<(u64, GridBeat)>,
        frame: u64,
        beat: GridBeat,
    ) {
        if let Some(count) = &mut self.inlier_beats {
            *count += 1;
        }
        if let Some(&(previous, last)) = run.last()
            && (last.ordinal.checked_add(1) != Some(beat.ordinal)
                || previous >= frame
                || !measured(analysis, &(previous..frame + 1)))
        {
            finish_run(self, run);
        }
        run.push((frame, beat));
    }
}

fn measured(analysis: &TrackAnalysis, range: &Range<u64>) -> bool {
    analysis.extent().is_none_or(|extent| range.end <= extent)
        && analysis.coverage().covers(range)
        && analysis.beat().is_some_and(|beat| {
            !beat
                .unanalysed()
                .iter()
                .any(|gap| gap.start < range.end && range.start < gap.end)
        })
}

fn placed_inlier(
    analysis: &TrackAnalysis,
    frame_after_origin: u64,
    sample_rate: NonZeroU32,
    tolerance_nanos: u128,
) -> Option<GridBeat> {
    let at = frame_after_origin.to_f64()? / f64::from(sample_rate.get());
    let observed_nanos = frame_to_nanos(frame_after_origin, sample_rate)?;
    nearest(analysis, at).filter(|beat| {
        seconds_to_nanos(beat.at)
            .is_some_and(|beat_nanos| observed_nanos.abs_diff(beat_nanos) <= tolerance_nanos)
    })
}

fn frame_to_nanos(frame: u64, sample_rate: NonZeroU32) -> Option<i128> {
    let rate = u128::from(sample_rate.get());
    let nanos = u128::from(frame)
        .checked_mul(consts::NANOS_PER_SECOND_U128)?
        .checked_add(rate / 2)?
        / rate;
    i128::try_from(nanos).ok()
}

fn seconds_to_nanos(seconds: f64) -> Option<i128> {
    if !seconds.is_finite() {
        return None;
    }
    (seconds * consts::NANOS_PER_SECOND).round().to_i128()
}

fn nearest(analysis: &TrackAnalysis, at: f64) -> Option<GridBeat> {
    let beats = &analysis.grid()?.as_raw().beats;
    let is_measured = |beat: &GridBeat| is_measured_grid_beat(analysis, beat);
    let index = beats.partition_point(|beat| beat.at < at);
    let left = beats[..index].iter().rev().find(|beat| is_measured(beat));
    let right = beats[index..].iter().find(|beat| is_measured(beat));
    match (left, right) {
        (Some(left), Some(right)) => {
            if (left.at - at).abs() <= (right.at - at).abs() {
                Some(*left)
            } else {
                Some(*right)
            }
        }
        (Some(beat), None) | (None, Some(beat)) => Some(*beat),
        (None, None) => None,
    }
}

fn finish_run(support: &mut GridSupport<'_>, run: &mut Vec<(u64, GridBeat)>) {
    if let (Some(first), Some(last)) = (run.first(), run.last())
        && run.len() >= consts::MIN_CLEAN_SPAN_BEATS
    {
        support.clean_spans.push(first.0..last.0 + 1);
        for window in run
            .windows(support.drift_window_beats + 1)
            .step_by(support.drift_step_beats)
        {
            let start = window[0].1.at;
            let middle = window[support.drift_window_beats / 2].1.at;
            let end = window[support.drift_window_beats].1.at;
            let drift = ((end - middle) - (middle - start)).abs();
            support.phase_drift_seconds = Some(
                support
                    .phase_drift_seconds
                    .map_or(drift, |previous| previous.max(drift)),
            );
        }
    }
    run.clear();
}

fn finish_measured_run(
    run: &mut Vec<(u64, f64)>,
    window_periods: &mut Vec<f64>,
    window_beats: usize,
    step_beats: usize,
) {
    collect_window_periods(run, window_beats, step_beats, window_periods);
    run.clear();
}

fn is_measured_grid_beat(analysis: &TrackAnalysis, beat: &GridBeat) -> bool {
    !analysis
        .beat()
        .and_then(crate::artifact::BeatSnapshot::evidence)
        .is_some_and(|evidence| evidence.is_extrapolated(beat.ordinal))
}

/// Rounds one lattice residual to nanoseconds. A residual too large for that
/// scale stays as measured, so rounding cannot publish an infinite value.
fn rounded_residual(observed_at: f64, ordinal: i64, phase: f64, period: f64) -> Option<f64> {
    let residual = lattice_residual_seconds(observed_at, ordinal, phase, period)?;
    Some(if (residual * consts::NANOS_PER_SECOND).is_finite() {
        TempoLine::round_nanos(residual)
    } else {
        residual
    })
}

fn follows_selected_lattice(
    analysis: &TrackAnalysis,
    period: Option<f64>,
    phase: Option<f64>,
) -> bool {
    let Some((grid, (period, phase))) = analysis.grid().zip(period.zip(phase)) else {
        return false;
    };
    grid.as_raw()
        .beats
        .iter()
        .filter(|beat| is_measured_grid_beat(analysis, beat))
        .all(|beat| on_lattice(*beat, phase, period))
}

/// The first beat of the longest run of measured grid beats on one lattice of
/// `period`. The published tempo is the period of the longest stretch, so
/// that run is the stretch the phase comes from.
fn selected_stretch_start(analysis: &TrackAnalysis, period: f64) -> Option<GridBeat> {
    let mut measured = analysis
        .grid()?
        .as_raw()
        .beats
        .iter()
        .copied()
        .filter(|beat| is_measured_grid_beat(analysis, beat));
    let first = measured.next()?;
    let (mut start, mut length) = (first, 1_usize);
    let (mut best, mut best_length) = (start, length);
    for beat in measured {
        if selected_phase_seconds(start, period)
            .is_some_and(|phase| on_lattice(beat, phase, period))
        {
            length += 1;
        } else {
            start = beat;
            length = 1;
        }
        if length > best_length {
            best = start;
            best_length = length;
        }
    }
    Some(best)
}

/// A beat lies on a lattice when its residual stays within the nanosecond
/// rounding of both beat times.
fn on_lattice(beat: GridBeat, phase: f64, period: f64) -> bool {
    lattice_residual_seconds(beat.at, beat.ordinal, phase, period)
        .is_some_and(|residual| residual <= 1e-9 + 8.0 * f64::EPSILON * beat.at.abs())
}
