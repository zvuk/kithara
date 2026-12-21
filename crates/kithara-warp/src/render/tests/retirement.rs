use Control::{Curve, Speed, ToggleKeylock};
use kithara_signal::ExponentialApproach;
use kithara_stretch::{BackendCapabilities, StretchKind};
use kithara_sync::SpeedCurve;
use kithara_test_fixtures::{
    signal::{rms, wav_from_fn},
    unit_fixtures::warp_sine,
};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{exact::mapped_signal, renderer, spec};
use crate::{Pitch, PitchStep, WarpConfig, WarpControls, WarpControlsChange};

/// Output frames at which a script presses.
const PRESSES: [usize; 2] = [22_050, 66_150];

/// Output quantum the lane renders with.
const PRESS_BUDGET: usize = 128;

/// Output frames a script plays after its last press.
const PRESS_TAIL: usize = 22_050;

/// Distance of a press that lands inside the previous press's fade.
const IN_FADE: usize = 512;

/// A lane control a press applies.
#[derive(Clone, Copy, Debug)]
enum Control {
    ToggleKeylock,
    Speed(f32),
    Curve(ExponentialApproach),
}

/// Controls the lane applies as one batch at an output frame. Presses at one
/// frame run as consecutive batches with no render between them.
#[derive(Debug)]
struct Press {
    frame: usize,
    batch: Vec<Control>,
}

/// A scripted lane run on a steady tone.
#[derive(Debug)]
struct Scenario {
    backend: StretchKind,
    keylock: bool,
    speed: f32,
    presses: Vec<Press>,
}

impl Scenario {
    /// Left channel of `tone` this script plays up to `PRESS_TAIL` frames
    /// after its last press.
    fn played(&self, tone: &[f32]) -> Vec<f32> {
        let frames = self.presses.last().map_or(0, |press| press.frame) + PRESS_TAIL;
        let config = config(self.backend, self.keylock, self.speed);
        render(&config, &self.presses, PRESS_BUDGET, frames, tone)
    }
}

fn config(backend: StretchKind, keylock: bool, speed: f32) -> WarpConfig {
    WarpConfig::builder()
        .backend(backend)
        .maybe_controls(
            (keylock.then_some(Pitch::HELD))
                .map(|pitch| WarpControls::builder().pitch(pitch).build()),
        )
        .speed(speed)
        .build()
}

/// Left channel of `tone` rendered for `frames` output frames quantum by
/// quantum like the render lane. Applies each press as a batch at its
/// frame.
#[kithara::hang_watchdog]
fn render(
    config: &WarpConfig,
    presses: &[Press],
    budget: usize,
    frames: usize,
    tone: &[f32],
) -> Vec<f32> {
    let mut fx = renderer(config);
    let mut source = 0;
    let mut mono = Vec::new();
    let mut presses = presses.iter().peekable();
    while mono.len() < frames {
        hang_tick!();
        while let Some(press) = presses.next_if(|press| press.frame == mono.len()) {
            for control in &press.batch {
                match *control {
                    ToggleKeylock => {
                        fx.apply(WarpControlsChange::Pitch(
                            fx.requested_pitch.step(PitchStep::ToggleKeylock),
                        ));
                    }
                    Speed(speed) => fx
                        .set_speed(SpeedCurve::Constant(speed), fx.render_revision() + 1)
                        .expect("valid speed"),
                    Curve(curve) => fx
                        .set_speed(SpeedCurve::Approach(curve), fx.render_revision() + 1)
                        .expect("valid tempo curve"),
                }
            }
            fx.prepare_engine_latency(spec()).expect("prepared batch");
        }
        let due = presses.peek().map_or_else(
            || {
                if budget > PRESS_BUDGET {
                    budget.min(frames - mono.len())
                } else {
                    budget
                }
            },
            |press| budget.min(press.frame - mono.len()),
        );
        let output = mapped_signal(&mut fx, &mut source, due, |frame| {
            tone[usize::try_from(frame).expect("source frame fits usize") * 2 % tone.len()]
        });
        mono.extend(output.samples.iter().step_by(2));
        hang_reset!();
    }
    mono
}

/// Steps between adjacent frames.
fn steps(mono: &[f32]) -> impl Iterator<Item = f32> + '_ {
    mono.windows(2).map(|pair| (pair[1] - pair[0]).abs())
}

type SteadyTwins = Vec<((StretchKind, bool, u32), Vec<f32>)>;

fn twin_step(
    twins: &mut SteadyTwins,
    backend: StretchKind,
    keylock: bool,
    speed: f32,
    from: usize,
    frames: usize,
    tone: &[f32],
) -> f32 {
    /// Chunk size used to render steady reference twins cleanly up to `frames`.
    const STEADY_BUDGET: usize = 4_096;

    let required = frames.next_multiple_of(PRESS_BUDGET);
    let key = (backend, keylock, speed.to_bits());
    let index = twins
        .iter()
        .position(|(cached, _)| *cached == key)
        .unwrap_or_else(|| {
            twins.push((key, Vec::new()));
            twins.len() - 1
        });
    if twins[index].1.len() < required {
        twins[index].1 = render(
            &config(backend, keylock, speed),
            &[],
            STEADY_BUDGET,
            required,
            tone,
        );
    }
    steps(&twins[index].1[from..required]).fold(0.0, f32::max)
}

/// From the first press on, steps stay within the steepest steady step
/// plus the shortest keylock fade slope. Sides cover reachable keylock
/// states and distinct speeds; equal sides match.
fn assert_continuous(tone: &[f32], scenario: &Scenario, twins: &mut SteadyTwins) {
    let mut speeds = vec![scenario.speed];
    let mut add_speed = |speed: f32| {
        if !speeds.iter().any(|side| side.to_bits() == speed.to_bits()) {
            speeds.push(speed);
        }
    };
    let mut has_toggle = false;
    for control in scenario.presses.iter().flat_map(|press| &press.batch) {
        match *control {
            Speed(speed) => add_speed(speed),
            Curve(curve) => {
                add_speed(curve.initial().to_f32().expect("initial speed fits f32"));
                add_speed(curve.target().to_f32().expect("target speed fits f32"));
            }
            ToggleKeylock => has_toggle = true,
        }
    }
    let keylocks: &[bool] = if has_toggle {
        &[false, true]
    } else {
        &[scenario.keylock]
    };
    let output = scenario.played(tone);
    let from = scenario.presses[0].frame - 1;
    let own_step = speeds
        .iter()
        .flat_map(|&speed| keylocks.iter().map(move |&on| (speed, on)))
        .map(|(speed, on)| twin_step(twins, scenario.backend, on, speed, from, output.len(), tone))
        .fold(0.0, f32::max);
    let fade = speeds
        .iter()
        .filter(|_| has_toggle || scenario.keylock)
        .map(|&speed| {
            renderer(&config(scenario.backend, true, speed))
                .prepare_engine_latency(spec())
                .expect("latency")
                .get()
        })
        .filter(|&latency| latency > 0)
        .min()
        .expect("a keylock side off unity");
    assert!(
        IN_FADE < fade,
        "{scenario:?}: a press after IN_FADE lands inside the fade"
    );
    let peak = tone
        .iter()
        .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
    let bound = own_step + 2.0 * peak / fade.to_f32().expect("fade fits f32");
    for (frame, step) in steps(&output[from..]).enumerate() {
        assert!(
            step <= bound,
            "{scenario:?}: step {step} into output frame {} exceeds {bound}",
            from + frame + 1
        );
    }
}

/// Every retirement from a lane press fades cleanly without clicks. Covers
/// keylock toggles, press-release inside a fade, keylock off during a
/// speed fade, and keylocked unity entry or exit.
#[kithara::test(timeout(Long))]
#[case::signalsmith_00(StretchKind::Signalsmith, 0; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_01(StretchKind::Signalsmith, 1; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_02(StretchKind::Signalsmith, 2; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_03(StretchKind::Signalsmith, 3; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_04(StretchKind::Signalsmith, 4; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_05(StretchKind::Signalsmith, 5; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_06(StretchKind::Signalsmith, 6; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_07(StretchKind::Signalsmith, 7; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_08(StretchKind::Signalsmith, 8; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_09(StretchKind::Signalsmith, 9; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_10(StretchKind::Signalsmith, 10; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_11(StretchKind::Signalsmith, 11; cfg(feature = "stretch-signalsmith"))]
#[case::bungee_00(StretchKind::Bungee, 0; cfg(feature = "stretch-bungee"))]
#[case::bungee_01(StretchKind::Bungee, 1; cfg(feature = "stretch-bungee"))]
#[case::bungee_02(StretchKind::Bungee, 2; cfg(feature = "stretch-bungee"))]
#[case::bungee_03(StretchKind::Bungee, 3; cfg(feature = "stretch-bungee"))]
#[case::bungee_04(StretchKind::Bungee, 4; cfg(feature = "stretch-bungee"))]
#[case::bungee_05(StretchKind::Bungee, 5; cfg(feature = "stretch-bungee"))]
#[case::bungee_06(StretchKind::Bungee, 6; cfg(feature = "stretch-bungee"))]
#[case::bungee_07(StretchKind::Bungee, 7; cfg(feature = "stretch-bungee"))]
#[case::bungee_08(StretchKind::Bungee, 8; cfg(feature = "stretch-bungee"))]
#[case::bungee_09(StretchKind::Bungee, 9; cfg(feature = "stretch-bungee"))]
#[case::bungee_10(StretchKind::Bungee, 10; cfg(feature = "stretch-bungee"))]
#[case::bungee_11(StretchKind::Bungee, 11; cfg(feature = "stretch-bungee"))]
fn retirement_keeps_the_tone_continuous(
    #[case] backend: StretchKind,
    #[case] script: usize,
    warp_sine: Vec<f32>,
) {
    let scenarios = retirement_scripts(backend);
    assert_eq!(scenarios.len(), 12, "every retirement script has a case");
    let scenario = &scenarios[script];
    let mut twins = SteadyTwins::new();
    assert_continuous(&warp_sine, scenario, &mut twins);
}

#[kithara::test(timeout(Long))]
#[case::signalsmith_unity(StretchKind::Signalsmith, 1.0; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_active(StretchKind::Signalsmith, 1.05; cfg(feature = "stretch-signalsmith"))]
#[case::bungee_unity(StretchKind::Bungee, 1.0; cfg(feature = "stretch-bungee"))]
#[case::bungee_active(StretchKind::Bungee, 1.05; cfg(feature = "stretch-bungee"))]
fn tempo_gestures_keep_keylocked_tone_continuous(
    #[case] backend: StretchKind,
    #[case] speed: f32,
    warp_sine: Vec<f32>,
) {
    const UPDATE_FRAMES: usize = 882;
    const TIME_CONSTANT: f64 = 2_205.0;

    let mut twins = SteadyTwins::new();
    let fade = renderer(&config(backend, true, 1.1))
        .prepare_engine_latency(spec())
        .expect("native keylock latency")
        .get();
    assert!(
        UPDATE_FRAMES < fade,
        "each tempo retarget interrupts the previous fade"
    );
    let mut rate = f64::from(speed);
    let presses = (0_usize..12)
        .map(|index| {
            let target = if index.is_multiple_of(2) { 1.10 } else { 1.05 };
            let curve = ExponentialApproach::new(rate, target, TIME_CONSTANT).expect("gesture");
            rate = curve
                .rate_at(UPDATE_FRAMES.to_f64().expect("update interval"))
                .expect("tempo");
            Press {
                frame: PRESSES[0] + index * UPDATE_FRAMES,
                batch: vec![Curve(curve)],
            }
        })
        .collect();
    let scenario = Scenario {
        backend,
        speed,
        presses,
        keylock: true,
    };
    assert_continuous(&warp_sine, &scenario, &mut twins);
}

#[kithara::test(native, tracing("info"))]
#[case::signalsmith_repeated(StretchKind::Signalsmith, false, 1.05; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_gesture(StretchKind::Signalsmith, true, 1.05; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_unity(StretchKind::Signalsmith, true, 1.0; cfg(feature = "stretch-signalsmith"))]
#[case::bungee_repeated(StretchKind::Bungee, false, 1.05; cfg(feature = "stretch-bungee"))]
#[case::bungee_gesture(StretchKind::Bungee, true, 1.05; cfg(feature = "stretch-bungee"))]
#[case::bungee_unity(StretchKind::Bungee, true, 1.0; cfg(feature = "stretch-bungee"))]
fn tempo_gestures_preserve_tone_level(
    #[case] backend: StretchKind,
    #[case] approaching: bool,
    #[case] speed: f32,
    warp_sine: Vec<f32>,
) {
    assert_tempo_level(backend, approaching, speed, 2_205.0, &warp_sine);
}

#[kithara::test(native, tracing("info"))]
#[case::signalsmith(StretchKind::Signalsmith, 1.05; cfg(feature = "stretch-signalsmith"))]
#[case::signalsmith_unity(StretchKind::Signalsmith, 1.0; cfg(feature = "stretch-signalsmith"))]
#[case::bungee(StretchKind::Bungee, 1.05; cfg(feature = "stretch-bungee"))]
#[case::bungee_unity(StretchKind::Bungee, 1.0; cfg(feature = "stretch-bungee"))]
fn host_tempo_smoothing_preserves_tone_level(
    #[case] backend: StretchKind,
    #[case] speed: f32,
    warp_sine: Vec<f32>,
) {
    assert_tempo_level(backend, true, speed, 220.5, &warp_sine);
}

fn assert_tempo_level(
    backend: StretchKind,
    approaching: bool,
    speed: f32,
    time_constant: f64,
    warp_sine: &[f32],
) {
    const UPDATES: usize = 100;
    const INTERVAL: usize = 882;
    const WINDOW: usize = 2_205;
    const HOP: usize = 441;
    let mut rate = f64::from(speed);
    let presses = (0..UPDATES)
        .map(|index| {
            let control = if approaching {
                let target = if index.is_multiple_of(2) { 1.10 } else { 1.05 };
                let curve = ExponentialApproach::new(rate, target, time_constant)
                    .expect("continuous tempo gesture");
                rate = curve
                    .rate_at(INTERVAL.to_f64().expect("interval"))
                    .expect("reached rate");
                Curve(curve)
            } else {
                Speed(speed)
            };
            Press {
                frame: PRESSES[0] + index * INTERVAL,
                batch: vec![control],
            }
        })
        .collect();
    let scenario = Scenario {
        backend,
        speed,
        presses,
        keylock: true,
    };
    let output = scenario.played(warp_sine);
    let steady = render(
        &config(backend, true, speed),
        &[],
        PRESS_BUDGET,
        output.len(),
        warp_sine,
    );
    let reference = rms(&steady[PRESSES[0] - WINDOW * 2..PRESSES[0]]);
    assert!(
        reference > 0.3,
        "the steady native keylock tone must be audible"
    );
    let end = scenario.presses.last().expect("gesture").frame + INTERVAL;
    let mut envelope: Vec<_> = output[PRESSES[0]..end]
        .windows(WINDOW)
        .step_by(HOP)
        .map(rms)
        .collect();
    envelope.sort_by(f32::total_cmp);
    let minimum = envelope[0];
    let median = envelope[envelope.len() / 2];
    let tail = rms(&output[output.len() - WINDOW * 2..]);
    let minimum_db = 20.0 * (minimum / reference).log10();
    let median_db = 20.0 * (median / reference).log10();
    let tail_db = 20.0 * (tail / reference).log10();
    tracing::info!(
        ?backend,
        approaching,
        speed,
        reference,
        minimum,
        median,
        tail,
        minimum_db,
        median_db,
        tail_db,
        time_constant,
        "keylock tempo level"
    );
    if let Some(directory) = std::env::var_os("KITHARA_AUDIO_ARTIFACT_DIR") {
        let directory = std::path::PathBuf::from(directory);
        std::fs::create_dir_all(&directory).expect("audio artifact directory");
        for (name, samples) in [("gesture", &output), ("steady", &steady)] {
            let wav = wav_from_fn(44_100, 1, samples.len(), |frame| {
                (samples[frame].clamp(-1.0, 1.0) * f32::from(i16::MAX))
                    .round()
                    .to_i16()
                    .expect("PCM16 sample")
            });
            std::fs::write(
                directory.join(format!(
                    "{backend}-speed-{speed}-approach-{approaching}-tau-{time_constant}-{name}.wav"
                )),
                wav,
            )
            .expect("audio artifact");
        }
    }
    assert!(
        minimum_db >= -1.0,
        "{backend:?}, approach={approaching}: tempo gesture loses {minimum_db:.2} dB (median {median_db:.2}, settled {tail_db:.2})"
    );
}

fn retirement_scripts(backend: StretchKind) -> Vec<Scenario> {
    let press = |frame, batch: &[Control]| Press {
        frame,
        batch: batch.to_vec(),
    };
    let script = |keylock, speed, presses| Scenario {
        backend,
        keylock,
        speed,
        presses,
    };
    let mut scenarios = Vec::new();
    for speed in [1.08, 1.0167] {
        for keylock in [false, true] {
            for back in [PRESSES[1], PRESSES[0] + IN_FADE] {
                let presses = vec![
                    press(PRESSES[0], &[ToggleKeylock]),
                    press(back, &[ToggleKeylock]),
                ];
                scenarios.push(script(keylock, speed, presses));
            }
        }
    }
    scenarios.extend([
        script(
            true,
            1.08,
            vec![
                press(PRESSES[0] - IN_FADE, &[Speed(1.5)]),
                press(PRESSES[0], &[ToggleKeylock]),
            ],
        ),
        script(
            false,
            1.0,
            vec![
                press(PRESSES[0], &[ToggleKeylock]),
                press(PRESSES[1], &[Speed(1.08)]),
            ],
        ),
        script(true, 1.08, vec![press(PRESSES[0], &[Speed(1.0)])]),
        script(
            false,
            1.0,
            vec![press(PRESSES[0], &[ToggleKeylock, Speed(1.08)])],
        ),
    ]);
    scenarios
}

/// Batches applied before one render sound like their net batch. Covers
/// leaving and reentering a keylock speed, and speed change then keylock
/// on from vinyl unity.
#[kithara::test]
fn batches_before_a_render_sound_as_their_net_batch(warp_sine: Vec<f32>) {
    let backends: Vec<_> = StretchKind::supporting(BackendCapabilities::KEYLOCK).collect();
    assert!(!backends.is_empty(), "the build compiles a keylock backend");
    for backend in backends {
        let at_press = |keylock, speed, batches: &[&[Control]]| Scenario {
            backend,
            keylock,
            speed,
            presses: batches
                .iter()
                .map(|batch| Press {
                    frame: PRESSES[0],
                    batch: batch.to_vec(),
                })
                .collect(),
        };
        let (on, tempo) = (ToggleKeylock, Speed(1.08));
        for (batches, net) in [
            (
                at_press(true, 1.08, &[&[Speed(1.0)], &[tempo]]),
                at_press(true, 1.08, &[&[tempo]]),
            ),
            (
                at_press(false, 1.0, &[&[tempo], &[on]]),
                at_press(false, 1.0, &[&[on, tempo]]),
            ),
        ] {
            let net_output = net.played(&warp_sine);
            let departure = batches
                .played(&warp_sine)
                .iter()
                .zip(&net_output)
                .position(|(split, joined)| split != joined);
            assert_eq!(departure, None, "{batches:?} departs from {net:?}");
        }
    }
}
