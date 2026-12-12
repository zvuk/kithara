//! Sine phase-continuity oracle: fits the phase of a known tone window by
//! window and reports sample drops, repeats and seam drift.

use std::f64::consts::{PI, TAU};

use kithara::{
    audio::{AudioControl, AudioRead, ReadOutcome},
    events::EventBus,
    platform::{
        thread::paced_backoff,
        time::{Duration, sleep},
    },
    signal::SourceSpan,
    stream::{Stream, StreamType},
};
use kithara_test_utils::Xorshift64;
use num_traits::ToPrimitive;
use tracing::{info, warn};

use crate::{bufpool_ext::TestPools, mock::LaneAudio};

pub const SAMPLE_RATE: u32 = 44_100;
pub const CHANNELS: u16 = 2;
pub const FREQ_HZ: f64 = 440.0;
pub const TOLERANCE_SAMPLES: f64 = 0.5;
/// Minimum fitted amplitude for a scan window to carry a meaningful phase.
/// The test sine is full-scale (amp ≈ 1.0, ≥ 0.5 even through lossy AAC);
/// a window over codec priming/leading silence fits amp ≈ 1e-4, where the
/// phase is pure fit noise. Anchoring continuity on such a window compares
/// real signal against noise and false-positives at random — so windows
/// below this floor are skipped entirely (no anchor, no comparison).
pub const MIN_SIGNAL_AMP: f64 = 0.1;
/// Phase fit window. Needs ≥ one full period of the test sine
/// (≈100 samples @ 440 Hz / 44.1 kHz) so DFT correlation leakage
/// (`Σ cos(2δk+φ)` term) cancels to <1e-3 sample of bias. 128 samples
/// = 2.9 ms post-seek read budget — well within decoder warm-up.
pub const READ_FRAMES_AFTER_SEEK: usize = 128;
pub const READ_PENDING_RETRIES: usize = 4096;

/// Retry budget for the post-seek segment readiness, in `READ_PENDING_POLL` steps.
pub use crate::mock::PRELOAD_READY_RETRIES;
/// Cadence between re-reads of a pending outcome, shared by both read twins
/// and by the preload wait. One millisecond keeps `READ_PENDING_RETRIES`
/// worth of retries (≈4 s) well inside every scan budget.
pub use crate::mock::READ_PENDING_POLL;

pub const E2E_SCAN_INTERVAL_FRAMES: u64 = SAMPLE_RATE as u64 / 8;
/// A complete AAC-LC output frame separates codec modulation from clock displacement.
const E2E_PHASE_WINDOW_FRAMES: usize = 1_024;
pub const SAFETY_END_MARGIN_FRAMES: u64 = 4096;

#[derive(Debug, Clone, Copy)]
pub struct SinePhaseSpec {
    pub freq_hz: f64,
    pub sample_rate: u32,
    pub channels: u16,
}

impl SinePhaseSpec {
    pub const fn default_440() -> Self {
        Self {
            freq_hz: FREQ_HZ,
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
        }
    }

    pub fn delta_rad_per_sample(&self) -> f64 {
        TAU * self.freq_hz / f64::from(self.sample_rate)
    }
}

#[derive(Debug, Clone, Copy, derive_more::Display)]
#[display(
    "phase drift at frame {at_frame}: expected={expected_rad:.4}rad measured={measured_rad:.4}rad jump={jump_samples:.3} samples (amp={amplitude:.3})"
)]
pub struct PhaseDrift {
    pub at_frame: u64,
    pub expected_rad: f64,
    pub measured_rad: f64,
    pub jump_samples: f64,
    pub amplitude: f64,
}

pub fn wrap_pi(x: f64) -> f64 {
    let mut v = x % TAU;
    if v > PI {
        v -= TAU;
    } else if v < -PI {
        v += TAU;
    }
    v
}

/// Estimate sine phase + amplitude via least-squares fit of model
/// `s[k] = a · sin(δk) + b · cos(δk)` over the window. Returns
/// `(phase_at_first_sample_rad, amplitude)` where the signal is
/// reconstructed as `s[k] = A · sin(δk + φ)`, A = √(a²+b²), φ = atan2(b, a).
///
/// LS via the closed-form 2×2 normal equations:
///
/// ```text
///   [Σsin²  Σsincos] [a]   [Σs·sin]
///   [Σsincos Σcos² ] [b] = [Σs·cos]
/// ```
///
/// Unlike single-bin DFT correlation (which assumes `Σsin² ≈ N/2`),
/// the explicit matrix inverse cancels leakage even when the window
/// covers a non-integer number of periods (e.g. N=128, freq=440Hz,
/// sr=44.1k → 1.28 periods). Bias for a clean sine is < 1e-9 samples
/// at f64 precision. Robust to ~5–10% amplitude quantization noise
/// (lossy AAC/MP3).
pub fn measure_phase_rad_window(mono: &[f64], delta_rad: f64) -> (f64, f64) {
    assert!(mono.len() >= 2, "phase window needs ≥2 samples");
    let mut ss = 0.0_f64;
    let mut cc = 0.0_f64;
    let mut sc = 0.0_f64;
    let mut ps = 0.0_f64;
    let mut pc = 0.0_f64;
    for (k, &s) in mono.iter().enumerate() {
        let angle = delta_rad * k as f64;
        let sin_k = angle.sin();
        let cos_k = angle.cos();
        ss = sin_k.mul_add(sin_k, ss);
        cc = cos_k.mul_add(cos_k, cc);
        sc = sin_k.mul_add(cos_k, sc);
        ps = s.mul_add(sin_k, ps);
        pc = s.mul_add(cos_k, pc);
    }
    let det = sc.mul_add(-sc, ss * cc);
    let a = sc.mul_add(-pc, cc * ps) / det;
    let b = ss.mul_add(pc, -sc * ps) / det;
    let phase = b.atan2(a);
    let amp = a.hypot(b);
    (phase, amp)
}

/// Pull one block, retrying while the decoder has nothing yet.
///
/// The guard is what makes `READ_PENDING_RETRIES` a statement about the
/// pipeline rather than about the machine. `paced_backoff` under flash is a
/// deadline-less yield that re-polls in lockstep with the producer's clock
/// advances, so a retry is spent only when the decode worker genuinely had
/// nothing to hand over. Unannotated it is a real 1 ms sleep — the test macro
/// rewrites time calls in the test body, not in the helpers it calls — and the
/// retry budget then measures how fast the host is, which is why a loaded
/// machine reports a starved decoder. The sibling `consumer_pace` below already
/// carries the same guard.
#[kithara::flash(true)]
fn read_block<T>(
    audio: &mut LaneAudio<Stream<T>, TestPools>,
    buf: &mut [f32],
    label: &str,
) -> Option<(usize, SourceSpan)>
where
    T: StreamType<Events = EventBus>,
{
    let mut retries = 0usize;
    loop {
        match audio.read(buf) {
            Ok(ReadOutcome::Frames {
                count, source_span, ..
            }) => {
                return Some((
                    count.get(),
                    source_span.expect("phase read has source geometry"),
                ));
            }
            Ok(ReadOutcome::Pending { .. }) => {
                retries += 1;
                assert!(
                    retries < READ_PENDING_RETRIES,
                    "{label}: pending exceeded {READ_PENDING_RETRIES} retries (decoder starved)",
                );
                paced_backoff(READ_PENDING_POLL);
            }
            Ok(ReadOutcome::Eof { .. }) => return None,
            Err(e) => panic!("{label}: read error: {e}"),
        }
    }
}

/// Async twin of [`read_block`]; same reason for the guard, and
/// the same budget.
///
/// The retry re-reads instead of awaiting `AudioEvent::OutputAvailable`.
/// That event is armed per ring push but published only when the scheduler
/// shell flushes the producer pass, coalesced to at most one per pass, so the
/// number of events published is no upper bound on the number of pending reads
/// a consumer observes. Spending one event per pending read therefore drains
/// the subscription and then blocks for good, which the scan budget can only
/// report as a timeout with no site attached.
#[kithara::flash(true)]
pub async fn read_block_async<A: AudioRead>(
    audio: &mut A,
    buf: &mut [f32],
    label: &str,
) -> Option<(usize, SourceSpan)> {
    let mut retries = 0usize;
    loop {
        match audio.read(buf) {
            Ok(ReadOutcome::Frames {
                count, source_span, ..
            }) => {
                return Some((
                    count.get(),
                    source_span.expect("phase read has source geometry"),
                ));
            }
            Ok(ReadOutcome::Pending { reason, .. }) => {
                retries += 1;
                assert!(
                    retries < READ_PENDING_RETRIES,
                    "{label}: pending ({reason:?}) exceeded {READ_PENDING_RETRIES} retries \
                     (decoder starved)",
                );
                sleep(READ_PENDING_POLL).await;
            }
            Ok(ReadOutcome::Eof { .. }) => return None,
            Err(e) => panic!("{label}: read error: {e}"),
        }
    }
}

/// Verify exact source-clock continuity for one phase-scan window.
pub fn check_source_continuity(
    previous: &mut Option<SourceSpan>,
    span: SourceSpan,
    frames: u64,
    sine: SinePhaseSpec,
    label: &str,
) -> f64 {
    assert_eq!(
        span.output_frames(),
        frames,
        "{label}: PCM and geometry differ",
    );
    assert_eq!(
        span.sample_rate().get(),
        sine.sample_rate,
        "{label}: source rate changed",
    );
    assert!(
        span.is_affine(),
        "{label}: phase scan requires an affine source clock"
    );
    let (start, denominator) = span.source_ratio_at(0).expect("source start");
    let (end, end_denominator) = span.source_ratio_at(frames).expect("source end");
    let expected_end = start
        .checked_add(
            u128::from(frames)
                .checked_mul(denominator.get())
                .expect("source advance"),
        )
        .expect("source endpoint");
    assert_eq!(
        end.checked_mul(denominator.get())
            .expect("source endpoint ratio"),
        expected_end
            .checked_mul(end_denominator.get())
            .expect("unity endpoint ratio"),
        "{label}: source clock does not advance one frame per PCM frame",
    );
    if let Some(prior) = *previous {
        let (prior_end, prior_denominator) = prior
            .source_ratio_at(prior.output_frames())
            .expect("previous source end");
        assert_eq!(
            prior_end
                .checked_mul(denominator.get())
                .expect("previous source endpoint ratio"),
            start
                .checked_mul(prior_denominator.get())
                .expect("next source endpoint ratio"),
            "{label}: source clock is discontinuous: {prior:?} -> {span:?}",
        );
    }
    *previous = Some(span);
    span.seconds_at(0).expect("exact source time")
}

#[kithara::flash(true)]
async fn consumer_pace(duration: Duration) {
    sleep(duration).await;
}

/// Sample displacement between two fitted windows on the same content clock.
pub fn phase_jump_samples(before: (f64, f64), after: (f64, f64), sine: SinePhaseSpec) -> f64 {
    let expected = wrap_pi((TAU * sine.freq_hz).mul_add(after.0 - before.0, before.1));
    wrap_pi(after.1 - expected) / sine.delta_rad_per_sample()
}

/// Check phase continuity vs the **previous** scan, not a fixed anchor.
///
/// "Continuity" = no sudden glitch (sample drop, fragment skip, decoder
/// restart). A lossy codec (AAC/MP3) has a small sub-sample MDCT phase
/// wobble (~±0.1 sample per scan window) that drifts as a random walk
/// vs the original signal — measuring against a fixed anchor would
/// false-positive on that wobble. Measuring against the **last** scan
/// captures only the inter-scan glitch, which is what we audibly care
/// about. The last scan slides forward after every check.
pub fn check_against_previous(
    last: &mut Option<(f64, f64)>,
    source_seconds: f64,
    buf: &[f32],
    chan: usize,
    sine: SinePhaseSpec,
    label: &str,
) -> Option<PhaseDrift> {
    let consumed = (source_seconds * f64::from(sine.sample_rate))
        .round()
        .to_u64()
        .expect("phase diagnostic frame");
    let frames_in_buf = buf.len() / chan;
    if frames_in_buf < 2 {
        return None;
    }
    // The source is mono: both channels carry the same sine
    // (`kithara_test_fixtures::signal`), so the timeline this asserts on is the
    // channel mean.
    // Reading one channel measures the decoder's stereo synthesis as well:
    // HE-AAC v2 reconstructs L and R from a mono core plus quantised spatial
    // parameters, and that reconstruction error is antisymmetric between the
    // channels — it cancels in the mean and shows up in either channel alone.
    let mono: Vec<f64> = (0..frames_in_buf)
        .map(|f| {
            let frame = &buf[f * chan..f * chan + chan];
            let sum: f64 = frame.iter().map(|s| f64::from(*s)).sum();
            sum / chan.to_f64().unwrap_or(1.0)
        })
        .collect();
    let delta = sine.delta_rad_per_sample();
    let (measured, amp) = measure_phase_rad_window(&mono, delta);
    if amp < MIN_SIGNAL_AMP {
        info!(consumed, amp, "{label} skipped (no signal)");
        return None;
    }
    let result = match *last {
        None => {
            info!(consumed, measured, amp, "{label} first scan");
            None
        }
        Some((prev_seconds, prev_phase)) => {
            let expected =
                wrap_pi((TAU * sine.freq_hz).mul_add(source_seconds - prev_seconds, prev_phase));
            let jump_samples =
                phase_jump_samples((prev_seconds, prev_phase), (source_seconds, measured), sine);
            if jump_samples.abs() > TOLERANCE_SAMPLES {
                let drift = PhaseDrift {
                    at_frame: consumed,
                    expected_rad: expected,
                    measured_rad: measured,
                    jump_samples,
                    amplitude: amp,
                };
                warn!(consumed, %drift, "{label} drift");
                Some(drift)
            } else {
                info!(consumed, jump_samples, amp, "{label} aligned");
                None
            }
        }
    };
    *last = Some((source_seconds, measured));
    result
}

pub fn e2e_phase_scan<T>(
    audio: &mut LaneAudio<Stream<T>, TestPools>,
    sine: SinePhaseSpec,
    total_frames_truth: u64,
) -> Vec<PhaseDrift>
where
    T: StreamType<Events = EventBus>,
{
    audio
        .seek(Duration::from_secs_f64(0.0))
        .expect("rewind for e2e");
    let chan = sine.channels as usize;
    let total_frames = total_frames_truth.saturating_sub(SAFETY_END_MARGIN_FRAMES);
    let want_samples = E2E_PHASE_WINDOW_FRAMES * chan;
    let mut buf = vec![0.0_f32; want_samples];
    let mut consumed: u64 = 0;
    let mut next_scan_at: u64 = E2E_SCAN_INTERVAL_FRAMES;
    let mut previous = None;
    let mut anchor: Option<(f64, f64)> = None;
    let mut drifts: Vec<PhaseDrift> = Vec::new();

    while consumed < total_frames {
        let Some((n, span)) = read_block(audio, &mut buf, &format!("e2e@frame{consumed}")) else {
            break;
        };
        let frames_this_read = (n / chan) as u64;
        let source_seconds =
            check_source_continuity(&mut previous, span, frames_this_read, sine, "e2e phase");
        if consumed >= next_scan_at
            && let Some(drift) = check_against_previous(
                &mut anchor,
                source_seconds,
                &buf[..n],
                chan,
                sine,
                "e2e phase",
            )
        {
            drifts.push(drift);
        }
        if consumed >= next_scan_at {
            next_scan_at = next_scan_at.saturating_add(E2E_SCAN_INTERVAL_FRAMES);
        }
        consumed += frames_this_read;
    }
    drifts
}

pub fn seek_phase_scan<T, F>(
    audio: &mut LaneAudio<Stream<T>, TestPools>,
    sine: SinePhaseSpec,
    total_secs: f64,
    seek_count: usize,
    rng_seed: u64,
    mut on_seek: F,
) -> Vec<PhaseDrift>
where
    T: StreamType<Events = EventBus>,
    F: FnMut(usize),
{
    let chan = sine.channels as usize;
    let max_seek_secs = total_secs - 1.0;
    let want_samples = READ_FRAMES_AFTER_SEEK * chan;
    let mut buf = vec![0.0_f32; want_samples];
    let mut rng = Xorshift64::new(rng_seed);
    let mut anchor: Option<(f64, f64)> = None;
    let mut drifts: Vec<PhaseDrift> = Vec::new();

    for i in 0..seek_count {
        let pos_secs = rng.range_f64(0.5, max_seek_secs);
        let requested = Duration::from_secs_f64(pos_secs);
        audio
            .seek(requested)
            .unwrap_or_else(|e| panic!("seek #{i} to {pos_secs:.3}s failed: {e}"));
        on_seek(i);
        let label = format!("seek#{i}@{pos_secs:.3}s");
        let (n, span) = read_block(audio, &mut buf, &label)
            .unwrap_or_else(|| panic!("{label}: unexpected EOF immediately after seek"));
        assert_eq!(
            span.position_at(0),
            Some(requested),
            "{label}: wrong seek entry"
        );
        let source_seconds =
            check_source_continuity(&mut None, span, (n / chan) as u64, sine, &label);
        if let Some(drift) =
            check_against_previous(&mut anchor, source_seconds, &buf[..n], chan, sine, &label)
        {
            drifts.push(drift);
        }
    }
    drifts
}

/// Scripted scan: walk an ordered `[(payload, seek_fraction)]` scenario.
///
/// Each step seeks to `seek_fraction` of the stream (0.0..=1.0), invokes
/// `switch(payload)` (the HLS caller uses it to flip `AbrMode`, switching
/// variant only when it actually differs), then reads + phase-scans
/// **continuously** until the next step's seek point (or end of stream for
/// the final step).
///
/// A single shared anchor tracks the absolute sine phase across the whole
/// scenario, so a dropped or duplicated fragment — at a seek boundary, at a
/// variant switch, OR during sustained playback between steps — breaks
/// continuity and is reported. A forward gap between steps is scanned through
/// (catches the "periodically swallowed fragment" glitch); a backward gap
/// degenerates to a single post-seek window (catches the seek glitch).
pub async fn scripted_phase_scan<T, S, F>(
    audio: &mut LaneAudio<Stream<T>, TestPools>,
    sine: SinePhaseSpec,
    total_frames_truth: u64,
    scenario: &[(S, f64)],
    pace: Option<Duration>,
    mut switch: F,
) -> Vec<PhaseDrift>
where
    T: StreamType<Events = EventBus>,
    F: FnMut(&S),
{
    assert!(
        !scenario.is_empty(),
        "scripted scenario must contain at least one step",
    );
    let chan = sine.channels as usize;
    let scan_end = total_frames_truth.saturating_sub(SAFETY_END_MARGIN_FRAMES);
    let max_seek_frame = total_frames_truth.saturating_sub(u64::from(SAMPLE_RATE));
    let frame_at = |frac: f64| {
        num_traits::cast::<f64, u64>(frac.clamp(0.0, 1.0) * total_frames_truth as f64)
            .unwrap_or(u64::MAX)
            .min(max_seek_frame)
    };

    let want_samples = E2E_PHASE_WINDOW_FRAMES * chan;
    let mut buf = vec![0.0_f32; want_samples];
    let mut anchor: Option<(f64, f64)> = None;
    let mut drifts: Vec<PhaseDrift> = Vec::new();

    for (i, (payload, at_frac)) in scenario.iter().enumerate() {
        let seek_frame = frame_at(*at_frac);
        let seek_secs = seek_frame as f64 / f64::from(SAMPLE_RATE);
        let requested = Duration::from_secs_f64(seek_secs);
        audio
            .seek(requested)
            .unwrap_or_else(|e| panic!("step #{i} seek to {seek_secs:.3}s failed: {e}"));
        switch(payload);
        wait_for_preload(audio, &format!("step #{i}")).await;

        let stop_frame = scenario
            .get(i + 1)
            .map_or(scan_end, |(_, next_frac)| frame_at(*next_frac));

        let label = format!("step#{i}@{seek_secs:.3}s");
        let mut consumed = seek_frame;
        let mut next_scan_at = seek_frame;
        let mut previous = None;
        loop {
            let read_samples = if previous.is_none() {
                READ_FRAMES_AFTER_SEEK * chan
            } else {
                want_samples
            };
            let Some((n, span)) = read_block_async(audio, &mut buf[..read_samples], &label).await
            else {
                break;
            };
            if let Some(p) = pace {
                consumer_pace(p).await;
            }
            let frames_this_read = (n / chan) as u64;
            if previous.is_none() && !requested.is_zero() {
                assert_eq!(
                    span.position_at(0),
                    Some(requested),
                    "{label}: wrong seek entry"
                );
            }
            let source_seconds =
                check_source_continuity(&mut previous, span, frames_this_read, sine, &label);
            if consumed >= next_scan_at {
                if let Some(drift) = check_against_previous(
                    &mut anchor,
                    source_seconds,
                    &buf[..n],
                    chan,
                    sine,
                    &label,
                ) {
                    drifts.push(drift);
                }
                next_scan_at = next_scan_at.saturating_add(E2E_SCAN_INTERVAL_FRAMES);
            }
            consumed += frames_this_read;
            if consumed >= stop_frame {
                break;
            }
        }
    }
    drifts
}

pub use crate::mock::wait_for_preload;

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU128};

    use kithara_test_fixtures::integration_fixtures::{
        phase_noise, phase_sine_anchor, phase_sine_dropped, phase_sine_jitter, phase_sine_measured,
    };

    use super::*;

    #[kithara::test]
    #[case::steady(E2E_PHASE_WINDOW_FRAMES)]
    #[case::after_seek(READ_FRAMES_AFTER_SEEK)]
    fn e2e_window_detects_a_one_sample_drop(#[case] first_frames: usize) {
        let spec = SinePhaseSpec::default_440();
        let window = |start: usize, frames: usize| {
            (start..start + frames)
                .flat_map(|frame| {
                    let sample = (spec.delta_rad_per_sample() * frame as f64).sin() as f32;
                    std::iter::repeat_n(sample, usize::from(spec.channels))
                })
                .collect::<Vec<_>>()
        };
        let mut previous = None;
        assert!(
            check_against_previous(
                &mut previous,
                1_000.0 / f64::from(spec.sample_rate),
                &window(1_000, first_frames),
                usize::from(spec.channels),
                spec,
                "before drop"
            )
            .is_none()
        );
        let drift = check_against_previous(
            &mut previous,
            2_000.0 / f64::from(spec.sample_rate),
            &window(2_001, E2E_PHASE_WINDOW_FRAMES),
            usize::from(spec.channels),
            spec,
            "after drop",
        )
        .expect("one missing PCM sample is detected");
        assert!((drift.jump_samples - 1.0).abs() < 1e-3);
    }

    #[kithara::test]
    fn measure_matches_predicted_for_clean_sine(phase_sine_measured: Vec<f32>) {
        let spec = SinePhaseSpec::default_440();
        let pcm = phase_sine_measured;
        let chan = spec.channels as usize;
        let mono: Vec<f64> = (0..pcm.len() / chan)
            .map(|f| f64::from(pcm[f * chan]))
            .collect();
        let delta = spec.delta_rad_per_sample();
        let (measured, amp) = measure_phase_rad_window(&mono, delta);
        let predicted = wrap_pi(delta * 12_345.0);
        let diff_samples = wrap_pi(measured - predicted) / delta;
        assert!(diff_samples.abs() < 1e-3, "diff {diff_samples}");
        assert!((amp - 0.8).abs() < 0.01, "amp {amp}");
    }

    /// Verifies LS fit error matches theory `σ_s` ≈ √(`2/N)·(σ_n/A)/δ`
    /// for additive white Gaussian noise. If this passes, the LS fit is
    /// correct; any larger error from real AAC must come from non-white
    /// noise structure, not a bug in the estimator.
    #[kithara::test]
    fn measure_error_matches_theory_for_white_noise(phase_noise: Vec<f64>) {
        let spec = SinePhaseSpec::default_440();
        let delta = spec.delta_rad_per_sample();
        let sigma_n = 0.05_f64;
        let amplitude = 1.0_f64;
        let n = READ_FRAMES_AFTER_SEEK;
        let theory_sigma_samples = (2.0_f64 / n as f64).sqrt() * (sigma_n / amplitude) / delta;
        let trials = 400;
        let mut sum_sq = 0.0_f64;
        for trial in 0..trials {
            let start = 1000 + trial as u64 * 137;
            let offset = usize::try_from(trial).expect("trial fits usize") * n;
            let mono = &phase_noise[offset..offset + n];
            let (measured, _amp) = measure_phase_rad_window(mono, delta);
            let predicted = wrap_pi(delta * start as f64);
            let diff_samples = wrap_pi(measured - predicted) / delta;
            sum_sq += diff_samples * diff_samples;
        }
        let observed_rms = (sum_sq / f64::from(trials)).sqrt();
        let ratio = observed_rms / theory_sigma_samples;
        assert!(
            (0.85..1.15).contains(&ratio),
            "LS fit precision off vs theory: theory σ={theory_sigma_samples:.4} obs RMS={observed_rms:.4} ratio={ratio:.2}",
        );
    }

    #[kithara::test]
    fn window_robust_to_amplitude_noise(phase_sine_jitter: Vec<f32>) {
        let spec = SinePhaseSpec::default_440();
        let chan = spec.channels as usize;
        let pcm = phase_sine_jitter;
        let delta = spec.delta_rad_per_sample();
        let mono: Vec<f64> = (0..pcm.len() / chan)
            .map(|f| {
                let s = f64::from(pcm[f * chan]);
                let jitter = if f % 2 == 0 { 0.95 } else { 1.05 };
                s * jitter
            })
            .collect();
        let (measured, _amp) = measure_phase_rad_window(&mono, delta);
        let predicted = wrap_pi(delta * 50_000.0);
        let diff_samples = wrap_pi(measured - predicted) / delta;
        assert!(
            diff_samples.abs() < 0.1,
            "5% amp noise should not cause >0.1 sample fit error, got {diff_samples}",
        );
    }

    #[kithara::test]
    fn anchor_detects_sample_drop_of_two(
        phase_sine_anchor: Vec<f32>,
        phase_sine_dropped: Vec<f32>,
    ) {
        let spec = SinePhaseSpec::default_440();
        let pcm0 = phase_sine_anchor;
        let pcm_dropped = phase_sine_dropped;
        let mut anchor: Option<(f64, f64)> = None;
        let chan = spec.channels as usize;
        assert!(
            check_against_previous(
                &mut anchor,
                1000.0 / f64::from(spec.sample_rate),
                &pcm0,
                chan,
                spec,
                "t",
            )
            .is_none()
        );
        let drift = check_against_previous(
            &mut anchor,
            2000.0 / f64::from(spec.sample_rate),
            &pcm_dropped,
            chan,
            spec,
            "t",
        )
        .expect("should detect drift");
        assert!(
            (drift.jump_samples - 2.0).abs() < 1e-3,
            "{}",
            drift.jump_samples
        );
    }

    #[kithara::test]
    fn fractional_source_phase_keeps_pcm_and_clock_together() {
        let sine = SinePhaseSpec {
            channels: 1,
            ..SinePhaseSpec::default_440()
        };
        let rate = NonZeroU32::new(sine.sample_rate).expect("sine rate");
        let denominator = NonZeroU128::new(4).expect("quarter-frame clock");
        let first = SourceSpan::try_from((4001, 4, denominator, rate, 16))
            .expect("first fractional window");
        let second = SourceSpan::try_from((8003, 4, denominator, rate, 16))
            .expect("second fractional window");
        let pcm_first = [
            0xbe017fc5, 0xbd83373f, 0xbababef3, 0x3d7ac86e, 0x3dfd354d, 0x3e3e03dd, 0x3e7cadf9,
            0x3e9d2cf9, 0x3ebb64e3, 0x3ed8e053, 0x3ef581a5, 0x3f089606, 0x3f15e1dc, 0x3f2296f2,
            0x3f2ea884, 0x3f3a0a6b,
        ]
        .map(f32::from_bits);
        let pcm_second = [
            0xbe715a4b, 0xbe3288ba, 0xbde60733, 0xbd4c2b33, 0x3c52155d, 0x3d9a8087, 0x3e0d1180,
            0x3e4c54db, 0x3e85655b, 0x3ea41a1e, 0x3ec229d7, 0x3edf7648, 0x3efbe1fb, 0x3f0ba82d,
            0x3f18d2e7, 0x3f2563ed,
        ]
        .map(f32::from_bits);
        let first_seconds = check_source_continuity(&mut None, first, 16, sine, "first");
        let second_seconds = check_source_continuity(&mut None, second, 16, sine, "second");
        let mut anchor = None;
        assert!(
            check_against_previous(&mut anchor, first_seconds, &pcm_first, 1, sine, "first")
                .is_none()
        );
        let prior = anchor;
        assert!(
            check_against_previous(
                &mut anchor,
                second_seconds,
                &pcm_second,
                1,
                sine,
                "fractional",
            )
            .is_none()
        );
        anchor = prior;
        let drift = check_against_previous(
            &mut anchor,
            second_seconds + 1.0 / f64::from(sine.sample_rate),
            &pcm_second,
            1,
            sine,
            "wrong coordinate",
        )
        .expect("one-frame source-clock error must remain visible");
        assert!((drift.jump_samples + 1.0).abs() < 1e-3, "{drift}");
    }

    #[kithara::test]
    fn source_clock_rejects_missing_or_repeated_frames_between_reads() {
        let sine = SinePhaseSpec::default_440();
        let rate = NonZeroU32::new(sine.sample_rate).expect("sine rate");
        let denominator = NonZeroU128::new(4).expect("quarter-frame clock");
        let first = SourceSpan::try_from((4001, 4, denominator, rate, 16))
            .expect("first fractional window");
        let next = SourceSpan::try_from((4065, 4, denominator, rate, 16))
            .expect("adjacent fractional window");
        check_source_continuity(&mut Some(first), next, 16, sine, "joined");
        for origin in [4061, 4069] {
            let wrong = SourceSpan::try_from((origin, 4, denominator, rate, 16))
                .expect("shifted fractional window");
            assert!(
                std::panic::catch_unwind(|| {
                    check_source_continuity(&mut Some(first), wrong, 16, sine, "wrong join");
                })
                .is_err(),
                "a source jump must fail even when PCM follows the same jump",
            );
        }
    }
}
