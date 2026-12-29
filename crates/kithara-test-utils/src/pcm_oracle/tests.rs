use std::f64::consts::{FRAC_PI_2, TAU};

use num_traits::AsPrimitive as _;

use super::{
    ContinuityArtifact, ContinuityArtifactKind, ContinuityOracle, ContinuityReport, OracleConfig,
    OracleProfile,
};
use crate::kithara;

const RATE: u32 = 48_000;
const SEAM: usize = 2_400;
const CONTEXT: usize = 1_440;
const STRICT: OracleProfile = OracleProfile::StrictUnit;
const STREAMING: OracleProfile = OracleProfile::StreamingRealworld;

fn number(frame: usize) -> f64 {
    frame.as_()
}

fn tone(frame: usize, hz: f64, rate: u32) -> f64 {
    (TAU * hz * number(frame) / f64::from(rate)).sin()
}

fn crossfade() -> Vec<f32> {
    let frames = 2 * SEAM;
    let mut pcm: Vec<f32> = (0..frames)
        .map(|frame| {
            let angle = FRAC_PI_2 * number(frame) / number(frames - 1);
            (angle.cos() * tone(frame, 440.0, RATE) + angle.sin() * tone(frame, 660.0, RATE)).as_()
        })
        .collect();
    let peak = pcm.iter().copied().map(f32::abs).fold(0.0, f32::max);
    let scale = 10_f32.powf(-6.0 / 20.0) / peak;
    for sample in &mut pcm {
        *sample *= scale;
    }
    pcm
}

fn matching(
    report: &ContinuityReport,
    kind: ContinuityArtifactKind,
    frame: usize,
    channel: usize,
) -> &ContinuityArtifact {
    report
        .artifacts
        .iter()
        .find(|hit| hit.kind == kind && hit.frame == frame && hit.channel == channel)
        .unwrap_or_else(|| {
            panic!("missing {kind:?} at frame {frame}, channel {channel}: {report:?}")
        })
}

#[kithara::test]
fn sub_full_scale_click_marks_only_the_damaged_channel_at_the_seam() {
    let pcm: Vec<_> = crossfade().into_iter().flat_map(|x| [x, -x]).collect();
    ContinuityOracle::check(STRICT, &pcm, 2, RATE).assert_clean("100 ms equal-power fade");
    for width in 1..=5 {
        let mut damaged = pcm.clone();
        for frame in damaged.chunks_exact_mut(2).skip(SEAM).take(width) {
            frame[1] += 0.5;
        }
        assert!(damaged.iter().all(|sample| sample.abs() < 1.0));
        let report = ContinuityOracle::check(STRICT, &damaged, 2, RATE);
        let click = matching(&report, ContinuityArtifactKind::StepClick, SEAM, 1);
        assert!(click.magnitude > 0.4);
        assert!(report.artifacts.iter().all(|hit| hit.channel == 1));
    }
}

#[kithara::test]
#[case::rising_four_khz(4_000.0, 1.0)]
#[case::descending_four_khz(4_000.0, -1.0)]
#[case::rising_twelve_khz(12_000.0, 1.0)]
#[case::descending_twelve_khz(12_000.0, -1.0)]
#[case::rising_bass(40.0, 1.0)]
#[case::descending_bass(40.0, -1.0)]
fn carrier_preserves_fault_onsets(#[case] hz: f64, #[case] direction: f64) {
    let amplitude = direction * 10_f64.powf(-6.0 / 20.0);
    let pcm: Vec<f32> = (0..2 * SEAM)
        .map(|frame| (amplitude * tone(frame, hz, RATE)).as_())
        .collect();
    check_carrier(&pcm, SEAM);
}

#[kithara::test]
fn two_tones_cannot_mask_an_impulse_or_dc_edge() {
    let treble: Vec<_> = [0.0, 0.5, 0.0, 0.0, 0.0, -0.5]
        .into_iter()
        .cycle()
        .take(2 * SEAM)
        .collect();
    let bass: Vec<f32> = (0..2 * SEAM)
        .map(|frame| (-0.5 * tone(frame, 40.0, RATE) + 0.01 * tone(frame, 12_000.0, RATE)).as_())
        .collect();
    check_carrier(&treble, SEAM);
    check_carrier(&bass, SEAM);
}

#[kithara::test]
fn whole_cycles_preserve_the_measured_dc_shift() {
    let pcm: Vec<f32> = (0..2 * SEAM)
        .map(|frame| (0.375 * tone(frame, 100.0, RATE) + 0.1875 * tone(frame, 200.0, RATE)).as_())
        .collect();
    check_carrier(&pcm, SEAM);
}

#[kithara::test]
fn repeated_three_tone_carrier_preserves_both_defects() {
    let pcm: Vec<_> = [0.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0, -0.5]
        .into_iter()
        .cycle()
        .take(2 * SEAM)
        .collect();
    check_carrier(&pcm, SEAM);
}

#[kithara::test]
fn full_dc_windows_resolve_a_cycle_longer_than_half_the_step_window() {
    let pcm: Vec<f32> = (0_usize..960)
        .map(|frame| {
            let pair = frame.div_ceil(2);
            let square = if pair.is_multiple_of(2) { 1.0 } else { -1.0 };
            (0.25 * (square + (TAU * 3.0 * number(pair) / 16.0).sin())).as_()
        })
        .collect();
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("32-frame cycle");
    for offset in [-0.25, 0.25] {
        let mut shifted = pcm.clone();
        for sample in &mut shifted[480..] {
            *sample += offset;
        }
        let report = ContinuityOracle::check(STRICT, &shifted, 1, RATE);
        let jump = matching(&report, ContinuityArtifactKind::DcJump, 480, 0);
        assert!((jump.magnitude - 0.25).abs() < 1e-6);
        assert!(report.artifacts.iter().all(|hit| hit.frame == 480));
    }
}

fn check_carrier(pcm: &[f32], seam: usize) {
    ContinuityOracle::check(STRICT, pcm, 1, RATE).assert_clean("carrier");
    for sign in [-1.0, 1.0] {
        let mut impulse = pcm.to_vec();
        impulse[seam] += sign * 0.5;
        let clicks = ContinuityOracle::check(STRICT, &impulse, 1, RATE);
        matching(&clicks, ContinuityArtifactKind::StepClick, seam, 0);
        assert_eq!(clicks.artifacts.len(), 1, "{clicks:?}");

        let mut shifted = pcm.to_vec();
        for sample in &mut shifted[seam..] {
            *sample += sign * 0.25;
        }
        let jumps = ContinuityOracle::check(STRICT, &shifted, 1, RATE);
        let jump = matching(&jumps, ContinuityArtifactKind::DcJump, seam, 0);
        assert!((jump.magnitude - 0.25).abs() < 0.01, "{jumps:?}");
        assert!(jumps.artifacts.iter().all(|hit| hit.frame == seam));
    }
}

#[kithara::test]
#[case::minus_six_dbfs(10_f32.powf(-6.0 / 20.0), 2)]
#[case::below_full_scale(0.49, 5)]
fn short_steps_keep_their_onset(#[case] amplitude: f32, #[case] max_width: usize) {
    let pcm: Vec<_> = [0.0, -amplitude, 0.0, amplitude]
        .into_iter()
        .cycle()
        .take(2 * SEAM)
        .collect();
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("quarter rate");
    for width in 1..=max_width {
        let mut damaged = pcm.clone();
        for sample in &mut damaged[SEAM..SEAM + width] {
            *sample += 0.5;
        }
        assert!(damaged.iter().all(|sample| sample.abs() < 1.0));
        let report = ContinuityOracle::check(STRICT, &damaged, 1, RATE);
        matching(&report, ContinuityArtifactKind::StepClick, SEAM, 0);
    }
}

#[kithara::test]
fn slope_alone_can_cross_the_configured_floor() {
    let mut pcm = vec![0.0; 2 * SEAM];
    pcm[SEAM - 1..SEAM + 5].copy_from_slice(&[0.08, 0.24, 0.32, 0.32, 0.24, 0.08]);
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    matching(&report, ContinuityArtifactKind::StepClick, SEAM, 0);
    let mut config = OracleConfig::from(STRICT);
    config.step_floor = 0.2;
    ContinuityOracle::check(config, &pcm, 1, RATE).assert_clean("bounded slope");
}

#[kithara::test]
fn curvature_localizes_a_small_impulse_relative_to_its_flanks() {
    let mut pcm = vec![0.05; 2 * SEAM];
    pcm[SEAM] += 0.08;
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    let click = matching(&report, ContinuityArtifactKind::StepClick, SEAM, 0);
    assert!((click.magnitude - 0.16).abs() < 1e-6);
    for sample in &mut pcm {
        *sample += 0.45;
    }
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("higher envelope");
}

#[kithara::test]
fn final_frame_needs_no_lookahead_to_report_a_step() {
    let pcm = [0.0, 0.125, -0.5];
    ContinuityOracle::check(STRICT, &pcm[..1], 1, RATE).assert_clean("single frame");
    ContinuityOracle::check(STRICT, &pcm[..2], 1, RATE).assert_clean("step at floor");
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    let step = matching(&report, ContinuityArtifactKind::StepClick, 2, 0);
    assert_eq!(report.artifacts.len(), 1);
    assert!((step.magnitude - 0.75).abs() < f64::EPSILON);
}

#[kithara::test]
#[case::last(481)]
#[case::penultimate(482)]
fn quarter_rate_impulse_needs_no_return_edge(#[case] frames: usize) {
    let amplitude = 10_f32.powf(-6.0 / 20.0);
    let pcm: Vec<_> = [0.0, amplitude, 0.0, -amplitude]
        .into_iter()
        .cycle()
        .take(frames)
        .collect();
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("quarter rate tail");
    for height in [-0.5, 0.5] {
        let mut damaged = pcm.clone();
        damaged[480] += height;
        let report = ContinuityOracle::check(STRICT, &damaged, 1, RATE);
        let click = matching(&report, ContinuityArtifactKind::StepClick, 480, 0);
        assert!(click.magnitude >= 0.5);
        assert_eq!(report.artifacts.len(), 1, "{report:?}");
    }
}

#[kithara::test]
fn dc_step_starts_at_the_first_shifted_sample() {
    let mut pcm: Vec<f32> = (0..2 * SEAM)
        .map(|frame| (0.5 * tone(frame, 500.0, RATE)).as_())
        .collect();
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("steady tone");
    for sample in &mut pcm[SEAM..] {
        *sample += 0.25;
    }
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    let step = matching(&report, ContinuityArtifactKind::DcJump, SEAM, 0);
    assert!((step.magnitude - 0.25).abs() < 1e-6);
    assert!(report.artifacts.iter().all(|hit| hit.frame == SEAM));
}

#[kithara::test]
fn dc_means_need_each_complete_configured_window() {
    let mut pcm = vec![0.25; 480];
    pcm[240..].fill(0.5);
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("incomplete DC windows");
    let mut config = OracleConfig::from(STRICT);
    config.dc_window_ms = 5;
    let report = ContinuityOracle::check(config, &pcm, 1, RATE);
    matching(&report, ContinuityArtifactKind::DcJump, 240, 0);
}

#[kithara::test]
fn fractional_dc_windows_round_up_on_both_sides() {
    let mut config = OracleConfig::from(STRICT);
    config.dc_window_ms = 5;
    let mut pcm = [0.25; 442];
    pcm[221..].fill(0.5);
    for clipped in [&pcm[1..], &pcm[..441]] {
        ContinuityOracle::check(config, clipped, 1, 44_100).assert_clean("short DC flank");
    }
    let report = ContinuityOracle::check(config, &pcm, 1, 44_100);
    let jump = matching(&report, ContinuityArtifactKind::DcJump, 221, 0);
    assert_eq!(report.artifacts.len(), 1);
    assert!((jump.magnitude - 0.25).abs() < f64::EPSILON);
    assert!((jump.rms_before - 0.25).abs() < f64::EPSILON);
    assert!((jump.rms_after - 0.5).abs() < f64::EPSILON);
}

#[kithara::test]
fn dc_shift_must_exceed_the_threshold() {
    let mut pcm = [0.25; 960];
    pcm[480..].fill(0.375);
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("exact DC threshold");
    pcm[480..].fill(0.375_f32.next_up());
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    matching(&report, ContinuityArtifactKind::DcJump, 480, 0);
}

fn audio_with_gap(rate: u32, length: usize) -> Vec<f32> {
    let amplitude = 10_f64.powf(-12.0 / 20.0);
    let mut pcm: Vec<f32> = (0..2 * SEAM)
        .map(|frame| {
            let phase = TAU * 1_000.0 * (number(frame) + 0.5) / f64::from(rate);
            (amplitude * phase.sin()).as_()
        })
        .collect();
    pcm[SEAM..SEAM + length].fill(0.0);
    pcm
}

#[kithara::test]
#[case::strict(STRICT, RATE, 48)]
#[case::streaming(STREAMING, RATE, 72)]
#[case::strict_fractional(STRICT, 44_100, 45)]
#[case::streaming_fractional(STREAMING, 44_100, 67)]
fn dropout_needs_the_first_whole_frame_at_the_limit(
    #[case] profile: OracleProfile,
    #[case] rate: u32,
    #[case] length: usize,
) {
    let short = audio_with_gap(rate, length - 1);
    let report = ContinuityOracle::check(profile, &short, 1, rate);
    assert!(
        report
            .artifacts
            .iter()
            .all(|hit| hit.kind != ContinuityArtifactKind::DigitalDropout),
        "{report:?}"
    );
    let pcm = audio_with_gap(rate, length);
    let report = ContinuityOracle::check(profile, &pcm, 1, rate);
    let gap = matching(&report, ContinuityArtifactKind::DigitalDropout, SEAM, 0);
    assert!((gap.duration_ms - number(length) * 1_000.0 / f64::from(rate)).abs() < 1e-9);
    assert!(gap.rms_before > 0.17 && gap.rms_after > 0.17);
}

#[kithara::test]
fn two_ms_dropout_in_one_channel_uses_strict_silence_amplitude() {
    let mut pcm: Vec<_> = audio_with_gap(RATE, 0)
        .into_iter()
        .flat_map(|sample| [sample, sample])
        .collect();
    for value in [-0.5e-7, 0.0, 1e-7] {
        for frame in pcm.chunks_exact_mut(2).skip(SEAM).take(96) {
            frame[1] = value;
        }
        let report = ContinuityOracle::check(STREAMING, &pcm, 2, RATE);
        if value.abs() < 1e-7 {
            let gap = matching(&report, ContinuityArtifactKind::DigitalDropout, SEAM, 1);
            assert!((gap.duration_ms - 2.0).abs() < 1e-9);
            assert_eq!(report.artifacts.len(), 1);
        } else {
            report.assert_clean("silence threshold");
        }
    }
}

#[kithara::test]
fn one_sample_at_the_silence_limit_splits_two_short_runs() {
    let mut pcm = vec![0.03125; 2 * CONTEXT + 95];
    pcm[CONTEXT..CONTEXT + 95].fill(-0.5e-7);
    for limit in [-1e-7, 1e-7] {
        pcm[CONTEXT + 47] = limit;
        ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("two 47-frame runs");
    }
    pcm[CONTEXT + 47] = 0.0;
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    let gap = matching(&report, ContinuityArtifactKind::DigitalDropout, CONTEXT, 0);
    assert_eq!(report.artifacts.len(), 1);
    assert!((gap.magnitude - f64::from(0.5e-7_f32)).abs() < f64::EPSILON);
    assert!((gap.duration_ms - 95.0 / 48.0).abs() < 1e-9);
}

#[kithara::test]
fn report_orders_simultaneous_and_staggered_dropouts_by_frame_then_channel() {
    let mut pcm = vec![0.03125; 3 * (2 * CONTEXT + 144)];
    for (channel, start) in [(0, CONTEXT + 72), (1, CONTEXT + 72), (2, CONTEXT)] {
        for frame in pcm.chunks_exact_mut(3).skip(start).take(72) {
            frame[channel] = 0.0;
        }
    }
    let report = ContinuityOracle::check(STREAMING, &pcm, 3, RATE);
    let hits: Vec<_> = report
        .artifacts
        .iter()
        .map(|hit| (hit.frame, hit.channel, hit.kind))
        .collect();
    let gap = ContinuityArtifactKind::DigitalDropout;
    assert_eq!(
        hits,
        [
            (CONTEXT, 2, gap),
            (CONTEXT + 72, 0, gap),
            (CONTEXT + 72, 1, gap)
        ]
    );
}

#[kithara::test]
fn dropout_needs_two_complete_active_windows() {
    let mut pcm = vec![0.017_782_8; 2 * CONTEXT + 48];
    pcm[CONTEXT..CONTEXT + 48].fill(0.0);
    let report = ContinuityOracle::check(STRICT, &pcm, 1, RATE);
    matching(&report, ContinuityArtifactKind::DigitalDropout, CONTEXT, 0);
    for clipped in [
        &pcm[1..],
        &pcm[..pcm.len() - 1],
        &pcm[..CONTEXT + 48],
        &pcm[CONTEXT..],
    ] {
        ContinuityOracle::check(STRICT, clipped, 1, RATE).assert_clean("missing context");
    }
    for start in [0, CONTEXT + 48] {
        let mut quiet = pcm.clone();
        quiet[start..start + CONTEXT].fill(0.017_782_79);
        ContinuityOracle::check(STRICT, &quiet, 1, RATE).assert_clean("one quiet flank");
    }
}

#[kithara::test]
fn fifty_ms_rest_between_fades_at_minus_45_dbfs_is_clean() {
    let tail = 10_f64.powf(-45.0 / 20.0) * 6_f64.sqrt();
    let mut phrase: Vec<f32> = (0..2 * CONTEXT)
        .map(|frame| {
            let position = number(frame) / number(CONTEXT);
            let gain = if frame < CONTEXT {
                0.5 * (1.0 - position) + tail * position
            } else {
                tail * (2.0 - position)
            };
            (gain * tone(frame, 500.0, RATE)).as_()
        })
        .collect();
    let attack: Vec<_> = phrase.iter().rev().copied().collect();
    phrase.resize(phrase.len() + 2_400, 0.0);
    phrase.extend(attack);
    ContinuityOracle::check(STRICT, &phrase, 1, RATE).assert_clean("musical rest");
}

#[kithara::test]
#[case::cd(44_100)]
#[case::studio(RATE)]
fn bass_sweep_and_percussion_are_continuous(#[case] rate: u32) {
    let frames = 2 * SEAM;
    let amplitude = 10_f64.powf(-6.0 / 20.0);
    let bass: Vec<f32> = (0..frames)
        .map(|frame| (amplitude * tone(frame, 40.0, rate)).as_())
        .collect();
    let sweep: Vec<f32> = (0..frames)
        .map(|frame| {
            let hz = 20.0 + 0.5 * (20_000.0 - 20.0) * number(frame) / number(frames);
            (0.5 * tone(frame, hz, rate)).as_()
        })
        .collect();
    let hit: Vec<f32> = (0..frames)
        .map(|frame| {
            let time = number(frame) / f64::from(rate);
            let gain = (time * 1_000.0).min(1.0) * (-80.0 * time).exp();
            (gain * tone(frame, 8_000.0, rate)).as_()
        })
        .collect();
    for (label, pcm) in [("bass", bass), ("sweep", sweep), ("percussion", hit)] {
        ContinuityOracle::check(STRICT, &pcm, 1, rate).assert_clean(label);
    }
}

#[kithara::test(native)]
#[should_panic(expected = "empty PCM capture")]
fn empty_capture_cannot_pass_as_clean() {
    ContinuityOracle::check(STRICT, &[], 1, RATE).assert_clean("empty");
}

#[kithara::test(native)]
#[should_panic(expected = "invalid PCM format")]
fn zero_channels_are_rejected_before_frame_alignment() {
    ContinuityOracle::check(STRICT, &[0.0], 0, RATE).assert_clean("zero channels");
}

#[kithara::test(native)]
#[should_panic(expected = "invalid PCM format")]
fn zero_sample_rate_cannot_disable_time_windows() {
    ContinuityOracle::check(STRICT, &[0.0], 1, 0).assert_clean("zero rate");
}

#[kithara::test(native)]
#[should_panic(expected = "empty DC window")]
fn zero_dc_window_is_invalid() {
    let mut config = OracleConfig::from(STRICT);
    config.dc_window_ms = 0;
    ContinuityOracle::check(config, &[0.0], 1, RATE).assert_clean("zero DC window");
}

#[kithara::test(native)]
#[should_panic(expected = "invalid step bound")]
fn infinite_step_floor_cannot_hide_clicks() {
    let mut config = OracleConfig::from(STRICT);
    config.step_floor = f64::INFINITY;
    ContinuityOracle::check(config, &[0.0, 0.5], 1, RATE).assert_clean("infinite floor");
}

#[kithara::test(native)]
#[should_panic(expected = "invalid step bound")]
fn zero_envelope_ratio_is_invalid() {
    let mut config = OracleConfig::from(STRICT);
    config.envelope_ratio = 0.0;
    ContinuityOracle::check(config, &[0.0], 1, RATE).assert_clean("zero ratio");
}

#[kithara::test(native)]
#[should_panic(expected = "partial PCM frame")]
fn partial_frames_cannot_pass_as_clean() {
    ContinuityOracle::check(STRICT, &[0.0; 3], 2, RATE).assert_clean("truncated");
}

#[kithara::test(native)]
#[should_panic(expected = "nonfinite PCM at frame 1, channel 1")]
fn nonfinite_sample_identifies_its_frame_and_channel() {
    ContinuityOracle::check(STRICT, &[0.0, 0.0, 0.0, f32::NAN], 2, RATE).assert_clean("invalid");
}

#[kithara::test(native)]
#[should_panic(expected = "loop wrap: PCM continuity failure (count 1), first ContinuityArtifact")]
fn failure_identifies_the_capture_and_first_defect() {
    let pcm = audio_with_gap(RATE, 96);
    ContinuityOracle::check(STRICT, &pcm, 1, RATE).assert_clean("loop wrap");
}

#[kithara::test]
fn a_period_not_aligned_to_the_dc_window_keeps_impulse_and_offset_edges() {
    let cycle: Vec<_> = [-0.5; 6]
        .into_iter()
        .chain([0.5; 6])
        .chain([-0.5; 7])
        .chain([0.5; 7])
        .collect();
    let pcm: Vec<f32> = (0..960).map(|i| cycle[(i + 2) % cycle.len()]).collect();
    check_carrier(&pcm, 480);
}
