#![forbid(unsafe_code)]

//! Public sub-mono contract.
//!
//! Difference energy one octave below the crossover falls by at least 12 dB,
//! difference one octave above stays within half a decibel, and a fixed 25 Hz
//! high-pass removes rumble from a mono source.

use std::{f64::consts::TAU, fmt::Debug, num::NonZeroU32};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit, FxPrepareError, FxSlot,
    sub_mono::{Frequency, SubMono, SubMonoConfig, SubMonoError},
};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::ToPrimitive;

const FS: u32 = 48_000;
const RENDER: usize = 96_000;
const MEASURE: usize = 48_000;
const SLOPE_MEASURE: usize = 76_800;
const AMPLITUDE: f64 = 0.5;
const REGULAR: [usize; 1] = [64];
const IRREGULAR: [usize; 8] = [0, 1, 37, 64, 13, 50, 3, 257];
const WARMUP: usize = 4_800;
const SWEEP_FRAMES: usize = 24_000;
const SWEEP_HOP: usize = 64;
const HOLD: usize = 9_600;
const TAIL_BUDGET: usize = 48_000;
const BUTTERWORTH_CORNER_DB: f64 = -3.0103;
const LEVEL_DB: f64 = 12.0;

fn rate_of(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("a nonzero rate")
}

fn param(index: usize, value: f64) -> FxParamChange {
    FxParamChange { index, value }
}

fn cycle_pattern(pattern: &[f32], len: usize) -> Vec<f32> {
    pattern.iter().copied().cycle().take(len).collect()
}

fn sine(hz: f64, fs: u32, len: usize, amplitude: f64) -> Vec<f32> {
    (0..len)
        .map(|n| {
            (amplitude * (TAU * hz * n.to_f64().expect("small test count") / f64::from(fs)).sin())
                .to_f32()
                .expect("bounded sine")
        })
        .collect()
}

fn prepare(frequency: Frequency, rate: u32, max_rate: u32) -> SubMono {
    let config = SubMonoConfig::builder().frequency(frequency).build();
    SubMono::new(rate_of(rate), rate_of(max_rate), config).expect("prepared sub mono")
}

fn process_stereo(effect: &mut SubMono, left_in: &[f32], right_in: &[f32]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; left_in.len()], vec![0.0_f32; left_in.len()]];
    let [left_out, right_out] = &mut out;
    effect
        .process([left_in, right_in], [left_out, right_out])
        .expect("equal stereo fixture planes");
    out
}

fn process_effect(effect: &mut dyn DeckEffect, left_in: &[f32], right_in: &[f32]) -> [Vec<f32>; 2] {
    let mut out = [vec![0.0_f32; left_in.len()], vec![0.0_f32; right_in.len()]];
    let [left_out, right_out] = &mut out;
    effect.process([left_in, right_in], [left_out, right_out]);
    out
}

fn process_range(
    effect: &mut SubMono,
    left: &[f32],
    right: &[f32],
    out: &mut [Vec<f32>; 2],
    start: usize,
    end: usize,
) {
    let [out_left, out_right] = out;
    effect
        .process(
            [&left[start..end], &right[start..end]],
            [&mut out_left[start..end], &mut out_right[start..end]],
        )
        .expect("equal fixture spans");
}

fn assert_stereo_bits(actual: &[Vec<f32>; 2], expected: &[Vec<f32>; 2]) {
    for (actual_ch, expected_ch) in actual.iter().zip(expected) {
        assert_eq!(actual_ch.len(), expected_ch.len());
        for (frame, (actual, expected)) in actual_ch.iter().zip(expected_ch).enumerate() {
            assert_eq!(actual.to_bits(), expected.to_bits(), "frame {frame}");
        }
    }
}

fn assert_plane_bits(actual: &[f32], expected: &[f32], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}");
    for (frame, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(actual.to_bits(), expected.to_bits(), "{what} frame {frame}");
    }
}

fn assert_domain<T: Copy + Debug + Default + PartialEq + Into<f64>>(
    min: T,
    max: T,
    default: T,
    checked: fn(f64) -> Option<T>,
) {
    assert_eq!(T::default(), default);
    let (lo, hi) = (min.into(), max.into());
    for bad in [lo.next_down(), hi.next_up(), f64::NAN, f64::INFINITY] {
        assert!(checked(bad).is_none(), "refuse {bad}");
    }
    for ok in [lo, hi, default.into()] {
        assert_eq!(
            checked(ok).expect("admitted").into().to_bits(),
            ok.to_bits()
        );
    }
}

fn assert_sample_rate(error: &SubMonoError, expected: NonZeroU32) {
    assert!(
        matches!(error, SubMonoError::SampleRate(rate) if *rate == expected),
        "expected SampleRate"
    );
    // Every public variant stays part of the contract, including ones no fixture raises.
    assert!(matches!(
        error,
        SubMonoError::SampleRate(_)
            | SubMonoError::Shape
            | SubMonoError::Parameter { .. }
            | SubMonoError::ParameterDomain
            | SubMonoError::Filter(_)
    ));
}

fn decibels(ratio: f64) -> f64 {
    20.0 * ratio.log10()
}

/// Steady-state amplitude of `signal` at `hz` over the last `len` frames.
fn amplitude(signal: &[f64], hz: f64, fs: u32, len: usize) -> f64 {
    let start = signal.len() - len;
    let (mut re, mut im) = (0.0, 0.0);
    for (n, value) in signal.iter().enumerate().skip(start) {
        let (sin, cos) =
            (TAU * hz * n.to_f64().expect("small test count") / f64::from(fs)).sin_cos();
        re += value * sin;
        im += value * cos;
    }
    2.0 * re.hypot(im) / len.to_f64().expect("small test count")
}

fn difference(left: &[f32], right: &[f32]) -> Vec<f64> {
    left.iter()
        .zip(right)
        .map(|(left, right)| f64::from(*left) - f64::from(*right))
        .collect()
}

fn max_abs_sum(left: &[f32], right: &[f32]) -> f64 {
    left.iter()
        .zip(right)
        .map(|(left, right)| f64::from(*left + *right).abs())
        .fold(0.0, f64::max)
}

struct Opposite {
    out: [Vec<f32>; 2],
    diff: Vec<f64>,
}

fn render_opposite(crossover: f64, tone: f64, frames: usize) -> Opposite {
    let left = sine(tone, FS, frames, AMPLITUDE);
    let right: Vec<f32> = left.iter().map(|sample| -*sample).collect();
    let mut effect = prepare(Frequency::checked(crossover).expect("crossover"), FS, FS);
    let out = process_stereo(&mut effect, &left, &right);
    let diff = difference(&out[0], &out[1]);
    Opposite { out, diff }
}

fn difference_loss_db(crossover: f64, tone: f64) -> f64 {
    let rendered = render_opposite(crossover, tone, RENDER);
    let level = amplitude(&rendered.diff, tone, FS, MEASURE);
    decibels((2.0 * AMPLITUDE) / level)
}

fn difference_error_db(crossover: f64, tone: f64) -> f64 {
    let rendered = render_opposite(crossover, tone, RENDER);
    let level = amplitude(&rendered.diff, tone, FS, MEASURE);
    decibels(level / (2.0 * AMPLITUDE)).abs()
}

fn render_mono(crossover: Frequency, tone: f64, frames: usize) -> [Vec<f32>; 2] {
    let input = sine(tone, FS, frames, AMPLITUDE);
    let mut effect = prepare(crossover, FS, FS);
    process_stereo(&mut effect, &input, &input)
}

fn channel_db(plane: &[f32], tone: f64, measure: usize) -> f64 {
    let samples: Vec<f64> = plane.iter().copied().map(f64::from).collect();
    decibels(amplitude(&samples, tone, FS, measure) / AMPLITUDE)
}

fn assert_mono_passes(tone: f64, tolerance_db: f64) {
    let settings = [Frequency::MIN, Frequency::DEFAULT, Frequency::MAX];
    let outputs = settings.map(|frequency| render_mono(frequency, tone, RENDER));
    for output in &outputs {
        assert_plane_bits(&output[0], &output[1], "left and right");
    }
    for output in &outputs[1..] {
        assert_plane_bits(&output[0], &outputs[0][0], "across frequency settings");
        assert_plane_bits(&output[1], &outputs[0][1], "across frequency settings");
    }
    let error = channel_db(&outputs[0][0], tone, MEASURE).abs();
    assert!(
        error <= tolerance_db,
        "{tone} Hz mono gain error {error} dB"
    );
}

fn mono_gain_db(tone: f64, measure: usize) -> f64 {
    let output = render_mono(Frequency::DEFAULT, tone, RENDER);
    channel_db(&output[0], tone, measure)
}

/// Log-spaced crossover from 40 Hz up to 200 Hz and back, one step per hop.
fn sweep_hz(step: usize) -> f64 {
    let steps = SWEEP_FRAMES / SWEEP_HOP;
    let mid = steps / 2;
    let (distance, denom) = if step <= mid {
        (step, mid)
    } else {
        (steps - 1 - step, steps - 1 - mid)
    };
    let t =
        distance.to_f64().expect("small test count") / denom.to_f64().expect("small test count");
    if step == 0 || step + 1 == steps {
        40.0
    } else if step == mid {
        200.0
    } else {
        40.0 * (200.0_f64 / 40.0).powf(t)
    }
}

fn bass(frames: usize, opposite: bool) -> [Vec<f32>; 2] {
    let left = sine(80.0, FS, frames, 0.8);
    let right = if opposite {
        left.iter().map(|sample| -*sample).collect()
    } else {
        vec![0.0; frames]
    };
    [left, right]
}

fn render_sweep(left: &[f32], right: &[f32]) -> [Vec<f32>; 2] {
    let total = WARMUP + SWEEP_FRAMES;
    assert_eq!((left.len(), right.len()), (total, total));
    let mut effect = prepare(Frequency::MIN, FS, FS);
    let mut out = [vec![0.0_f32; total], vec![0.0_f32; total]];
    process_range(&mut effect, left, right, &mut out, 0, WARMUP);
    let steps = SWEEP_FRAMES / SWEEP_HOP;
    for step in 0..steps {
        let start = WARMUP + step * SWEEP_HOP;
        effect
            .set(param(0, sweep_hz(step)))
            .expect("sweep frequency");
        process_range(&mut effect, left, right, &mut out, start, start + SWEEP_HOP);
    }
    out
}

fn render_step(left: &[f32], right: &[f32]) -> [Vec<f32>; 2] {
    let total = WARMUP + HOLD + HOLD;
    assert!(left.len() >= total && right.len() >= total);
    let mut effect = prepare(Frequency::MIN, FS, FS);
    let mut out = [vec![0.0_f32; total], vec![0.0_f32; total]];
    process_range(&mut effect, left, right, &mut out, 0, WARMUP);
    effect.set(param(0, 200.0)).expect("step to 200 Hz");
    process_range(&mut effect, left, right, &mut out, WARMUP, WARMUP + HOLD);
    effect.set(param(0, 40.0)).expect("step to 40 Hz");
    process_range(&mut effect, left, right, &mut out, WARMUP + HOLD, total);
    out
}

fn max_second_difference(signal: &[Vec<f32>; 2], start: usize) -> f64 {
    let mut max = 0.0_f64;
    for plane in signal {
        assert!(plane.len() > start);
        for index in start.max(2)..plane.len() {
            let delta = f64::from(plane[index]) - 2.0 * f64::from(plane[index - 1])
                + f64::from(plane[index - 2]);
            max = max.max(delta.abs());
        }
    }
    max
}

fn assert_second_difference(signal: &[Vec<f32>; 2], start: usize, bound: f64, what: &str) {
    let max = max_second_difference(signal, start);
    assert!(max.is_finite(), "{what} second difference {max}");
    assert!(
        max <= bound,
        "{what} second difference {max} exceeds {bound}"
    );
}

/// One second at 200 Hz settles the step; the following second is measured.
fn settled_loss_under_200_hz() -> f64 {
    let mut effect = prepare(Frequency::MIN, FS, FS);
    effect.set(param(0, 200.0)).expect("settle at 200 Hz");
    let left = sine(100.0, FS, RENDER, AMPLITUDE);
    let right: Vec<f32> = left.iter().map(|sample| -*sample).collect();
    let out = process_stereo(&mut effect, &left, &right);
    let diff = difference(&out[0], &out[1]);
    decibels((2.0 * AMPLITUDE) / amplitude(&diff, 100.0, FS, MEASURE))
}

fn run_sub_mono(
    config: SubMonoConfig,
    input: &[Vec<f32>; 2],
    blocks: &[usize],
    changes: &[(usize, FxParamChange)],
) -> [Vec<f32>; 2] {
    let length = input[0].len();
    let mut effect = SubMono::new(rate_of(FS), rate_of(FS), config).expect("prepared sub mono");
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let (mut changes, mut start) = (changes.iter().peekable(), 0);
    for block in blocks.iter().cycle() {
        if start == length {
            break;
        }
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            effect.set(*change).expect("timed change valid");
        }
        let end = (start + block).min(changes.peek().map_or(length, |(at, _)| *at));
        let [left, right] = &mut wet;
        effect
            .process(
                [&input[0][start..end], &input[1][start..end]],
                [&mut left[start..end], &mut right[start..end]],
            )
            .expect("equal fixture spans");
        start = end;
    }
    wet
}

fn effect_difference_loss(effect: &mut dyn DeckEffect, tone: f64) -> f64 {
    let left = sine(tone, FS, RENDER, AMPLITUDE);
    let right: Vec<f32> = left.iter().map(|sample| -*sample).collect();
    let out = process_effect(effect, &left, &right);
    let diff = difference(&out[0], &out[1]);
    decibels((2.0 * AMPLITUDE) / amplitude(&diff, tone, FS, MEASURE))
}

fn effect_difference_error(effect: &mut dyn DeckEffect, tone: f64) -> f64 {
    let left = sine(tone, FS, RENDER, AMPLITUDE);
    let right: Vec<f32> = left.iter().map(|sample| -*sample).collect();
    let out = process_effect(effect, &left, &right);
    let diff = difference(&out[0], &out[1]);
    decibels(amplitude(&diff, tone, FS, MEASURE) / (2.0 * AMPLITUDE)).abs()
}

fn assert_configured_crossover(effect: &mut dyn DeckEffect, what: &str) {
    let loss = effect_difference_loss(effect, 40.0);
    assert!(loss >= LEVEL_DB, "{what}: 40 Hz loss {loss} dB");
    let error = effect_difference_error(effect, 160.0);
    assert!(error <= 0.5, "{what}: 160 Hz error {error} dB");
}

fn retire(effect: &mut SubMono) -> usize {
    let mut frames = 0;
    let silence = [0.0_f32; 1024];
    while !effect.tail_exhausted() {
        assert!(
            frames < TAIL_BUDGET,
            "tail still active after {TAIL_BUDGET} silent frames"
        );
        let count = (TAIL_BUDGET - frames).min(silence.len());
        let _ = process_stereo(effect, &silence[..count], &silence[..count]);
        frames += count;
    }
    frames
}

#[kithara::test]
fn sub_mono_descriptors_and_frequency_domain_are_immutable_across_rates_and_updates() {
    assert_eq!(
        (
            f64::from(Frequency::MIN),
            f64::from(Frequency::MAX),
            f64::from(Frequency::DEFAULT),
        ),
        (40.0, 200.0, 120.0)
    );
    assert!(Frequency::MIN < Frequency::DEFAULT && Frequency::DEFAULT < Frequency::MAX);
    assert_domain(
        Frequency::MIN,
        Frequency::MAX,
        Frequency::DEFAULT,
        Frequency::checked,
    );
    let config = SubMonoConfig::default();
    assert_eq!(config, SubMonoConfig::builder().build());
    assert_eq!(config.frequency(), Frequency::DEFAULT);
    assert_eq!(
        SubMonoConfig::builder()
            .frequency(Frequency::MIN)
            .build()
            .frequency(),
        Frequency::MIN
    );

    let mut effect = prepare(Frequency::DEFAULT, 8_000, 96_000);
    let (ptr, descs) = (effect.parameters().as_ptr(), effect.parameters().to_vec());
    assert_eq!(descs.len(), 1);
    let desc = &descs[0];
    assert_eq!(desc.range(), &(40.0..=200.0));
    assert_eq!(
        (desc.unit(), desc.mapping()),
        (FxParamUnit::Hertz, Some(FxParamMapping::Log))
    );
    effect.set(param(0, f64::from(Frequency::MAX))).unwrap();
    for hz in [44_100, 96_000, 8_000] {
        DeckEffect::update_sample_rate(&mut effect, rate_of(hz));
        assert_eq!(
            (ptr, &descs[..]),
            (effect.parameters().as_ptr(), effect.parameters())
        );
    }
    let other = prepare(Frequency::DEFAULT, FS, FS);
    assert_eq!(other.parameters(), &descs[..]);
}

#[kithara::test]
fn sub_mono_refuses_low_max_rate_bad_shapes_and_invalid_parameters() {
    let (rate, below, above) = (rate_of(48_000), rate_of(44_100), rate_of(96_000));
    let cfg = SubMonoConfig::default();
    match SubMono::new(rate, below, cfg) {
        Err(error) => assert_sample_rate(&error, below),
        Ok(_) => panic!("expected SampleRate"),
    }
    match FxSlot::prepare(&cfg, rate, below, &pools()) {
        Err(FxPrepareError::SubMono(error)) => assert_sample_rate(&error, below),
        other => panic!("expected SubMono sample rate, got {other:?}"),
    }

    let mut effect = prepare(Frequency::DEFAULT, 48_000, 48_000);
    let input = [0.5_f32; 128];
    let (mut left, mut right) = ([0.125_f32; 128], [-0.25_f32; 127]);
    assert!(matches!(
        effect.process([&input, &input], [&mut left, &mut right]),
        Err(SubMonoError::Shape)
    ));
    assert_eq!((left, right), ([0.125; 128], [-0.25; 127]));
    assert!(effect.tail_exhausted());

    let (mut left, mut right) = ([0.125_f32; 128], [-0.25_f32; 127]);
    DeckEffect::process(&mut effect, [&input, &input], [&mut left, &mut right]);
    assert!(
        left.iter()
            .chain(&right)
            .all(|sample| sample.to_bits() == 0)
    );

    for (index, value) in [
        (1, 120.0),
        (0, 40.0_f64.next_down()),
        (0, 200.0_f64.next_up()),
        (0, f64::NAN),
        (0, f64::INFINITY),
    ] {
        assert!(matches!(
            effect.set(param(index, value)),
            Err(SubMonoError::Parameter { index: got, .. }) if got == index
        ));
    }
    let mut control = prepare(Frequency::DEFAULT, 48_000, 48_000);
    match effect.retune(above) {
        Err(error) => assert_sample_rate(&error, above),
        Ok(()) => panic!("expected SampleRate"),
    }
    DeckEffect::update_sample_rate(&mut effect, above);
    let fixture = cycle_pattern(&[0.25, -0.5, 0.75, 0.0], 1024);
    assert_stereo_bits(
        &process_stereo(&mut effect, &fixture, &fixture),
        &process_stereo(&mut control, &fixture, &fixture),
    );
}

#[kithara::test(timeout(Long))]
fn sub_mono_out_of_phase_tone_one_octave_under_frequency_loses_at_least_12_db_of_difference() {
    for (frequency, tone) in [
        (40.0, 20.0),
        (80.0, 40.0),
        (120.0, 60.0),
        (200.0, 100.0),
        (120.0, 50.0),
    ] {
        let rendered = render_opposite(frequency, tone, RENDER);
        let loss = decibels((2.0 * AMPLITUDE) / amplitude(&rendered.diff, tone, FS, MEASURE));
        assert!(
            loss >= LEVEL_DB,
            "{tone} Hz under {frequency} Hz lost {loss} dB"
        );
        let sum = max_abs_sum(&rendered.out[0], &rendered.out[1]);
        assert!(sum <= 1e-5, "{tone} Hz under {frequency} Hz sum {sum}");
    }
}

#[kithara::test(timeout(Long))]
fn sub_mono_difference_one_octave_above_frequency_passes_within_0_5_db() {
    for frequency in [40.0, 80.0, 120.0, 200.0] {
        let tone = 2.0 * frequency;
        let error = difference_error_db(frequency, tone);
        assert!(
            error <= 0.5,
            "{tone} Hz above {frequency} Hz error {error} dB"
        );
        let highs = difference_error_db(frequency, 1_000.0);
        assert!(
            highs <= 0.05,
            "1 kHz at {frequency} Hz crossover error {highs} dB"
        );
    }
}

#[kithara::test(timeout(Long))]
fn sub_mono_mono_source_passes_within_0_1_db_above_50_hz() {
    for tone in [65.0, 80.0, 100.0, 120.0, 200.0, 440.0, 1_000.0] {
        assert_mono_passes(tone, 0.1);
    }
    assert_mono_passes(50.0, 0.5);
}

#[kithara::test(timeout(Long))]
fn sub_mono_rumble_below_25_hz_attenuates_10_hz_by_at_least_12_db_at_12_db_per_octave() {
    let mono = -mono_gain_db(10.0, MEASURE);
    assert!(mono >= LEVEL_DB, "10 Hz mono attenuation {mono} dB");
    let opposite = difference_loss_db(f64::from(Frequency::DEFAULT), 10.0);
    assert!(
        opposite >= LEVEL_DB,
        "10 Hz difference attenuation {opposite} dB"
    );

    let corner = mono_gain_db(25.0, MEASURE);
    assert!(
        (corner - BUTTERWORTH_CORNER_DB).abs() <= 0.25,
        "25 Hz gain {corner} dB"
    );

    let low = mono_gain_db(6.25, SLOPE_MEASURE);
    let high = mono_gain_db(12.5, SLOPE_MEASURE);
    let slope = high - low;
    assert!((slope - LEVEL_DB).abs() <= 1.0, "octave slope {slope} dB");
}

#[kithara::test(timeout(Long))]
fn sub_mono_frequency_sweep_and_step_leave_no_discontinuity() {
    let frames = WARMUP + SWEEP_FRAMES;
    for opposite in [false, true] {
        let [left, right] = bass(frames, opposite);
        let swept = render_sweep(&left, &right);
        assert_second_difference(&swept, WARMUP, 5e-4, "sweep");
        let stepped = render_step(&left, &right);
        assert_second_difference(&stepped, WARMUP, 1e-3, "step");
    }
    let loss = settled_loss_under_200_hz();
    assert!(
        loss >= LEVEL_DB,
        "settled 100 Hz under 200 Hz lost {loss} dB"
    );
}

#[kithara::test]
fn sub_mono_is_bit_identical_across_partitions_with_timed_frequency_changes() {
    let frames = 4096;
    let left = sine(80.0, FS, frames, AMPLITUDE);
    let right: Vec<f32> = left.iter().map(|sample| -*sample).collect();
    let input = [left, right];
    let timed = [(513_usize, 200.0), (1280, 40.0), (2305, 160.0)];
    let changes = timed.map(|(at, value)| (at, param(0, value)));
    let config = SubMonoConfig::default();
    let whole = run_sub_mono(config, &input, &REGULAR, &changes);
    let partitioned = run_sub_mono(config, &input, &IRREGULAR, &changes);
    assert_stereo_bits(&whole, &partitioned);

    let steady = run_sub_mono(config, &input, &REGULAR, &[]);
    let divergence = (0..input[0].len()).find(|&frame| {
        whole[0][frame].to_bits() != steady[0][frame].to_bits()
            || whole[1][frame].to_bits() != steady[1][frame].to_bits()
    });
    assert!(
        matches!(divergence, Some(frame) if frame >= timed[0].0),
        "diverged at {divergence:?}"
    );
}

#[kithara::test(timeout(Long))]
fn sub_mono_slot_prepares_independent_processors_retunes_and_retires_tail() {
    let frequency = Frequency::checked(80.0).expect("configured frequency");
    let config = SubMonoConfig::builder().frequency(frequency).build();
    let (rate, max_rate) = (rate_of(FS), rate_of(96_000));
    let mut first = FxSlot::prepare(&config, rate, max_rate, &pools()).unwrap();
    let mut second = FxSlot::prepare(&config, rate, max_rate, &pools()).unwrap();
    assert!(first.tail_exhausted() && second.tail_exhausted());

    let probe = sine(80.0, FS, 2048, AMPLITUDE);
    let probe_right: Vec<f32> = probe.iter().map(|sample| -*sample).collect();
    let once = process_effect(&mut *first, &probe, &probe_right);
    assert!(!first.tail_exhausted() && second.tail_exhausted());
    assert_stereo_bits(&process_effect(&mut *second, &probe, &probe_right), &once);
    assert_configured_crossover(&mut *first, "prepared");

    let tour = cycle_pattern(&[0.25, -0.5, 0.75, 0.0], 128);
    for hz in [44_100, 96_000, 8_000, 1, 48_000] {
        DeckEffect::update_sample_rate(&mut *first, rate_of(hz));
        let out = process_effect(&mut *first, &tour, &tour);
        assert!(
            out.iter().flatten().all(|sample| sample.is_finite()),
            "{hz} Hz"
        );
    }
    assert_configured_crossover(&mut *first, "retuned");

    let mut effect = prepare(Frequency::DEFAULT, FS, 96_000);
    assert!(effect.tail_exhausted());
    let blip = [0.5_f32];
    let _ = process_stereo(&mut effect, &blip, &blip);
    assert!(!effect.tail_exhausted());
    effect.reset();
    assert!(effect.tail_exhausted());

    let _ = process_stereo(&mut effect, &blip, &blip);
    assert!(!effect.tail_exhausted());
    assert!(retire(&mut effect) <= TAIL_BUDGET);
    let silent = process_stereo(&mut effect, &[0.0; 256], &[0.0; 256]);
    assert!(silent.iter().flatten().all(|sample| sample.to_bits() == 0));
    assert!(effect.tail_exhausted());

    effect.set(param(0, f64::from(Frequency::MAX))).unwrap();
    assert!(effect.tail_exhausted());
    DeckEffect::update_sample_rate(&mut effect, rate_of(44_100));
    assert!(effect.tail_exhausted());
    DeckEffect::update_sample_rate(&mut effect, rate_of(FS));
    assert!(effect.tail_exhausted());
    let after = process_stereo(&mut effect, &[0.0; 64], &[0.0; 64]);
    assert!(after.iter().flatten().all(|sample| sample.to_bits() == 0));
}
