//! Sine phase-continuity oracle for sample drops, repeats, and seam drift.

use std::f64::consts::{PI, TAU};

use kithara::{
    abr::AbrHandle,
    audio::{AudioControl, AudioRead, AudioSession, ChunkOutcome},
    events::EventBus,
    platform::{
        flash::ambient_snapshot,
        thread::paced_backoff,
        time::{Duration, sleep},
        tokio::task::yield_runnable,
    },
    signal::{AudioChunk, AudioSpec, SourceSpan},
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
/// Amplitude floor to skip leading silence and noise windows.
pub const MIN_SIGNAL_AMP: f64 = 0.1;
/// Fit window (>= 1 sine period at 440 Hz / 44.1 kHz, 2.9 ms).
pub const READ_FRAMES_AFTER_SEEK: usize = 128;
pub const READ_PENDING_RETRIES: usize = 4096;

pub use crate::mock::PRELOAD_READY_RETRIES;
/// Poll cadence for pending reads (about 4 s total budget).
pub use crate::mock::READ_PENDING_POLL;

pub const E2E_SCAN_INTERVAL_FRAMES: u64 = SAMPLE_RATE as u64 / 8;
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

/// Fit sine phase and amplitude with a closed-form 2x2 least-squares solve.
///
/// ```text
///   [Σsin²  Σsincos] [a]   [Σs·sin]
///   [Σsincos Σcos² ] [b] = [Σs·cos]
/// ```
///
/// Exact inverse cancels non-integer-period leakage (< 1e-9 sample bias).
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

/// `flash(true)` keeps `paced_backoff` on the virtual clock instead of sleeping 1 ms.
#[kithara::flash(true)]
fn read_chunk<T>(
    audio: &mut LaneAudio<Stream<T>, TestPools>,
    label: &str,
) -> Option<Box<AudioChunk>>
where
    T: StreamType<Events = EventBus>,
{
    let mut retries = 0usize;
    loop {
        match audio.next_chunk() {
            Ok(ChunkOutcome::Chunk(chunk)) => return Some(chunk),
            Ok(ChunkOutcome::Pending { .. }) => {
                retries += 1;
                assert!(
                    retries < READ_PENDING_RETRIES,
                    "{label}: pending exceeded {READ_PENDING_RETRIES} retries (decoder starved)",
                );
                paced_backoff(READ_PENDING_POLL);
            }
            Ok(ChunkOutcome::Eof { .. }) => return None,
            Err(e) => panic!("{label}: read error: {e}"),
        }
    }
}

/// Retries chunk reads instead of awaiting `OutputAvailable` to avoid draining events.
#[kithara::flash(true)]
pub async fn read_chunk_async<A: AudioRead>(audio: &mut A, label: &str) -> Option<Box<AudioChunk>> {
    let mut retries = 0usize;
    loop {
        match audio.next_chunk() {
            Ok(ChunkOutcome::Chunk(chunk)) => return Some(chunk),
            Ok(ChunkOutcome::Pending { reason, .. }) => {
                retries += 1;
                assert!(
                    retries < READ_PENDING_RETRIES,
                    "{label}: pending ({reason:?}) exceeded {READ_PENDING_RETRIES} retries \
                     (decoder starved)",
                );
                sleep(READ_PENDING_POLL).await;
            }
            Ok(ChunkOutcome::Eof { .. }) => return None,
            Err(e) => panic!("{label}: read error: {e}"),
        }
    }
}

fn chunk_frames(chunk: &AudioChunk, chan: usize, label: &str) -> u64 {
    assert_eq!(
        chunk.samples.len() % chan,
        0,
        "{label}: PCM sample count is not a whole number of frames",
    );
    let pcm_frames = (chunk.samples.len() / chan) as u64;
    assert_eq!(
        u64::from(chunk.meta.frames),
        pcm_frames,
        "{label}: chunk metadata frame count differs from PCM samples",
    );
    pcm_frames
}

pub fn check_source_continuity(
    previous: &mut Option<(SourceSpan, Duration)>,
    span: SourceSpan,
    origin: Duration,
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
    let spec = AudioSpec::mono(span.sample_rate());
    let start_content =
        spec.elapsed_since(origin, span.position_at(0).expect("exact source start"));
    if let Some((prior, prior_origin)) = *previous {
        let prior_spec = AudioSpec::mono(prior.sample_rate());
        let prior_end = prior_spec.elapsed_since(
            prior_origin,
            prior
                .position_at(prior.output_frames())
                .expect("previous source end"),
        );
        assert_eq!(
            prior_end, start_content,
            "{label}: source clock is discontinuous: {prior:?} (origin {prior_origin:?}) -> {span:?} (origin {origin:?})",
        );
    }
    *previous = Some((span, origin));
    start_content.as_secs_f64()
}

#[kithara::flash(true)]
async fn consumer_pace(duration: Duration) {
    sleep(duration).await;
}

pub fn phase_jump_samples(before: (f64, f64), after: (f64, f64), sine: SinePhaseSpec) -> f64 {
    let expected = wrap_pi((TAU * sine.freq_hz).mul_add(after.0 - before.0, before.1));
    wrap_pi(after.1 - expected) / sine.delta_rad_per_sample()
}

/// Compares to the previous scan so lossy codec wobble does not false-positive.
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
    // Use channel mean so HE-AAC v2 antisymmetric stereo error cancels out.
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
    let mut consumed: u64 = 0;
    let mut next_scan_at: u64 = E2E_SCAN_INTERVAL_FRAMES;
    let mut previous = None;
    let mut anchor: Option<(f64, f64)> = None;
    let mut drifts: Vec<PhaseDrift> = Vec::new();

    while consumed < total_frames {
        let Some(chunk) = read_chunk(audio, &format!("e2e@frame{consumed}")) else {
            break;
        };
        let span = chunk
            .meta
            .source_geometry()
            .expect("phase read has source geometry");
        let origin = chunk.meta.media_origin.unwrap_or(Duration::ZERO);
        let frames_this_read = chunk_frames(&chunk, chan, "e2e phase");
        let source_seconds = check_source_continuity(
            &mut previous,
            span,
            origin,
            frames_this_read,
            sine,
            "e2e phase",
        );
        let window = chunk.samples.len().min(want_samples);
        if consumed >= next_scan_at
            && let Some(drift) = check_against_previous(
                &mut anchor,
                source_seconds,
                &chunk.samples[..window],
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
        let chunk = read_chunk(audio, &label)
            .unwrap_or_else(|| panic!("{label}: unexpected EOF immediately after seek"));
        let span = chunk
            .meta
            .source_geometry()
            .expect("phase read has source geometry");
        let origin = chunk.meta.media_origin.unwrap_or(Duration::ZERO);
        let frames_this_read = chunk_frames(&chunk, chan, &label);
        assert_eq!(
            span.position_at(0),
            Some(requested),
            "{label}: wrong seek entry"
        );
        let source_seconds =
            check_source_continuity(&mut None, span, origin, frames_this_read, sine, &label);
        let window = chunk.samples.len().min(want_samples);
        if let Some(drift) = check_against_previous(
            &mut anchor,
            source_seconds,
            &chunk.samples[..window],
            chan,
            sine,
            &label,
        ) {
            drifts.push(drift);
        }
    }
    drifts
}

#[derive(Debug, Default)]
pub struct ScriptedScanOutcome {
    pub drifts: Vec<PhaseDrift>,
    pub measured_variants: Vec<usize>,
    pub seam_transitions: Vec<(usize, usize)>,
}

async fn pace_scripted_chunk(
    pace: Option<Duration>,
    pending_target: Option<usize>,
    abr: Option<&AbrHandle>,
    chunk: &AudioChunk,
    frames_this_read: u64,
) {
    let switch_pending = pending_target
        .is_some_and(|target| abr.and_then(AbrHandle::current_variant_index) != Some(target));
    if let Some(p) = pace {
        consumer_pace(p).await;
    } else if switch_pending {
        let duration = chunk
            .meta
            .spec
            .duration_for(frames_this_read)
            .expect("PCM chunk duration fits Duration");
        consumer_pace(duration).await;
    } else {
        yield_runnable().await;
    }
}

/// Walks `[(payload, seek_fraction)]` with one shared sine-phase anchor.
pub async fn scripted_phase_scan<T, S, F>(
    audio: &mut LaneAudio<Stream<T>, TestPools>,
    sine: SinePhaseSpec,
    total_frames_truth: u64,
    scenario: &[(S, f64)],
    pace: Option<Duration>,
    mut switch: F,
) -> ScriptedScanOutcome
where
    T: StreamType<Events = EventBus>,
    F: FnMut(&S) -> Option<usize>,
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

    let abr = audio.abr_handle();
    let want_samples = E2E_PHASE_WINDOW_FRAMES * chan;
    let mut anchor: Option<(f64, f64)> = None;
    let mut drifts: Vec<PhaseDrift> = Vec::new();
    let mut observed_variants: Vec<usize> = Vec::new();
    let mut measured_variants: Vec<usize> = Vec::new();
    let mut seam_transitions: Vec<(usize, usize)> = Vec::new();

    for (i, (payload, at_frac)) in scenario.iter().enumerate() {
        let seek_frame = frame_at(*at_frac);
        let seek_secs = seek_frame as f64 / f64::from(SAMPLE_RATE);
        let requested = Duration::from_secs_f64(seek_secs);
        audio
            .seek(requested)
            .unwrap_or_else(|e| panic!("step #{i} seek to {seek_secs:.3}s failed: {e}"));
        wait_for_preload(audio, &format!("step #{i}")).await;
        let pending_target = switch(payload).filter(|_| !ambient_snapshot());

        let stop_frame = scenario
            .get(i + 1)
            .map_or(scan_end, |(_, next_frac)| frame_at(*next_frac));

        let label = format!("step#{i}@{seek_secs:.3}s");
        let mut consumed = seek_frame;
        let mut next_scan_at = seek_frame;
        let mut previous = None;
        let mut prev_variant: Option<usize> = None;
        let mut step_measured = false;
        loop {
            let chunk = read_chunk_async(audio, &label).await.unwrap_or_else(|| {
                panic!("{label}: unexpected EOF at frame {consumed} before stop_frame {stop_frame}")
            });
            let span = chunk
                .meta
                .source_geometry()
                .expect("phase read has source geometry");
            let origin = chunk.meta.media_origin.unwrap_or(Duration::ZERO);
            let variant = chunk.meta.variant_index;
            if let Some(variant) = variant
                && !observed_variants.contains(&variant)
            {
                observed_variants.push(variant);
            }
            let frames_this_read = chunk_frames(&chunk, chan, &label);
            pace_scripted_chunk(pace, pending_target, abr.as_ref(), &chunk, frames_this_read).await;
            let window_samples = if previous.is_none() {
                READ_FRAMES_AFTER_SEEK * chan
            } else {
                want_samples
            };
            if previous.is_none() && !requested.is_zero() {
                assert_eq!(
                    span.position_at(0),
                    Some(requested),
                    "{label}: wrong seek entry"
                );
            }
            let had_previous = previous.is_some();
            let source_seconds = check_source_continuity(
                &mut previous,
                span,
                origin,
                frames_this_read,
                sine,
                &label,
            );
            let variant_changed = prev_variant.is_some() && variant != prev_variant;
            if had_previous
                && let (Some(from), Some(to)) = (prev_variant, variant)
                && from != to
                && !seam_transitions.contains(&(from, to))
            {
                seam_transitions.push((from, to));
            }
            prev_variant = variant;
            if consumed >= next_scan_at || variant_changed {
                let window = chunk.samples.len().min(window_samples);
                let prev_anchor = anchor;
                if let Some(drift) = check_against_previous(
                    &mut anchor,
                    source_seconds,
                    &chunk.samples[..window],
                    chan,
                    sine,
                    &label,
                ) {
                    drifts.push(drift);
                }
                if anchor != prev_anchor {
                    step_measured = true;
                    if let Some(variant) = variant
                        && !measured_variants.contains(&variant)
                    {
                        measured_variants.push(variant);
                    }
                }
                if consumed >= next_scan_at {
                    next_scan_at = next_scan_at.saturating_add(E2E_SCAN_INTERVAL_FRAMES);
                }
            }
            consumed += frames_this_read;
            if consumed >= stop_frame {
                break;
            }
        }
        assert!(
            step_measured,
            "{label}: step produced no audible sine window",
        );
    }
    assert!(
        anchor.is_some(),
        "scripted phase scan must measure at least one audible sine window",
    );
    for variant in &observed_variants {
        assert!(
            measured_variants.contains(variant),
            "decoded variant {variant} produced no audible sine window \
             (measured={measured_variants:?}, observed={observed_variants:?})",
        );
    }
    ScriptedScanOutcome {
        drifts,
        measured_variants,
        seam_transitions,
    }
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

    /// Checks LS fit error matches AWGN theory bound.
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
        let first_seconds =
            check_source_continuity(&mut None, first, Duration::ZERO, 16, sine, "first");
        let second_seconds =
            check_source_continuity(&mut None, second, Duration::ZERO, 16, sine, "second");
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
        check_source_continuity(
            &mut Some((first, Duration::ZERO)),
            next,
            Duration::ZERO,
            16,
            sine,
            "joined",
        );
        for origin in [4061, 4069] {
            let wrong = SourceSpan::try_from((origin, 4, denominator, rate, 16))
                .expect("shifted fractional window");
            assert!(
                kithara_test_utils::hang::with_expected_panic_dump_suppressed(
                    &["source clock is discontinuous"],
                    || std::panic::catch_unwind(|| {
                        check_source_continuity(
                            &mut Some((first, Duration::ZERO)),
                            wrong,
                            Duration::ZERO,
                            16,
                            sine,
                            "wrong join",
                        );
                    }),
                )
                .is_err(),
                "a source jump must fail even when PCM follows the same jump",
            );
        }
    }

    #[kithara::test]
    fn content_time_joins_across_origin_change_and_rejects_one_frame_step() {
        let sine = SinePhaseSpec::default_440();
        let rate = NonZeroU32::new(sine.sample_rate).expect("sine rate");
        let spec = AudioSpec::mono(rate);
        let aac_origin = spec.duration_for(1_024).expect("aac origin");
        let flac_origin = Duration::ZERO;
        let content_seam = 1_388_907_u64;
        let aac_end_raw = content_seam + 1_024;
        let aac_block =
            SourceSpan::new(aac_end_raw - 16, aac_end_raw, rate, 16).expect("outgoing AAC block");
        let flac_block = SourceSpan::new(content_seam, content_seam + 16, rate, 16)
            .expect("incoming FLAC block");
        assert_eq!(
            aac_block.end() - flac_block.start(),
            1_024,
            "raw positions step by the origin difference",
        );

        let mut previous = None;
        let aac_seconds =
            check_source_continuity(&mut previous, aac_block, aac_origin, 16, sine, "aac");
        let flac_seconds =
            check_source_continuity(&mut previous, flac_block, flac_origin, 16, sine, "flac");
        let expected_step = 16.0 / f64::from(sine.sample_rate);
        assert!(
            ((flac_seconds - aac_seconds) - expected_step).abs() < 1e-6,
            "content time advances by the outgoing block: {aac_seconds} -> {flac_seconds}",
        );

        let floored_denominator = NonZeroU128::new(1_000_000_000).expect("nanosecond denominator");
        let floored_end = u128::from(aac_end_raw) * floored_denominator.get() - 13_900;
        let floored_start = floored_end - 16 * floored_denominator.get();
        let floored_aac = SourceSpan::try_from((
            floored_start,
            floored_denominator.get(),
            floored_denominator,
            rate,
            16,
        ))
        .expect("nanosecond-floored AAC block");
        check_source_continuity(
            &mut Some((floored_aac, aac_origin)),
            flac_block,
            flac_origin,
            16,
            sine,
            "floored grid join",
        );

        for shifted_start in [content_seam - 1, content_seam + 1] {
            let shifted = SourceSpan::new(shifted_start, shifted_start + 16, rate, 16)
                .expect("shifted FLAC block");
            assert!(
                kithara_test_utils::hang::with_expected_panic_dump_suppressed(
                    &["source clock is discontinuous"],
                    || std::panic::catch_unwind(|| {
                        check_source_continuity(
                            &mut Some((aac_block, aac_origin)),
                            shifted,
                            flac_origin,
                            16,
                            sine,
                            "one-frame content step",
                        );
                    }),
                )
                .is_err(),
                "a one-frame content-time step must fail the seam check",
            );
        }
    }
}
