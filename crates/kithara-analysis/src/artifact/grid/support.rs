use std::{num::NonZeroU32, ops::Range};

use kithara_beat::GridBeat;
use kithara_signal::{AudioSpec, ChannelLayout, FrameCoverage};
use num_traits::ToPrimitive;

use crate::{AnalysisFingerprint, AnalysisToken, TrackAnalysis, consts};

/// Measurements derived from one immutable publication, never an admission policy.
/// Source positions are raw source frames; confidence and finality remain on the
/// publication. An absent metric means insufficient observations or geometry.
#[derive(Clone, Debug, PartialEq, fieldwork::Fieldwork)]
#[non_exhaustive]
#[fieldwork(get)]
pub struct GridSupport<'analysis> {
    /// Analyzer configuration and model tags, borrowed from the publication.
    #[field(get, copy)]
    fingerprint: &'analysis AnalysisFingerprint,
    /// Identity and provenance of the publication used for these measurements.
    #[field(get, copy)]
    token: &'analysis AnalysisToken,
    /// Denominator for all source-frame positions below.
    #[field(get, copy)]
    source_sample_rate: NonZeroU32,
    /// Inliers divided by observed beats; absent without geometry or observations.
    #[field(get, copy)]
    coherence: Option<f64>,
    /// Detected markers within `inlier_tolerance_seconds` of published geometry.
    #[field(get, copy)]
    inlier_beats: Option<usize>,
    /// Half-open hull of covered, detected markers, including outliers.
    /// The hull can contain holes; only `clean_spans` claims continuous support.
    observed_bounds: Option<Range<u64>>,
    /// Maximum absolute phase departure in seconds over 32 beat intervals,
    /// sampled every 16 intervals within each clean span. For fitted times t,
    /// departure is |t[32] - 2*t[16] + t[0]|: the second half's departure from
    /// continuation of the first half's tempo. No full window means `None`.
    #[field(get, copy)]
    phase_drift_seconds: Option<f64>,
    /// Half-open spans of consecutive observed inlier ordinals. Coverage holes,
    /// unanalysed ranges, missing beats and extrapolated markers break a span.
    clean_spans: Vec<Range<u64>>,
    /// Maximum absolute marker-to-grid displacement admitted as an inlier.
    #[field(get, copy)]
    inlier_tolerance_seconds: f64,
    /// Revision of the publication, independent of confidence and finality.
    #[field(get, copy)]
    revision: u64,
    /// Spacing between drift windows in beat intervals.
    #[field(get, copy)]
    drift_step_beats: usize,
    /// Width of each drift window in beat intervals.
    #[field(get, copy)]
    drift_window_beats: usize,
    /// Covered detected markers, independent of their confidence magnitude.
    #[field(get, copy)]
    observed_beats: usize,
}

impl TrackAnalysis {
    /// Measure covered observations against this publication's existing grid.
    /// No detector, refit, cache or scenario-specific threshold is run here.
    /// A grid-only publication has no observed support, even when final.
    #[must_use]
    pub fn grid_support(&self) -> GridSupport<'_> {
        let mut support = GridSupport {
            fingerprint: self.fingerprint(),
            token: self.token(),
            source_sample_rate: self.source_sample_rate(),
            coherence: None,
            inlier_beats: None,
            observed_bounds: None,
            phase_drift_seconds: None,
            clean_spans: Vec::new(),
            inlier_tolerance_seconds: consts::STEADY_TOLERANCE_SECONDS,
            revision: self.revision(),
            drift_step_beats: consts::DRIFT_STEP_BEATS,
            drift_window_beats: consts::DRIFT_WINDOW_BEATS,
            observed_beats: 0,
        };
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
        let tolerance_nanos = seconds_to_nanos(support.inlier_tolerance_seconds)
            .and_then(|nanos| u128::try_from(nanos).ok());
        let mut run: Vec<(u64, GridBeat)> = Vec::new();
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
        support.coherence = support.inlier_beats.and_then(|inliers| {
            if support.observed_beats == 0 {
                return None;
            }
            Some(inliers.to_f64()? / support.observed_beats.to_f64()?)
        });
        support
    }
}

impl GridSupport<'_> {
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
    let evidence = analysis
        .beat()
        .and_then(crate::artifact::BeatSnapshot::evidence);
    let is_measured =
        |beat: &GridBeat| !evidence.is_some_and(|evidence| evidence.is_extrapolated(beat.ordinal));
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

/// Every accepted marker has a representable exclusive end.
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
