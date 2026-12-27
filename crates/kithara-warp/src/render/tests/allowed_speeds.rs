//! Retained analytic corpus v1: stereo 880 Hz, amplitude 0.25, phase zero,
//! sampled at the fixture spec. Source frame zero is the signal origin.
//! No encoded file, random seed, network input, or detector estimate sets the
//! expected pitch. Output coordinates exclude priming; analysis starts after
//! the reported output latency plus one second and measures the next second.
//!
//! Rates include the effective extrema, unity, and the retained product rates
//! 0.8, 0.94, 1.07, 1.08, 1.2, and 1.25. Keylock needs support; masked
//! controls use the declared vinyl or Identity law. Pitch tolerance is five
//! cents, source-coordinate tolerance is 1e-6 frame, and drain must stop.

use kithara_signal::{AudioChunk, AudioChunkInfo};
use kithara_stretch::{BackendCapabilities, StretchKind};
use kithara_sync::SpeedCurve;
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{chunk, exact::mapped_signal, fixtures::WarpRenderer, renderer, spec};
use crate::{Pitch, WarpConfig, WarpControls};

const TONE_HZ: f64 = 880.0;
const PITCH_CENTS: f64 = 5.0;

fn frame_f64(frame: usize) -> f64 {
    frame.to_f64().expect("fixture frame fits f64")
}

fn tone(frame: u64) -> f32 {
    let phase =
        frame.to_f64().expect("fixture source frame fits f64") * TONE_HZ * std::f64::consts::TAU
            / f64::from(spec().sample_rate.get());
    (0.25 * phase.sin()).to_f32().expect("bounded tone")
}

fn position(output: &AudioChunk, frame: usize) -> f64 {
    let (numerator, denominator) = output
        .meta
        .source_span
        .expect("output source span")
        .source_ratio_at(u64::try_from(frame).expect("output offset"))
        .expect("covered output boundary");
    numerator.to_f64().expect("fixture numerator fits f64")
        / denominator
            .get()
            .to_f64()
            .expect("fixture denominator fits f64")
}

fn assert_span(output: &AudioChunk, at: usize, speed: f64) {
    let span = output.meta.source_span.expect("mapped output");
    for frame in 0..=output.frames() {
        let expected = frame_f64(at + frame) * speed;
        assert!(
            (position(output, frame) - expected).abs() < 1e-6,
            "output {}: source {} vs {expected}",
            at + frame,
            position(output, frame)
        );
    }
    assert_eq!(output.meta.timestamp, span.position_at(0).expect("start"));
    assert_eq!(
        output.meta.end_timestamp,
        span.position_at(u64::try_from(output.frames()).expect("frames"))
            .expect("end")
    );
    assert_eq!(output.meta.source_revision, 7);
    assert!(output.samples.iter().all(|sample| sample.is_finite()));
}

/// Linear interpolation of rising zero crossings measures the period without
/// an FFT-bin tolerance. Silence and windows with fewer than eight periods fail.
fn pitch_cents(mono: &[f32], expected_hz: f64) -> f64 {
    let crossings: Vec<f64> = mono
        .windows(2)
        .enumerate()
        .filter(|(_, pair)| pair[0] <= 0.0 && pair[1] > 0.0)
        .map(|(frame, pair)| frame_f64(frame) - f64::from(pair[0]) / f64::from(pair[1] - pair[0]))
        .collect();
    assert!(crossings.len() >= 9, "tonal window needs eight periods");
    let first = crossings.first().expect("first crossing");
    let last = crossings.last().expect("last crossing");
    let measured =
        frame_f64(crossings.len() - 1) * f64::from(spec().sample_rate.get()) / (last - first);
    let energy = mono
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>()
        / frame_f64(mono.len());
    assert!(energy.sqrt() > 0.01, "tonal output must be audible");
    1200.0 * (measured / expected_hz).log2()
}

#[kithara::hang_watchdog]
fn capture(
    fx: &mut WarpRenderer,
    speed: f64,
    frames: usize,
    signal: impl Fn(u64) -> f32 + Copy,
) -> Vec<f32> {
    let mut source = 0;
    let mut mono = Vec::with_capacity(frames);
    let mut quantum = 0;
    while mono.len() < frames {
        hang_tick!();
        let budget = [127, 480, 257][quantum % 3].min(frames - mono.len());
        let output = mapped_signal(fx, &mut source, budget, signal);
        assert!(output.frames() > 0 && output.frames() <= budget);
        assert_span(&output, mono.len(), speed);
        mono.extend(
            output
                .samples
                .as_chunks::<2>()
                .0
                .iter()
                .map(|frame| frame[0]),
        );
        quantum += 1;
        hang_reset!();
    }
    mono
}

#[kithara::test(timeout(Heavy))]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
#[case::glide(StretchKind::Glide; cfg(feature = "stretch-glide"))]
#[case::identity(StretchKind::Identity; cfg(feature = "stretch-identity"))]
fn admitted_rates_keep_pitch_and_exact_source_spans(#[case] backend: StretchKind) {
    let mut probe = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .build(),
    );
    probe.prepare(spec());
    let capabilities = probe
        .engine
        .as_ref()
        .expect("compiled backend")
        .capabilities();
    let envelope = capabilities.rate_envelope();
    let minimum = envelope
        .min_source_frames_per_output()
        .to_f32()
        .expect("minimum rate");
    let maximum = envelope
        .max_source_frames_per_output()
        .to_f32()
        .expect("maximum rate");
    assert_eq!(capabilities.functions(), backend.capabilities());
    for requested in [minimum, 0.8, 0.94, 1.0, 1.07, 1.08, 1.2, 1.25, maximum] {
        for keylock in [false, true] {
            let pitch = if keylock {
                Pitch::HELD
            } else {
                Pitch::default()
            };
            let mut fx = renderer(
                &WarpConfig::builder()
                    .backend(backend)
                    .speed(requested)
                    .controls(WarpControls::builder().pitch(pitch).build())
                    .build(),
            );
            let latency = fx
                .prepare_engine_latency(spec())
                .expect("prepared latency")
                .get();
            let speed = if backend.capabilities().contains(BackendCapabilities::RATE) {
                f64::from(requested)
            } else {
                1.0
            };
            let held = keylock
                && backend
                    .capabilities()
                    .contains(BackendCapabilities::KEYLOCK);
            let second = usize::try_from(spec().sample_rate.get()).expect("sample rate");
            let start = latency + second;
            let mono = capture(&mut fx, speed, start + second, tone);
            let cents = pitch_cents(&mono[start..], TONE_HZ * if held { 1.0 } else { speed });
            assert!(
                cents.abs() <= PITCH_CENTS,
                "{backend:?}, requested={requested}, keylock={keylock}, latency={latency}: {cents} cents"
            );
        }
    }
}

#[kithara::test]
fn five_cent_oracle_rejects_a_six_cent_error_and_an_octave() {
    let frames = usize::try_from(spec().sample_rate.get()).expect("sample rate");
    let shifted = |cents: f64| -> Vec<f32> {
        (0..frames)
            .map(|frame| {
                let phase =
                    frame_f64(frame) * TONE_HZ * (cents / 1200.0).exp2() * std::f64::consts::TAU
                        / f64::from(spec().sample_rate.get());
                (0.25 * phase.sin()).to_f32().expect("bounded tone")
            })
            .collect()
    };
    assert!(pitch_cents(&shifted(0.0), TONE_HZ).abs() < 0.01);
    for cents in [-1200.0, -6.0, 6.0, 1200.0] {
        assert!(pitch_cents(&shifted(cents), TONE_HZ).abs() > PITCH_CENTS);
    }
}

#[kithara::test(timeout(Heavy))]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
#[case::glide(StretchKind::Glide; cfg(feature = "stretch-glide"))]
fn admitted_extrema_keep_transients_on_the_source_clock(#[case] backend: StretchKind) {
    let second = usize::try_from(spec().sample_rate.get()).expect("sample rate");
    for requested in [0.05_f32, 0.75, 1.0, 1.25, 4.0] {
        for keylock in [false, true] {
            let pitch = if keylock {
                Pitch::HELD
            } else {
                Pitch::default()
            };
            let mut fx = renderer(
                &WarpConfig::builder()
                    .backend(backend)
                    .speed(requested)
                    .controls(WarpControls::builder().pitch(pitch).build())
                    .build(),
            );
            let latency = fx
                .prepare_engine_latency(spec())
                .expect("prepared latency")
                .get();
            let speed = f64::from(requested);
            let target = latency + second;
            let source_frame = (frame_f64(target) * speed)
                .round()
                .to_u64()
                .expect("attack frame");
            let expected = source_frame.to_f64().expect("attack frame fits f64") / speed;
            let mono = capture(&mut fx, speed, target + second, |frame| {
                if frame == source_frame { 1.0 } else { 0.0 }
            });
            let (peak, amplitude) = mono
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                .expect("output attack");
            assert!(amplitude.abs() > 0.001, "{backend:?}: attack must survive");
            let held = keylock
                && backend
                    .capabilities()
                    .contains(BackendCapabilities::KEYLOCK);
            let tolerance = if held { 0.015 * frame_f64(second) } else { 1.0 };
            assert!(
                (frame_f64(peak) - expected).abs() <= tolerance,
                "{backend:?}, speed={requested}, keylock={keylock}, latency={latency}: attack {peak} vs {expected}"
            );
        }
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn leaving_unity_does_not_repeat_an_attack_at_the_old_speed(#[case] backend: StretchKind) {
    const ATTACK: u64 = 4096;
    const AUDIBLE: f32 = 0.06;

    let tolerance = 0.015 * f64::from(spec().sample_rate.get());
    for speed in [0.8_f32, 1.25, 4.0] {
        let mut fx = renderer(
            &WarpConfig::builder()
                .backend(backend)
                .controls(WarpControls::builder().pitch(Pitch::HELD).build())
                .build(),
        );
        let mut source = 0;
        let lead = mapped_signal(&mut fx, &mut source, 512, |_| 0.0);
        assert_eq!(lead.frames(), 512);
        fx.set_speed(SpeedCurve::Constant(speed), 1).expect("step");
        let expected = ATTACK.to_f64().expect("attack frame") / f64::from(speed);
        let mut heard = false;
        for block in 0..48 {
            let output = mapped_signal(&mut fx, &mut source, 128, |frame| {
                if frame == 512 + ATTACK { 1.0 } else { 0.0 }
            });
            assert_eq!(output.frames(), 128);
            for (offset, sample) in output.samples.iter().step_by(2).enumerate() {
                if sample.abs() >= AUDIBLE {
                    heard = true;
                    let frame = block * 128 + offset;
                    assert!(
                        (frame_f64(frame) - expected).abs() <= tolerance,
                        "{backend:?} at {speed}: attack {frame} vs {expected}"
                    );
                }
            }
        }
        assert!(heard, "{backend:?} at {speed}: missing attack");
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn minimum_rate_step_drops_the_unity_copy_before_the_attack(#[case] backend: StretchKind) {
    const ATTACK: u64 = 64;
    const SPEED: f32 = 0.05;
    const QUANTUM: usize = 4096;
    const AUDIBLE: f32 = 0.06;

    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .build();
    let mut fx = renderer(&config);
    let mut source = 0;
    let lead = mapped_signal(&mut fx, &mut source, 512, |_| 0.0);
    assert_eq!(lead.frames(), 512);
    fx.set_speed(SpeedCurve::Constant(SPEED), 1).expect("step");
    let output = mapped_signal(&mut fx, &mut source, QUANTUM, |frame| {
        if frame == 512 + ATTACK { 1.0 } else { 0.0 }
    });
    let mut steady = renderer(&config.starting_at(SPEED, config.controls()));
    let reference = mapped_signal(&mut steady, &mut 0, QUANTUM, |frame| {
        if frame == ATTACK { 1.0 } else { 0.0 }
    });
    assert_eq!(output.frames(), QUANTUM);
    assert_eq!(reference.frames(), QUANTUM);
    let expected = ATTACK.to_f64().expect("attack frame") / f64::from(SPEED);
    let tolerance = 0.015 * f64::from(spec().sample_rate.get());
    let dry = usize::try_from(ATTACK).expect("unity attack");
    for channel in 0..2 {
        let mut heard = false;
        let actual = output.samples.iter().skip(channel).step_by(2);
        let control = reference.samples.iter().skip(channel).step_by(2);
        for (frame, (&actual, &control)) in actual.zip(control).enumerate() {
            if frame == dry {
                assert!(actual.abs() < AUDIBLE, "{backend:?}: early unity attack");
            }
            if (frame_f64(frame) - expected).abs() <= tolerance {
                heard |= actual.abs() >= AUDIBLE;
            } else {
                assert!(
                    (actual - control).abs() < AUDIBLE,
                    "{backend:?}: extra attack at frame {frame}, channel {channel}"
                );
            }
        }
        assert!(heard, "{backend:?}: no attack near frame {expected}");
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
fn interrupted_fade_drops_the_old_unity_attack(#[case] backend: StretchKind) {
    const LEAD: u64 = 512;
    const ATTACK: u64 = LEAD + 232;
    const DRY_FRAME: usize = 8;

    let config = WarpConfig::builder()
        .backend(backend)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .build();
    let render = |wet_only: bool| {
        let signal = |frame| if frame == ATTACK { 1.0 } else { 0.0 };
        let mut fx = renderer(&config);
        let mut source = 0;
        let lead = mapped_signal(&mut fx, &mut source, 512, signal);
        assert_eq!(lead.frames(), 512);
        fx.set_speed(SpeedCurve::Constant(0.75), 1).expect("step");
        let first = mapped_signal(&mut fx, &mut source, 224, signal);
        assert_eq!(first.frames(), 224);
        assert!((position(&first, 224) - 680.0).abs() < 1e-6);
        let resident = fx.residency.as_mut().expect("unity fade");
        let attack = resident.replacement_offset + DRY_FRAME * 2;
        assert!(resident.replacement[attack].abs() > 0.9);
        if wet_only {
            resident.replacement.clear();
            resident.replacement_offset = 0;
        }
        fx.set_speed(SpeedCurve::Constant(0.05), 2).expect("step");
        let output = mapped_signal(&mut fx, &mut source, 4096, signal);
        assert_eq!(output.frames(), 4096);
        assert!((position(&output, 1280) - 744.0).abs() < 1e-5);
        output
    };
    let actual = render(false);
    let wet = render(true);
    for channel in 0..2 {
        let index = DRY_FRAME * 2 + channel;
        assert!(
            (actual.samples[index] - wet.samples[index]).abs() < 0.06,
            "{backend:?}: retained unity attack on channel {channel}"
        );
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
#[case::glide(StretchKind::Glide; cfg(feature = "stretch-glide"))]
fn admitted_extrema_bound_terminal_output_and_drain(#[case] backend: StretchKind) {
    const SOURCE_FRAMES: usize = 73;
    for requested in [0.05_f32, 0.75, 1.0, 1.25, 4.0] {
        for keylock in [false, true] {
            let pitch = if keylock {
                Pitch::HELD
            } else {
                Pitch::default()
            };
            let mut fx = renderer(
                &WarpConfig::builder()
                    .backend(backend)
                    .speed(requested)
                    .controls(WarpControls::builder().pitch(pitch).build())
                    .build(),
            );
            fx.prepare_engine_latency(spec()).expect("prepared engine");
            let meta = AudioChunkInfo {
                spec: spec(),
                source_revision: 7,
                ..Default::default()
            };
            fx.prepare_source_window(meta, 65_536, 4096)
                .expect("source window");
            fx.prepare_terminal_quantum(SOURCE_FRAMES)
                .expect("finite terminal source");
            let pools = fx.pools.clone();
            let mut input = chunk(&pools, &vec![0.25; SOURCE_FRAMES * 2]);
            input.meta = AudioChunkInfo {
                frames: u32::try_from(SOURCE_FRAMES).expect("source length"),
                ..meta
            };
            let first = fx
                .render_quantum(input)
                .continue_value()
                .expect("terminal quantum");
            let speed = f64::from(requested);
            let expected = (frame_f64(SOURCE_FRAMES) / speed)
                .ceil()
                .to_usize()
                .expect("output length");
            let mut frames = 0;
            if let Some(output) = first {
                assert_span(&output, frames, speed);
                frames += output.frames();
            }
            for _ in 0..=expected {
                fx.prepare(spec());
                assert!(fx.drain(0).expect("zero budget").is_none());
                let Some(output) = fx.drain(7).expect("bounded terminal drain") else {
                    break;
                };
                assert!(output.frames() > 0 && output.frames() <= 7);
                assert_span(&output, frames, speed);
                frames += output.frames();
            }
            assert_eq!(
                frames, expected,
                "{backend:?}, speed={requested}, keylock={keylock}"
            );
            assert!(frame_f64(expected - 1) * speed < frame_f64(SOURCE_FRAMES));
            assert!(frame_f64(expected) * speed >= frame_f64(SOURCE_FRAMES));
            let phase_end = (frame_f64(expected) * speed)
                .floor()
                .to_u64()
                .expect("terminal phase end");
            assert_eq!(
                fx.rendered_source_end(),
                Some((phase_end, spec().sample_rate))
            );
            assert_eq!(
                fx.terminal_source_end,
                Some(u64::try_from(SOURCE_FRAMES).expect("physical source end"))
            );
            fx.prepare(spec());
            assert!(fx.drain(7).expect("completed drain").is_none());
        }
    }
}

#[kithara::test]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
#[case::glide(StretchKind::Glide; cfg(feature = "stretch-glide"))]
#[case::identity(StretchKind::Identity; cfg(feature = "stretch-identity"))]
fn a_narrow_profile_uses_effective_admission_without_clamping(#[case] backend: StretchKind) {
    use kithara_stretch::{ElasticConfig, ElasticError, ElasticRequest};

    let config = ElasticConfig::builder()
        .backend(backend)
        .pools(crate::test_pools::pools())
        .sample_rate(spec().sample_rate.get())
        .channels(2)
        .max_source_frames(8192)
        .max_output_frames(8192)
        .rate_envelope(0.8..=1.25)
        .build()
        .expect("prepared profile");
    let capabilities = crate::backend_capabilities(&config).expect("effective capabilities");
    let rate_control = capabilities.functions().contains(BackendCapabilities::RATE);
    for source_frames in [15, 16, 20, 25, 26] {
        let request = ElasticRequest::new(source_frames, 20).expect("nonempty spans");
        let accepted = if rate_control {
            (16..=25).contains(&source_frames)
        } else {
            source_frames == 20
        };
        let result = capabilities.validate(request, source_frames * 2, 40);
        if accepted {
            assert_eq!(result, Ok(()));
        } else {
            assert_eq!(
                result,
                Err(ElasticError::RateOutsideEnvelope {
                    source_frames,
                    output_frames: 20,
                })
            );
        }
    }
}

#[kithara::test(timeout(Long))]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee; cfg(feature = "stretch-bungee"))]
#[kithara::hang_watchdog]
fn native_identity_body_between_warped_edges_keeps_declared_bounds(#[case] backend: StretchKind) {
    use kithara_sync::SpeedCurve;

    let mut fx = renderer(
        &WarpConfig::builder()
            .backend(backend)
            .speed(0.8)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .build(),
    );
    let second = usize::try_from(spec().sample_rate.get()).expect("sample rate");
    let mut source = 0;
    let mut end = 0.0_f64;
    let mut identity_frames = 0;
    for (revision, (speed, frames)) in [(0.8_f32, 16_384), (1.0, second), (1.25, 16_384)]
        .into_iter()
        .enumerate()
    {
        let outgoing_latency = fx.engine_latency().get();
        if revision > 0 {
            fx.set_speed(
                SpeedCurve::Constant(speed),
                u64::try_from(revision).expect("revision"),
            )
            .expect("admitted region");
        }
        let start = if speed == 1.0 { end.round() } else { end };
        assert!(
            (start - end).abs() <= 0.5,
            "unity snaps at most half a source frame"
        );
        let mut frame = 0;
        while frame < frames {
            hang_tick!();
            let output = mapped_signal(&mut fx, &mut source, 128.min(frames - frame), tone);
            assert!(output.frames() > 0 && output.frames() <= 128);
            for offset in 0..=output.frames() {
                let expected = start + frame_f64(frame + offset) * f64::from(speed);
                assert!(
                    (position(&output, offset) - expected).abs() < 1e-6,
                    "region {revision}, output {}",
                    frame + offset
                );
            }
            if speed == 1.0 && frame > outgoing_latency + 1024 {
                assert!(!fx.active, "settled body bypasses the engine");
                let span = output.meta.source_span.expect("body source span");
                for (offset, samples) in output.samples.as_chunks::<2>().0.iter().enumerate() {
                    let expected = tone(span.start() + u64::try_from(offset).expect("body offset"));
                    assert_eq!(*samples, [expected; 2], "bit-exact native body");
                }
                identity_frames += output.frames();
            }
            end = position(&output, output.frames());
            frame += output.frames();
            hang_reset!();
        }
    }
    assert!(
        identity_frames >= second / 2,
        "retained settled identity body"
    );
}
