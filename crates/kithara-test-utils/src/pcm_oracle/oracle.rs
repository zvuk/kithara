use num_traits::AsPrimitive as _;

use super::{
    ContinuityArtifact, ContinuityArtifactKind, ContinuityReport,
    envelope::{Envelope, Prediction},
};

mod consts {
    /// Linear RMS at -35 dBFS.
    pub(super) const ACTIVE_RMS: f64 = 0.017_782_794_100_389_23;
    pub(super) const CONTEXT_US: u32 = 30_000;
    pub(super) const DC_THRESHOLD: f64 = 0.125;
    pub(super) const DEFAULT_DC_WINDOW_MS: u8 = 10;
    pub(super) const DEFAULT_ENVELOPE_RATIO: f64 = 0.9;
    pub(super) const DEFAULT_STEP_FLOOR: f64 = 0.125;
    /// Compare each difference to its own RMS to admit continuous high frequencies.
    pub(super) const DIFFERENCE_RATIO: f64 = 3.0;
    pub(super) const FLANK_START: usize = MAX_CLICK_FRAMES + 1;
    pub(super) const MAX_CLICK_FRAMES: usize = 5;
    pub(super) const MICROS_PER_MS: u32 = 1_000;
    pub(super) const MICROS_PER_SECOND: u64 = 1_000_000;
    pub(super) const MS_PER_SECOND: f64 = 1_000.0;
    /// Pair residual weights sum to at most 16 in absolute value. Double this bound for rounding.
    pub(super) const RESIDUAL_BOUND: f64 = 32.0;
    pub(super) const SILENCE: f64 = 1e-7;
    pub(super) const STREAMING_GAP_US: u32 = 1_500;
}

/// Minimum duration of digital silence in active audio.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OracleProfile {
    /// At least 1 ms.
    StrictUnit,
    /// At least 1.5 ms.
    StreamingRealworld,
}

/// Start with an [`OracleProfile`] to use the standard bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct OracleConfig {
    /// Length of each flank for the envelope, prediction and DC mean, in milliseconds.
    pub dc_window_ms: u8,
    /// Minimum step as a fraction of the louder flank's RMS.
    pub envelope_ratio: f64,
    pub profile: OracleProfile,
    /// Absolute lower bound on the step in linear units.
    pub step_floor: f64,
}

impl From<OracleProfile> for OracleConfig {
    fn from(profile: OracleProfile) -> Self {
        Self {
            dc_window_ms: consts::DEFAULT_DC_WINDOW_MS,
            envelope_ratio: consts::DEFAULT_ENVELOPE_RATIO,
            profile,
            step_floor: consts::DEFAULT_STEP_FLOOR,
        }
    }
}

/// Offline continuity checks for interleaved PCM.
#[non_exhaustive]
pub struct ContinuityOracle {
    config: OracleConfig,
    context: usize,
    dc_window: usize,
    min_gap: usize,
    sample_rate: u32,
}

impl ContinuityOracle {
    /// Check each channel separately. Pass an [`OracleProfile`] or [`OracleConfig`].
    /// # Panics
    /// Rejects empty, partial or nonfinite PCM, zero rate or channels, and invalid bounds.
    #[track_caller]
    pub fn check<C: Into<OracleConfig>>(
        profile: C,
        samples: &[f32],
        channels: u16,
        sample_rate: u32,
    ) -> ContinuityReport {
        let channels = usize::from(channels);
        assert!(channels > 0 && sample_rate > 0, "invalid PCM format");
        assert!(!samples.is_empty(), "empty PCM capture");
        assert!(samples.len().is_multiple_of(channels), "partial PCM frame");
        if let Some(i) = samples.iter().position(|sample| !sample.is_finite()) {
            let (frame, channel) = (i / channels, i % channels);
            panic!("nonfinite PCM at frame {frame}, channel {channel}");
        }
        let oracle = Self::new(profile.into(), sample_rate);
        let mut artifacts = Vec::new();
        let mut pcm = Vec::with_capacity(samples.len() / channels);
        for channel in 0..channels {
            pcm.clear();
            let frames = samples.chunks_exact(channels);
            pcm.extend(frames.map(|frame| f64::from(frame[channel])));
            oracle.edges(&pcm, channel, &mut artifacts);
            oracle.dropouts(&pcm, channel, &mut artifacts);
        }
        artifacts.sort_by_key(|hit| (hit.frame, hit.channel));
        ContinuityReport { artifacts }
    }

    #[track_caller]
    fn new(config: OracleConfig, sample_rate: u32) -> Self {
        assert!(config.dc_window_ms > 0, "empty DC window");
        for bound in [config.envelope_ratio, config.step_floor] {
            assert!(bound.is_finite() && bound > 0.0, "invalid step bound");
        }
        let frames = |micros: u32| -> usize {
            let scaled = u64::from(sample_rate) * u64::from(micros);
            scaled.div_ceil(consts::MICROS_PER_SECOND).as_()
        };
        let min_gap = match config.profile {
            OracleProfile::StrictUnit => frames(consts::MICROS_PER_MS),
            OracleProfile::StreamingRealworld => frames(consts::STREAMING_GAP_US),
        };
        Self {
            config,
            context: frames(consts::CONTEXT_US),
            dc_window: frames(u32::from(config.dc_window_ms) * consts::MICROS_PER_MS),
            min_gap,
            sample_rate,
        }
    }

    fn duration_ms(&self, frames: usize) -> f64 {
        let count: f64 = frames.as_();
        count * consts::MS_PER_SECOND / f64::from(self.sample_rate)
    }

    /// Cover every lag after a large slope. Check the first DC pair even on smooth spans.
    fn edges(&self, pcm: &[f64], channel: usize, artifacts: &mut Vec<ContinuityArtifact>) {
        let floor = self.config.step_floor;
        let limit = floor.min(consts::DC_THRESHOLD) / consts::RESIDUAL_BOUND;
        let window = self.dc_window;
        let mut changed = 0;
        let candidates = (1..pcm.len()).filter(|&i| {
            if (pcm[i] - pcm[i - 1]).abs() > limit {
                changed = i;
            }
            i - changed <= window + consts::FLANK_START
                || (pcm[i] - pcm[i - window]).abs() > consts::DC_THRESHOLD
        });
        let flank = |i: usize| {
            let start = (i + consts::FLANK_START).min(pcm.len());
            start..(start + window).min(pcm.len())
        };
        let (mut before, mut after) = (Envelope::default(), Envelope::default());
        let mut last_click = None;
        let mut cursor = 0;
        for frame in candidates {
            for end in cursor..frame {
                before.slide(pcm, end.saturating_sub(window)..end);
                after.slide(pcm, flank(end + 1));
            }
            cursor = frame;
            let delta = pcm[frame] - pcm[frame - 1];
            let first = delta.abs();
            let second = pcm[..frame]
                .last_chunk::<2>()
                .map_or(0.0, |[a, b]| (delta - (b - a)).abs());
            let (past, future) = before.predict(&after, pcm, frame);
            let forward = delta - past.slope(differences(pcm, frame, false));
            let noise = consts::DIFFERENCE_RATIO * past.noise.max(future.noise);
            let short_edge = forward.abs() > consts::DC_THRESHOLD.max(noise);
            artifacts.extend(self.dc_jump(pcm, channel, frame, delta, short_edge));
            let head = !before.has_trend_window() && after.has_trend_window();
            if !head && first.max(second).max(forward.abs()) <= floor {
                continue;
            }
            let [rms_before, slope_before, curvature_before] = before.rms();
            let [rms_after, slope_after, curvature_after] = after.rms();
            let level = rms_before.max(rms_after);
            let slope = consts::DIFFERENCE_RATIO * slope_before.max(slope_after);
            let curvature = consts::DIFFERENCE_RATIO * curvature_before.max(curvature_after);
            let bound = floor.max(level * self.config.envelope_ratio);
            let pulse = if head {
                head_residual(&pcm[frame..], &future, &pcm[flank(frame)], rms_after)
            } else if forward.abs() <= bound.max(noise) {
                0.0
            } else if !after.has_trend_window() && past.can_extrapolate(rms_before) {
                forward.abs()
            } else {
                pulse_height(pcm, frame, forward, &future)
            };
            let steep = first > bound.max(slope) || pulse > bound.max(noise);
            if steep || second > bound.max(curvature) {
                if last_click != Some(frame - 1) {
                    let centered = pcm
                        .get(frame + 1)
                        .map_or(0.0, |next| (next - pcm[frame] - delta).abs());
                    let at_step = steep || centered > second;
                    artifacts.push(ContinuityArtifact {
                        channel,
                        duration_ms: self.duration_ms(1),
                        frame: frame - usize::from(!at_step),
                        kind: ContinuityArtifactKind::StepClick,
                        magnitude: first.max(second).max(centered).max(pulse),
                        rms_after,
                        rms_before,
                    });
                }
                last_click = Some(frame);
            }
        }
    }

    fn dc_jump(
        &self,
        pcm: &[f64],
        channel: usize,
        frame: usize,
        delta: f64,
        short_edge: bool,
    ) -> Option<ContinuityArtifact> {
        let before = pcm.get(frame.checked_sub(self.dc_window)?..frame)?;
        let after = pcm.get(frame..frame + self.dc_window)?;
        if !short_edge {
            let last = self.dc_window - 1;
            let offset = common_shift(after[0] - before[0], after[last] - before[last]);
            if offset.abs() <= consts::DC_THRESHOLD {
                return None;
            }
        }
        let aligned = same_phase(before, after);
        if !short_edge && !aligned {
            return None;
        }
        let (mut past, mut future) = (Envelope::default(), Envelope::default());
        past.slide(pcm, frame - self.dc_window..frame);
        future.slide(pcm, frame..frame + self.dc_window);
        let (past, future) = past.predict(&future, pcm, frame);
        let span = &pcm[frame - self.dc_window..frame + self.dc_window];
        let left = differences(span, self.dc_window, false);
        let right = differences(span, self.dc_window, true);
        let edge = common_shift(delta - past.slope(&left), delta - future.slope(&right));
        if edge.abs() <= consts::DC_THRESHOLD {
            return None;
        }
        let difference = after.iter().sum::<f64>() - before.iter().sum::<f64>();
        let count: f64 = self.dc_window.as_();
        let shift = if aligned {
            difference / count
        } else {
            common_shift(
                difference - past.ac_sum(left, self.dc_window),
                difference - future.ac_sum(right, self.dc_window),
            ) / count
        };
        if shift.abs() <= consts::DC_THRESHOLD || shift.signum() != edge.signum() {
            return None;
        }
        Some(ContinuityArtifact {
            channel,
            duration_ms: self.duration_ms(1),
            frame,
            kind: ContinuityArtifactKind::DcJump,
            magnitude: shift.abs(),
            rms_after: rms(after),
            rms_before: rms(before),
        })
    }

    fn dropouts(&self, pcm: &[f64], channel: usize, artifacts: &mut Vec<ContinuityArtifact>) {
        let mut frame = 0;
        while frame < pcm.len() {
            if pcm[frame].abs() >= consts::SILENCE {
                frame += 1;
                continue;
            }
            let start = frame;
            let mut peak = 0.0_f64;
            while frame < pcm.len() && pcm[frame].abs() < consts::SILENCE {
                peak = peak.max(pcm[frame].abs());
                frame += 1;
            }
            let length = frame - start;
            if length < self.min_gap || start < self.context || pcm.len() - frame < self.context {
                continue;
            }
            let rms_before = rms(&pcm[start - self.context..start]);
            let rms_after = rms(&pcm[frame..frame + self.context]);
            if rms_before > consts::ACTIVE_RMS && rms_after > consts::ACTIVE_RMS {
                artifacts.push(ContinuityArtifact {
                    channel,
                    duration_ms: self.duration_ms(length),
                    frame: start,
                    kind: ContinuityArtifactKind::DigitalDropout,
                    magnitude: peak,
                    rms_after,
                    rms_before,
                });
            }
        }
    }
}

/// Aligned flanks cancel the AC signal in the measured means. A short pulse can affect one flank.
fn same_phase(before: &[f64], after: &[f64]) -> bool {
    let middle = before.len() / 2;
    if middle <= consts::MAX_CLICK_FRAMES {
        return false;
    }
    let offset = after[middle] - before[middle];
    let pairs = before.iter().zip(after);
    let mut errors = pairs.filter(|&(a, b)| (b - a - offset).abs() > 2.0 * f64::from(f32::EPSILON));
    errors.nth(consts::MAX_CLICK_FRAMES).is_none()
}

/// Use the opposite cycle at a capture edge. Two exact cycles meet at their wrap.
fn differences(pcm: &[f64], frame: usize, future: bool) -> impl Fn(usize) -> f64 + '_ {
    let (left, right) = pcm.split_at(frame);
    move |lag| {
        if future && lag < right.len() {
            right[lag] - right[lag - 1]
        } else if lag < left.len() {
            left[left.len() - lag] - left[left.len() - lag - 1]
        } else {
            let cycle = if future { right } else { left };
            cycle[0] - cycle[lag - 1]
        }
    }
}

/// The tone fit excludes the first flank slope. Start at its second sample.
fn head_residual(pcm: &[f64], future: &Prediction, flank: &[f64], rms: f64) -> f64 {
    if !future.fits_head(flank, rms) {
        return 0.0;
    }
    let mut slopes = [0.0; consts::FLANK_START + 1];
    let mut predicted = pcm[slopes.len()];
    for i in (0..slopes.len()).rev() {
        slopes[i] = future.slope(|lag| {
            let j = i + lag;
            slopes.get(j).map_or_else(|| pcm[j + 1] - pcm[j], |s| *s)
        });
        predicted -= slopes[i];
    }
    (pcm[0] - predicted).abs()
}

fn pulse_height(pcm: &[f64], frame: usize, forward: f64, future: &Prediction) -> f64 {
    (frame + 1..=(frame + consts::MAX_CLICK_FRAMES).min(pcm.len() - 1))
        .map(|end| {
            let expected = future.slope(differences(pcm, end, true));
            common_shift(forward, pcm[end - 1] - pcm[end] + expected).abs()
        })
        .fold(0.0, f64::max)
}

/// Keep only the signed shift that both flanks support.
fn common_shift(left: f64, right: f64) -> f64 {
    if left.signum() == right.signum() {
        left.abs().min(right.abs()).copysign(left)
    } else {
        0.0
    }
}

fn rms(pcm: &[f64]) -> f64 {
    let count: f64 = pcm.len().as_();
    (pcm.iter().map(|sample| sample * sample).sum::<f64>() / count).sqrt()
}
