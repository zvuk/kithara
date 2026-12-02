use std::array;

use cochlea_features::{
    Audio as ProbeAudio, ProbeOpts, SegmentOpts, analyze_clipping, analyze_loudness,
    analyze_silence, count_silent_segments, detect_onsets,
};
use kithara::platform::tokio::join;
use kithara_integration_tests::{TestServerHelper, cochlea::percentile_f32};
use kithara_test_fixtures::integration_fixtures::{
    quality_control_a, quality_control_b, quality_control_joined,
};
use num_traits::ToPrimitive;

use super::*;

#[derive(Clone, Copy, Debug)]
struct ChannelMetric {
    peak_step: f32,
    peak_step_frame: usize,
    background_step: f32,
    peak_residual: f32,
    peak_residual_frame: usize,
    background_residual: f32,
}

#[derive(Clone, Copy, Debug, derive_more::Display)]
#[display(
    "ch{channel} switched(step={:.6}@{}, bg={:.6}, residual={:.6}@{}, bg={:.6}) control(step={:.6}, residual={:.6}) excess(step={:.6}@{}, bg={:.6}, residual={:.6}@{}, bg={:.6}) limits(step={step_limit:.6}, residual={residual_limit:.6})",
    switched.peak_step,
    switched.peak_step_frame,
    switched.background_step,
    switched.peak_residual,
    switched.peak_residual_frame,
    switched.background_residual,
    control.peak_step,
    control.peak_residual,
    excess.peak_step,
    excess.peak_step_frame,
    excess.background_step,
    excess.peak_residual,
    excess.peak_residual_frame,
    excess.background_residual,
)]
struct ChannelComparison {
    channel: usize,
    switched: ChannelMetric,
    control: ChannelMetric,
    excess: ChannelMetric,
    step_limit: f32,
    residual_limit: f32,
}

#[derive(Debug)]
struct ContinuityReport {
    channels: Vec<ChannelComparison>,
    failures: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct CochleaMetric {
    silent_buckets: usize,
    onsets: usize,
    clipped_samples: usize,
    true_peak_over_0dbtp: bool,
    leading_silence_ms: f64,
    trailing_silence_ms: f64,
}

#[derive(Debug)]
struct AnalyzedControl {
    render: ControlRender,
    cochlea: CochleaMetric,
}

fn format_channels(channels: &[ChannelComparison]) -> String {
    channels
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

fn channel_metric(samples: &[f32], channel: usize) -> ChannelMetric {
    let channels = usize::from(CHANNELS);
    let frames = samples.len() / channels;
    assert!(frames >= 3, "continuity metric needs at least three frames");
    let omega = sine_omega();
    let recurrence = 2.0 * omega.cos();
    let mut steps = Vec::with_capacity(frames.saturating_sub(1));
    let mut residuals = Vec::with_capacity(frames.saturating_sub(2));
    let mut peak_step = 0.0f32;
    let mut peak_step_frame = 0usize;
    let mut peak_residual = 0.0f32;
    let mut peak_residual_frame = 0usize;

    let sample = |frame: usize| samples[frame * channels + channel];
    for frame in 1..frames {
        let step = (sample(frame) - sample(frame - 1)).abs();
        steps.push(step);
        if step > peak_step {
            peak_step = step;
            peak_step_frame = frame;
        }
        if frame >= 2 {
            let residual =
                (sample(frame) - recurrence * sample(frame - 1) + sample(frame - 2)).abs();
            residuals.push(residual);
            if residual > peak_residual {
                peak_residual = residual;
                peak_residual_frame = frame;
            }
        }
    }

    ChannelMetric {
        peak_step,
        peak_step_frame,
        background_step: percentile_f32(&mut steps, 999, 1_000),
        peak_residual,
        peak_residual_frame,
        background_residual: percentile_f32(&mut residuals, 999, 1_000),
    }
}

/// How far the switched render sits above the closest legitimate rendering of
/// the same source frames, per frame.
///
/// A switch spends the window's first blocks on the source variant and the
/// rest on the destination one, so one control is the right baseline for one
/// part of it and the wrong one for the other. Measured against the source
/// control alone, every artefact belonging to the destination codec reads as
/// something the switch added: `aac-high-to-aac-low` failed on the residual
/// its destination carries at frame 41404, which the `aac-low` control carries
/// in the same place without any switch happening.
///
/// Splicing the two controls at the applied frame would fix the baseline and
/// break the measurement: the splice is a cut between two independently
/// decoded streams, so the baseline gains a discontinuity of its own exactly
/// where the switch is, and a baseline that jumps there subtracts away the
/// jump the test exists to catch.
///
/// So the switched render is asked to resemble *one of* the legitimate
/// renderings at each frame, whichever is closer. A clean switch tracks the
/// source, then the destination. A click resembles neither, and the minimum
/// stays large.
fn time_aligned_excess_metric(
    switched: &[f32],
    controls: &[&[f32]],
    channel: usize,
) -> ChannelMetric {
    let channels = usize::from(CHANNELS);
    let frames = switched.len() / channels;
    let omega = sine_omega();
    let recurrence = 2.0 * omega.cos();
    let mut steps = Vec::with_capacity(frames.saturating_sub(1));
    let mut residuals = Vec::with_capacity(frames.saturating_sub(2));
    let mut peak_step = 0.0f32;
    let mut peak_step_frame = 0usize;
    let mut peak_residual = 0.0f32;
    let mut peak_residual_frame = 0usize;
    let switched_sample = |frame: usize| switched[frame * channels + channel];
    let control_sample = |control: &[f32], frame: usize| control[frame * channels + channel];

    for frame in 1..frames {
        let switched_step = (switched_sample(frame) - switched_sample(frame - 1)).abs();
        let excess_step = controls
            .iter()
            .map(|control| {
                let control_step =
                    (control_sample(control, frame) - control_sample(control, frame - 1)).abs();
                (switched_step - control_step).max(0.0)
            })
            .fold(f32::INFINITY, f32::min);
        steps.push(excess_step);
        if excess_step > peak_step {
            peak_step = excess_step;
            peak_step_frame = frame;
        }
        if frame >= 2 {
            let switched_residual = (switched_sample(frame)
                - recurrence * switched_sample(frame - 1)
                + switched_sample(frame - 2))
            .abs();
            let excess_residual = controls
                .iter()
                .map(|control| {
                    let control_residual = (control_sample(control, frame)
                        - recurrence * control_sample(control, frame - 1)
                        + control_sample(control, frame - 2))
                    .abs();
                    (switched_residual - control_residual).max(0.0)
                })
                .fold(f32::INFINITY, f32::min);
            residuals.push(excess_residual);
            if excess_residual > peak_residual {
                peak_residual = excess_residual;
                peak_residual_frame = frame;
            }
        }
    }

    ChannelMetric {
        peak_step,
        peak_step_frame,
        background_step: percentile_f32(&mut steps, 999, 1_000),
        peak_residual,
        peak_residual_frame,
        background_residual: percentile_f32(&mut residuals, 999, 1_000),
    }
}

/// `controls` are the renderings the switch is allowed to resemble: the
/// variant it starts on and the one it ends on. The first is also the one the
/// report names, because it is the one the switch was captured against.
fn primary_continuity_report(switched: &[f32], controls: &[&[f32]]) -> ContinuityReport {
    for control in controls {
        assert_eq!(
            switched.len(),
            control.len(),
            "switch and time-aligned control renders must have equal lengths",
        );
    }
    let reference = controls.first().expect("at least one legitimate rendering");
    let mut channels = Vec::with_capacity(usize::from(CHANNELS));
    let mut failures = Vec::new();
    for channel in 0..usize::from(CHANNELS) {
        let switched_metric = channel_metric(switched, channel);
        let control_metric = channel_metric(reference, channel);
        let excess = time_aligned_excess_metric(switched, controls, channel);
        let step_limit = excess.background_step.mul_add(ORACLE_RATIO, ORACLE_SLACK);
        let residual_limit = excess
            .background_residual
            .mul_add(ORACLE_RATIO, ORACLE_SLACK);
        if excess.peak_step > step_limit {
            failures.push(format!(
                "channel {channel} sample-step excess {:.6} at frame {} exceeds time-aligned control limit {:.6}",
                excess.peak_step, excess.peak_step_frame, step_limit,
            ));
        }
        if excess.peak_residual > residual_limit {
            failures.push(format!(
                "channel {channel} phase-residual excess {:.6} at frame {} exceeds time-aligned control limit {:.6}",
                excess.peak_residual,
                excess.peak_residual_frame,
                residual_limit,
            ));
        }
        channels.push(ChannelComparison {
            channel,
            switched: switched_metric,
            control: control_metric,
            excess,
            step_limit,
            residual_limit,
        });
    }
    ContinuityReport { channels, failures }
}

/// The metric plus the onset times behind its count. A bare count says a switch
/// grew an onset but not where, and "where" is the whole diagnosis: at the
/// splice it is the join, spread through the tail it is the destination decoder
/// started mid-stream.
fn measure_cochlea(samples: &[f32]) -> (CochleaMetric, Vec<f64>) {
    let audio = ProbeAudio {
        samples: samples.to_vec(),
        channels: CHANNELS,
        sample_rate: SAMPLE_RATE,
    };
    let loudness = analyze_loudness(&audio);
    let clipping = analyze_clipping(&audio, loudness.true_peak_dbtp);
    let silence = analyze_silence(
        &audio.mono(),
        SAMPLE_RATE,
        ProbeOpts::default().silence_floor_dbfs,
    );
    let onsets = detect_onsets(&audio);
    let opts = SegmentOpts::default().with_window_ms(COCHLEA_WINDOW_MS);
    let silent_buckets = count_silent_segments(&audio, &opts);
    let metric = CochleaMetric {
        silent_buckets,
        onsets: onsets.count,
        clipped_samples: clipping.clipped_samples,
        true_peak_over_0dbtp: clipping.true_peak_over_0dbtp,
        leading_silence_ms: silence.leading_ms,
        trailing_silence_ms: silence.trailing_ms,
    };
    (metric, onsets.times_ms)
}

#[kithara::test(native, flash(false), timeout(Long))]
fn focused_measurements_match_full_cochlea(quality_control_a: Vec<f32>) {
    let audio = ProbeAudio {
        samples: quality_control_a.clone(),
        channels: CHANNELS,
        sample_rate: SAMPLE_RATE,
    };
    let original = cochlea_features::probe(&audio, &ProbeOpts::default());
    let timeline = cochlea_features::segment_timeline(
        &audio,
        &SegmentOpts::default().with_window_ms(COCHLEA_WINDOW_MS),
    );
    let (actual, onsets) = measure_cochlea(&quality_control_a);
    assert_eq!(
        (
            actual.silent_buckets,
            actual.onsets,
            actual.clipped_samples,
            actual.true_peak_over_0dbtp,
            actual.leading_silence_ms.to_bits(),
            actual.trailing_silence_ms.to_bits(),
        ),
        (
            timeline
                .segments
                .iter()
                .filter(|segment| segment.silent)
                .count(),
            original.onsets.count,
            original.clipping.clipped_samples,
            original.clipping.true_peak_over_0dbtp,
            original.silence.leading_ms.to_bits(),
            original.silence.trailing_ms.to_bits(),
        ),
    );
    assert_eq!(
        onsets
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        original
            .onsets
            .times_ms
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
    );
}

fn cochlea_failures(
    switched: &[f32],
    source: CochleaMetric,
    destination: CochleaMetric,
) -> Vec<String> {
    let (switched, switched_onsets_ms) = measure_cochlea(switched);
    let silent_limit = source.silent_buckets.max(destination.silent_buckets);
    let onset_limit = source.onsets.max(destination.onsets);
    let clipped_limit = source.clipped_samples.max(destination.clipped_samples);
    let mut failures = Vec::new();
    if switched.silent_buckets > silent_limit {
        failures.push(format!(
            "Cochlea found extra silent buckets: switched={}, source={}, destination={}",
            switched.silent_buckets, source.silent_buckets, destination.silent_buckets,
        ));
    }
    if switched.onsets > onset_limit {
        failures.push(format!(
            "Cochlea found extra onsets: switched={}, source={}, destination={}, switched_onsets_ms={switched_onsets_ms:?}",
            switched.onsets, source.onsets, destination.onsets,
        ));
    }
    if switched.clipped_samples > clipped_limit {
        failures.push(format!(
            "Cochlea found extra clipped samples: switched={}, source={}, destination={}",
            switched.clipped_samples, source.clipped_samples, destination.clipped_samples,
        ));
    }
    if switched.true_peak_over_0dbtp
        && !source.true_peak_over_0dbtp
        && !destination.true_peak_over_0dbtp
    {
        failures.push("Cochlea found a switch-only true-peak over 0 dBTP".to_owned());
    }
    let leading_limit = source
        .leading_silence_ms
        .max(destination.leading_silence_ms);
    if switched.leading_silence_ms > leading_limit {
        failures.push(format!(
            "Cochlea found extra leading silence: switched={:.3}ms, source={:.3}ms, destination={:.3}ms",
            switched.leading_silence_ms,
            source.leading_silence_ms,
            destination.leading_silence_ms,
        ));
    }
    let trailing_limit = source
        .trailing_silence_ms
        .max(destination.trailing_silence_ms);
    if switched.trailing_silence_ms > trailing_limit {
        failures.push(format!(
            "Cochlea found extra trailing silence: switched={:.3}ms, source={:.3}ms, destination={:.3}ms",
            switched.trailing_silence_ms,
            source.trailing_silence_ms,
            destination.trailing_silence_ms,
        ));
    }
    failures
}

/// Whether the variant this control was rendered from reproduces its source
/// sample for sample. Only a lossless one can be asked to be a clean sine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coding {
    Lossless,
    Lossy,
}

/// The no-switch control is a valid baseline for the switch it is compared to.
///
/// The phase-residual purity check applies to the lossless variant only, and
/// there without slack. On a lossy variant it does not measure the player: the
/// residual it reads is the codec's, and reading it against the codec's own
/// noise floor ranks the variants backwards. Measured on this fixture:
///
/// | control | peak residual | background | peak/background |
/// |---|---|---|---|
/// | flac | 0.0000396 | 0.0000394 | 1.006 |
/// | aac-high | 0.0060838 | 0.0038675 | 1.573 |
/// | aac-low | 0.0038214 | 0.0001460 | 26.2 |
///
/// `aac-high` carries the largest absolute residual of the three and passed,
/// because the limit scales with its own noise; `aac-low` carries a smaller one
/// and failed, because its floor is low and its artefact is isolated. An oracle
/// that passes the noisier signal and fails the quieter one is not reading the
/// property it names — and `flac`, the same player and the same capture frame,
/// is clean to within 0.6% of its own floor, which is what says the player adds
/// nothing. What a lossy control still must not do is step: a click is the
/// player's to cause, and that check stays.
///
/// The test's own question is unaffected. It asks whether a switch adds a
/// discontinuity *over* the no-switch control, and
/// [`time_aligned_excess_metric`] subtracts the codec by construction.
fn assert_clean_control(control: &[f32], label: &str, coding: Coding) -> (CochleaMetric, Vec<f64>) {
    let (cochlea, onsets_ms) = measure_cochlea(control);
    assert_eq!(
        cochlea.silent_buckets, 0,
        "{label} no-switch control is not a valid baseline: {} silent Cochlea buckets",
        cochlea.silent_buckets,
    );
    assert!(
        cochlea.leading_silence_ms <= COCHLEA_WINDOW_MS,
        "{label} no-switch control has {:.3}ms leading silence",
        cochlea.leading_silence_ms,
    );
    assert!(
        cochlea.trailing_silence_ms <= COCHLEA_WINDOW_MS,
        "{label} no-switch control has {:.3}ms trailing silence",
        cochlea.trailing_silence_ms,
    );

    let mut failures = Vec::new();
    let mut metrics = Vec::with_capacity(usize::from(CHANNELS));
    for channel in 0..usize::from(CHANNELS) {
        let metric = channel_metric(control, channel);
        let step_limit = metric.background_step.mul_add(ORACLE_RATIO, ORACLE_SLACK);
        if metric.peak_step > step_limit {
            failures.push(format!(
                "channel {channel} sample step {:.6} at frame {} exceeds standalone control limit {:.6}",
                metric.peak_step, metric.peak_step_frame, step_limit,
            ));
        }
        // No slack: a lossless control reproduces its source, so its peak sits
        // on its own floor (1.006x measured) and the slack term — 13x that
        // floor — would be the whole limit, admitting any click it exists to
        // catch.
        if coding == Coding::Lossless {
            let residual_limit = metric.background_residual * ORACLE_RATIO;
            if metric.peak_residual > residual_limit {
                failures.push(format!(
                    "channel {channel} phase residual {:.6} at frame {} exceeds lossless control limit {:.6}",
                    metric.peak_residual, metric.peak_residual_frame, residual_limit,
                ));
            }
        }
        metrics.push(metric);
    }
    assert!(
        failures.is_empty(),
        "{label} no-switch control contains a PCM discontinuity:\n{}\nmetrics={metrics:?}",
        failures.join("\n"),
    );
    (cochlea, onsets_ms)
}

fn sine_omega() -> f32 {
    std::f32::consts::TAU * SINE_HZ.to_f32().expect("fixture frequency fits f32")
        / SAMPLE_RATE.to_f32().expect("fixture sample rate fits f32")
}

#[kithara::test]
#[case::positive_rising(0.4, 17)]
#[case::negative_falling(-0.4, 42)]
fn quality_switch_oracle_rejects_an_injected_single_sample_click(
    quality_control_a: Vec<f32>,
    #[case] click_delta: f32,
    #[case] phase_offset: usize,
) {
    let frames = usize::try_from(SAMPLE_RATE)
        .expect("fixture sample rate fits usize")
        .saturating_mul(2);
    let control = quality_control_a;
    let mut clicked = control.clone();
    let click_frame = frames / 2 + phase_offset;
    for channel in 0..usize::from(CHANNELS) {
        clicked[click_frame * usize::from(CHANNELS) + channel] += click_delta;
    }

    let report = primary_continuity_report(&clicked, &[&control]);
    assert!(
        report.channels.iter().all(|channel| {
            channel.excess.peak_step > channel.step_limit
                || channel.excess.peak_residual > channel.residual_limit
        }),
        "the production oracle must reject a calibrated {click_delta:+.1} one-sample click on every channel: {}",
        format_channels(&report.channels),
    );
}

/// A clean codec handoff may legitimately follow either rendering at each frame.
#[kithara::test]
fn the_two_baseline_oracle_accepts_a_clean_join(
    quality_control_a: Vec<f32>,
    quality_control_b: Vec<f32>,
    quality_control_joined: Vec<f32>,
) {
    let control_a = quality_control_a;
    let control_b = quality_control_b;
    let switched = quality_control_joined;

    let report = primary_continuity_report(&switched, &[&control_a, &control_b]);
    assert!(
        report.failures.is_empty(),
        "the two-baseline oracle must accept a clean join: {}",
        format_channels(&report.channels),
    );
}

/// Offering two baselines must not license a switch to resemble neither rendering.
#[kithara::test]
fn the_two_baseline_oracle_still_rejects_a_click_at_the_join(
    quality_control_a: Vec<f32>,
    quality_control_b: Vec<f32>,
    quality_control_joined: Vec<f32>,
) {
    let frames = usize::try_from(SAMPLE_RATE)
        .expect("fixture sample rate fits usize")
        .saturating_mul(2);
    let midpoint = frames / 2;
    let control_a = quality_control_a;
    let control_b = quality_control_b;
    let mut switched = quality_control_joined;
    for channel in 0..usize::from(CHANNELS) {
        switched[midpoint * usize::from(CHANNELS) + channel] += 0.4;
    }

    let report = primary_continuity_report(&switched, &[&control_a, &control_b]);
    assert!(
        report.channels.iter().all(|channel| {
            channel.excess.peak_step > channel.step_limit
                || channel.excess.peak_residual > channel.residual_limit
        }),
        "the two-baseline oracle must reject a one-sample click on every channel: {}",
        format_channels(&report.channels),
    );
}

#[kithara::test(
    tokio,
    multi_thread,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(3)
)]
#[case::symphonia_pair_0(platform = not(android), DecoderBackend::Symphonia, 0..2)]
#[case::symphonia_pair_1(platform = not(android), DecoderBackend::Symphonia, 2..4)]
#[case::symphonia_pair_2(platform = not(android), DecoderBackend::Symphonia, 4..6)]
#[case::android_pair_0(platform = android, DecoderBackend::default(), 0..2)]
#[case::android_pair_1(platform = android, DecoderBackend::default(), 2..4)]
#[case::android_pair_2(platform = android, DecoderBackend::default(), 4..6)]
#[case::apple_pair_0(platform = apple, DecoderBackend::Apple, 0..2)]
#[case::apple_pair_1(platform = apple, DecoderBackend::Apple, 2..4)]
#[case::apple_pair_2(platform = apple, DecoderBackend::Apple, 4..6)]
async fn manual_quality_switches_match_time_aligned_no_switch_pcm(
    #[case] backend: DecoderBackend,
    #[case] transitions: std::ops::Range<usize>,
) {
    let server = TestServerHelper::new().await;
    let created = server
        .create_hls(fixture())
        .await
        .expect("create phase-aligned quality-switch fixture");
    let master_url = created.master_url();
    let mut failures = Vec::new();

    // The references wait on decode rather than on a clock, so they render
    // side by side; each switch plays in real time beside one other.
    let (aac_low, aac_high, flac) = join!(
        render_no_switch_control(&master_url, AAC_LOW, backend, "aac-low-no-switch-control"),
        render_no_switch_control(&master_url, AAC_HIGH, backend, "aac-high-no-switch-control"),
        render_no_switch_control(&master_url, FLAC, backend, "flac-no-switch-control"),
    );
    let mut controls: [Option<AnalyzedControl>; 3] = array::from_fn(|_| None);
    for (control_label, variant, control) in [
        ("aac-low-no-switch-control", AAC_LOW, aac_low),
        ("aac-high-no-switch-control", AAC_HIGH, aac_high),
        ("flac-no-switch-control", FLAC, flac),
    ] {
        let coding = if variant == FLAC {
            Coding::Lossless
        } else {
            Coding::Lossy
        };
        let (cochlea, onsets_ms) = assert_clean_control(&control.samples, control_label, coding);
        if let Some(reference) = controls.iter().flatten().next() {
            assert_eq!(
                control.capture_frame, reference.render.capture_frame,
                "all no-switch controls must capture the same source frame: {control_label}={}, reference={}",
                control.capture_frame, reference.render.capture_frame,
            );
        }
        println!(
            "QUALITY_SWITCH_CONTROL variant={variant} backend={backend:?} capture_source_frame={} frames={} onsets_ms={onsets_ms:?}",
            control.capture_frame,
            control.samples.len() / usize::from(CHANNELS),
        );
        controls[variant] = Some(AnalyzedControl {
            render: control,
            cochlea,
        });
    }

    for &[first, second] in TRANSITIONS[transitions].as_chunks::<2>().0 {
        let (first_switched, second_switched) = join!(
            render_switch(&master_url, first, backend),
            render_switch(&master_url, second, backend),
        );
        for (transition, switched) in [(first, first_switched), (second, second_switched)] {
            let frames = switched.samples.len() / usize::from(CHANNELS);
            let source_control = controls[transition.from]
                .as_ref()
                .expect("source variant control must exist");
            let destination_control = controls[transition.to]
                .as_ref()
                .expect("destination variant control must exist");
            assert_eq!(
                switched.capture_frame, source_control.render.capture_frame,
                "{} switch and source control must capture the exact same source frame: switched={}, control={}",
                transition.label, switched.capture_frame, source_control.render.capture_frame,
            );

            let primary = primary_continuity_report(
                &switched.samples,
                &[
                    &source_control.render.samples,
                    &destination_control.render.samples,
                ],
            );
            let cochlea = cochlea_failures(
                &switched.samples,
                source_control.cochlea,
                destination_control.cochlea,
            );
            println!(
                "QUALITY_SWITCH_CONTINUITY transition={} backend={backend:?} capture_source_frame={} applied_frame={} target_decoder_frame={} frames={} channels={} cochlea_failures={cochlea:?}",
                transition.label,
                switched.capture_frame,
                switched.applied_frame,
                switched.target_decoder_frame,
                frames,
                format_channels(&primary.channels),
            );
            failures.extend(
                primary
                    .failures
                    .into_iter()
                    .chain(cochlea)
                    .map(|failure| format!("{}: {failure}", transition.label)),
            );
        }
    }

    assert!(
        failures.is_empty(),
        "quality switches added PCM discontinuities for backend {backend:?}:\n{}",
        failures.join("\n"),
    );
}
