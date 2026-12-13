use kithara::warp::StretchKind;
use kithara_integration_tests::cochlea::{
    CochleaReport, assert_oracle_load_bearing_with_report, time_stretch_failures,
};
use kithara_test_fixtures::assets::{marked_sine_wav_a440_6s, sine_wav_a440_6s};

use super::mock::{
    ChannelContinuity, MarkerTiming, RealtimeCapture, SineFit, assert_frame_oracle_load_bearing,
    first_channel, first_sample_mismatch, frame_continuity, marker_timing, marker_timing_failures,
    measure_quiet_sine, reference_wav_pcm, render_passthrough, tone_dominates,
    validate_capture_metrics,
};
use crate::consts::{
    ACTIVE_SPEED, BLOCK_FRAMES, CHANNELS, MAX_ACTIVE_STEREO_DELTA, PITCH_SHIFTED_TONE_HZ,
    SAMPLE_RATE, TONE_HZ,
};

#[cfg(not(target_os = "android"))]
mod native {
    pub(super) use kithara_integration_tests::audio_artifact::write_audio_artifact;
    use kithara_integration_tests::cochlea::CochleaReport;
    use serde::Serialize;

    pub(super) use crate::mock::native::CaptureMetrics;
    use crate::mock::{ChannelContinuity, MarkerTiming, SineFit};

    #[derive(Serialize)]
    pub(super) struct ActiveStretchManifest<'a> {
        pub(super) case: &'static str,
        pub(super) backend: &'a str,
        pub(super) speed: f32,
        pub(super) sample_rate: u32,
        pub(super) channels: u16,
        pub(super) control: CaptureMetrics,
        pub(super) candidate: CaptureMetrics,
        pub(super) control_cochlea: &'a CochleaReport,
        pub(super) candidate_cochlea: &'a CochleaReport,
        pub(super) candidate_sine_fit: &'a SineFit,
        pub(super) candidate_continuity: &'a [ChannelContinuity],
        pub(super) rate_control: &'a MarkerTiming,
        pub(super) rate_candidate: &'a MarkerTiming,
        pub(super) failures: &'a [String],
    }
}

/// Renders the tone through an active stretch and checks its rate and pitch.
///
/// # Panics
///
/// Panics when a fixture differs from the given bytes or the stretch misses its targets.
pub async fn run_active_stretch(
    source: &'static [u8],
    marker_source: &'static [u8],
    shifted_pitch: Vec<f32>,
    backend: StretchKind,
    record_artifacts: bool,
) {
    let asset = sine_wav_a440_6s();
    let marker_asset = marked_sine_wav_a440_6s();
    assert_eq!(asset.bytes(), source);
    assert_eq!(marker_asset.bytes(), marker_source);
    let control = render_passthrough(&asset, None, false).await;
    let candidate = render_passthrough(&asset, Some((backend, ACTIVE_SPEED)), false).await;
    let rate_control = render_passthrough(&marker_asset, None, false).await;
    let rate_candidate =
        render_passthrough(&marker_asset, Some((backend, ACTIVE_SPEED)), false).await;
    let mut failures = Vec::new();
    let (control_report, candidate_report, candidate_sine_fit, candidate_continuity) =
        verify_active_continuity(
            &control.pcm,
            Some(&control),
            &candidate,
            &shifted_pitch,
            backend,
            &mut failures,
        );
    let rate_control_timing = verify_rate(&rate_control, 1.0, "rate control", &mut failures);
    let rate_candidate_timing =
        verify_rate(&rate_candidate, ACTIVE_SPEED, "active rate", &mut failures);
    #[cfg(target_os = "android")]
    assert!(
        !record_artifacts,
        "listening artifact export belongs to the host suite"
    );
    #[cfg(not(target_os = "android"))]
    if record_artifacts {
        let backend_label = backend.to_string().to_ascii_lowercase();
        let artifact_case = format!("no-sync-active-keylock-{backend_label}");
        let manifest = native::ActiveStretchManifest {
            case: "no-sync-active-keylock",
            backend: &backend_label,
            speed: ACTIVE_SPEED,
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            control: native::CaptureMetrics::from(&control),
            candidate: native::CaptureMetrics::from(&candidate),
            control_cochlea: &control_report,
            candidate_cochlea: &candidate_report,
            candidate_sine_fit: &candidate_sine_fit,
            candidate_continuity: &candidate_continuity,
            rate_control: &rate_control_timing,
            rate_candidate: &rate_candidate_timing,
            failures: &failures,
        };
        let written = native::write_audio_artifact(
            &artifact_case,
            SAMPLE_RATE,
            CHANNELS,
            &[
                ("effect-free-control", &control.pcm),
                ("active", &candidate.pcm),
                ("rate-marker-control", &rate_control.pcm),
                ("rate-marker-active", &rate_candidate.pcm),
            ],
            &manifest,
        )
        .expect("active no-SYNC audio artifact write");
        assert!(
            written.is_some(),
            "KITHARA_AUDIO_ARTIFACT_DIR must be set for the artifact recorder"
        );
    }
    assert!(
        failures.is_empty(),
        "active no-SYNC stretch failed for {backend}: {}\ncontrol={control_report:?}\ncandidate={candidate_report:?}\ncontinuity={candidate_continuity:?}",
        failures.join("; "),
    );
}

fn verify_active_continuity(
    control_pcm: &[f32],
    control_capture: Option<&RealtimeCapture>,
    candidate: &RealtimeCapture,
    shifted_pitch: &[f32],
    backend: StretchKind,
    failures: &mut Vec<String>,
) -> (
    CochleaReport,
    CochleaReport,
    SineFit,
    Vec<ChannelContinuity>,
) {
    let control_report = CochleaReport::measure(control_pcm, CHANNELS, SAMPLE_RATE);
    let candidate_report = CochleaReport::measure(&candidate.pcm, CHANNELS, SAMPLE_RATE);
    let candidate_sine_fit = measure_quiet_sine(&candidate.pcm);
    let (candidate_continuity, continuity_failures) = frame_continuity(&candidate.pcm);
    failures.extend(time_stretch_failures(
        "active keylock",
        &candidate_report,
        &control_report,
    ));
    failures.extend(continuity_failures);
    if let Some(control) = control_capture {
        validate_capture_metrics("effect-free", control, failures);
    }
    validate_capture_metrics("active keylock", candidate, failures);

    if first_sample_mismatch(&candidate.pcm, control_pcm).is_none() {
        failures.push("active keylock remained on the unity passthrough path".to_owned());
    }
    if candidate_sine_fit.non_finite_samples != 0
        || candidate_sine_fit.max_stereo_delta > MAX_ACTIVE_STEREO_DELTA
        || !(0.47..=0.51).contains(&candidate_sine_fit.amplitude)
        || candidate_sine_fit.dc.abs() > 0.002
        || candidate_sine_fit.residual_ratio > 0.01
    {
        failures.push(format!(
            "active keylock violates the independent 440 Hz signal oracle: {candidate_sine_fit:?}",
        ));
    }
    let candidate_mono = first_channel(&candidate.pcm);
    if !tone_dominates(&candidate_mono, TONE_HZ, PITCH_SHIFTED_TONE_HZ) {
        failures.push(format!(
            "active keylock did not preserve {TONE_HZ} Hz over the pitch-shifted {PITCH_SHIFTED_TONE_HZ} Hz control for {backend}",
        ));
    }
    let wrong_pitch = &shifted_pitch[..candidate_mono.len()];
    assert!(
        tone_dominates(wrong_pitch, PITCH_SHIFTED_TONE_HZ, TONE_HZ),
        "wrong-pitch negative control does not contain its declared frequency"
    );
    assert!(
        !tone_dominates(wrong_pitch, TONE_HZ, PITCH_SHIFTED_TONE_HZ),
        "pitch oracle accepted a deliberately wrong 352 Hz fixture as 440 Hz"
    );

    if control_capture.is_some() {
        assert_oracle_load_bearing_with_report(
            control_pcm,
            &control_report,
            CHANNELS,
            SAMPLE_RATE,
            BLOCK_FRAMES,
        );
    }
    assert_oracle_load_bearing_with_report(
        &candidate.pcm,
        &candidate_report,
        CHANNELS,
        SAMPLE_RATE,
        BLOCK_FRAMES,
    );
    assert_frame_oracle_load_bearing(&candidate.pcm);
    (
        control_report,
        candidate_report,
        candidate_sine_fit,
        candidate_continuity,
    )
}

fn verify_rate(
    capture: &RealtimeCapture,
    speed: f32,
    label: &str,
    failures: &mut Vec<String>,
) -> MarkerTiming {
    let timing = marker_timing(&capture.pcm, speed);
    if (speed - 1.0).abs() < f32::EPSILON {
        failures.extend(marker_timing_failures("unity rate control", &timing));
        let unchanged = marker_timing(&capture.pcm, ACTIVE_SPEED);
        assert!(
            !marker_timing_failures("unchanged-rate negative control", &unchanged).is_empty(),
            "rate oracle accepted unity playback as {ACTIVE_SPEED}x"
        );
    } else {
        failures.extend(marker_timing_failures("active keylock rate", &timing));
    }
    validate_capture_metrics(label, capture, failures);
    timing
}

/// Checks continuity, cochlea health, and pitch preservation for active stretch.
///
/// # Panics
/// Panics when `source` disagrees with the asset or any continuity/pitch check fails.
pub async fn run_active_stretch_continuity(
    source: &'static [u8],
    shifted_pitch: Vec<f32>,
    backend: StretchKind,
) {
    let asset = sine_wav_a440_6s();
    assert_eq!(asset.bytes(), source);
    let control_pcm = reference_wav_pcm(&asset);
    let candidate = render_passthrough(&asset, Some((backend, ACTIVE_SPEED)), false).await;
    let mut failures = Vec::new();
    let (ctrl, cand, _, cont) = verify_active_continuity(
        &control_pcm,
        None,
        &candidate,
        &shifted_pitch,
        backend,
        &mut failures,
    );
    assert!(
        failures.is_empty(),
        "active no-SYNC continuity failed for {backend}: {}\ncontrol={ctrl:?}\ncandidate={cand:?}\ncontinuity={cont:?}",
        failures.join("; "),
    );
}

/// Checks unity or `ACTIVE_SPEED` marker timing on the marked sine fixture.
///
/// # Panics
/// Panics when `marker_source` disagrees with the asset or marker timing fails.
pub async fn run_active_stretch_rate(marker_source: &'static [u8], backend: Option<StretchKind>) {
    let marker_asset = marked_sine_wav_a440_6s();
    assert_eq!(marker_asset.bytes(), marker_source);
    let ctrl = backend.map(|kind| (kind, ACTIVE_SPEED));
    let capture = render_passthrough(&marker_asset, ctrl, false).await;
    let mut failures = Vec::new();
    let (speed, label) = if backend.is_none() {
        let reference = reference_wav_pcm(&marker_asset);
        assert_eq!(first_sample_mismatch(&capture.pcm, &reference), None);
        (1.0, "rate control")
    } else {
        (ACTIVE_SPEED, "active rate")
    };
    let _timing = verify_rate(&capture, speed, label, &mut failures);
    assert!(
        failures.is_empty(),
        "active no-SYNC rate failed ({backend:?}): {}",
        failures.join("; ")
    );
}
