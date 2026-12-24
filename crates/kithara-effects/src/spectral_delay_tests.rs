use std::{f64::consts::TAU, num::NonZeroU32};

use kithara_dsp::spectrum::FftLen;
use kithara_test_fixtures::signal::{Wave, goertzel_magnitude};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::{
    DeckEffect, FxParamChange, FxParamMapping, FxParamUnit,
    delay::Feedback,
    spectral::{Longest, SpectralDelay, SpectralDelayConfig, SpectralDelayError, Tilt},
    test_pools::{pools, pools_with_budget},
};

const RATE: u32 = 48_000;
const MAX_RATE: u32 = 96_000;
const FFT: usize = 2048;
const HOP: usize = FFT / 4;
const LONGEST_CLICK: f64 = 1.0;
const TILT_HIGHS_LAST: f32 = 1.0;
const TILT_LOWS_LAST: f32 = -1.0;
const TILT_FLAT: f32 = 0.0;
const FEEDBACK_HALF: f32 = 0.5;
const FLOOR: f32 = 1e-6;
const REPEAT_DB: f64 = 1.0;
const REGULAR: [usize; 1] = [64];
const IRREGULAR: [usize; 8] = [0, 1, 37, 64, 13, 50, 3, 257];
const CLICK_BANDS: [f64; 4] = [100.0, 500.0, 2_000.0, 10_000.0];
const TONE_HZ: f64 = 1_000.0;
const LOG_LOW_HZ: f64 = 40.0;
const LOG_HIGH_HZ: f64 = 16_000.0;
const LONGEST_INDEX: usize = 0;
const TILT_INDEX: usize = 1;
const FEEDBACK_INDEX: usize = 2;

fn rate_of(hz: u32) -> NonZeroU32 {
    NonZeroU32::new(hz).expect("a nonzero rate")
}

fn fft_len() -> FftLen {
    FftLen::new(FFT).expect("2048 is an FFT length")
}

fn longest(seconds: f64) -> Longest {
    Longest::checked(seconds).expect("a longest delay in range")
}

fn tilt(value: f32) -> Tilt {
    Tilt::checked(value).expect("a tilt in range")
}

fn feedback(value: f32) -> Feedback {
    Feedback::checked(value).expect("a feedback below unity")
}

fn param(index: usize, value: f64) -> FxParamChange {
    FxParamChange { index, value }
}

fn frames(count: u32) -> usize {
    usize::try_from(count).expect("a frame count fits usize")
}

fn index_f64(frame: usize) -> f64 {
    f64::from(u32::try_from(frame).expect("a test frame fits u32"))
}

fn sample(value: f64) -> f32 {
    value.to_f32().expect("a test sample fits f32")
}

fn config(longest_s: f64, max_s: f64, tilt_v: f32, feedback_v: f32) -> SpectralDelayConfig {
    SpectralDelayConfig::builder()
        .fft_len(fft_len())
        .max_delay(longest(max_s))
        .longest(longest(longest_s))
        .tilt(tilt(tilt_v))
        .feedback(feedback(feedback_v))
        .build()
        .expect("longest fits max delay")
}

fn effect(longest_s: f64, max_s: f64, tilt_v: f32, feedback_v: f32) -> SpectralDelay {
    SpectralDelay::new(
        rate_of(RATE),
        rate_of(MAX_RATE),
        config(longest_s, max_s, tilt_v, feedback_v),
        &pools(),
    )
    .expect("the spectral delay fits the test pools")
}

fn process_stereo(effect: &mut SpectralDelay, left: &[f32], right: &[f32]) -> [Vec<f32>; 2] {
    let mut wet = [vec![0.0; left.len()], vec![0.0; right.len()]];
    let [out_left, out_right] = &mut wet;
    effect
        .process([left, right], [out_left, out_right])
        .expect("equal stereo fixture planes");
    wet
}

fn click(length: usize) -> [Vec<f32>; 2] {
    let mut left = vec![0.0; length];
    let mut right = vec![0.0; length];
    if let Some(first) = left.first_mut() {
        *first = 1.0;
    }
    if let Some(first) = right.first_mut() {
        *first = -0.5;
    }
    [left, right]
}

fn burst(length: usize, hz: f64, burst_frames: usize) -> [Vec<f32>; 2] {
    let wave = Wave::Sine { hz, peak: 16_384 };
    let plane: Vec<f32> = (0..length)
        .map(|frame| {
            if frame >= burst_frames {
                return 0.0;
            }
            f32::from(wave.sample(frame, RATE)) / 32_768.0
        })
        .collect();
    [plane.clone(), plane]
}

fn music(length: usize) -> [Vec<f32>; 2] {
    let left: Vec<f32> = (0..length)
        .map(|frame| {
            let t = index_f64(frame) / f64::from(RATE);
            sample(
                0.12 * ((TAU * 80.0 * t).sin()
                    + (TAU * 440.0 * t).sin()
                    + (TAU * 3_000.0 * t).sin()
                    + (TAU * 10_000.0 * t).sin()),
            )
        })
        .collect();
    let right: Vec<f32> = left.iter().map(|sample| -0.75 * *sample).collect();
    [left, right]
}

fn log_position(hz: f64) -> f64 {
    let span = (LOG_HIGH_HZ / LOG_LOW_HZ).ln();
    ((hz.clamp(LOG_LOW_HZ, LOG_HIGH_HZ) / LOG_LOW_HZ).ln() / span).clamp(0.0, 1.0)
}

fn delay_seconds(hz: f64, longest_s: f64, tilt_v: f32) -> f64 {
    let mut unit = log_position(hz);
    if tilt_v < 0.0 {
        unit = 1.0 - unit;
    }
    let magnitude = f64::from(tilt_v.abs());
    longest_s * ((1.0 - magnitude) + magnitude * unit)
}

fn delay_frames(hz: f64, longest_s: f64, tilt_v: f32) -> usize {
    let hops = (delay_seconds(hz, longest_s, tilt_v) * f64::from(RATE) / index_f64(HOP)).round();
    hops.to_usize().expect("a hop count fits usize") * HOP
}

fn band_peak_frame(samples: &[f32], hz: f64) -> usize {
    let window = FFT;
    let step = HOP / 2;
    let last = samples.len().saturating_sub(window);
    let (frame, energy) = (0..=last)
        .step_by(step)
        .map(|start| {
            let weighted: Vec<f32> = samples[start..start + window]
                .iter()
                .enumerate()
                .map(|(index, value)| {
                    let hann = 0.5 * (1.0 - (TAU * index_f64(index) / index_f64(window)).cos());
                    sample(f64::from(*value) * hann)
                })
                .collect();
            let energy = goertzel_magnitude(&weighted, hz, RATE);
            (start + window / 2, energy)
        })
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .expect("the render covers one analysis window");
    assert!(
        energy > f64::from(FLOOR),
        "the click carries energy near {hz} Hz"
    );
    frame
}

fn window_energy(samples: &[f32], centre: usize, hz: f64) -> f64 {
    let half = FFT / 2;
    let start = centre.saturating_sub(half);
    let end = (centre + half).min(samples.len());
    goertzel_magnitude(&samples[start..end], hz, RATE)
}

fn render_blocks(
    effect: &mut SpectralDelay,
    input: &[Vec<f32>; 2],
    blocks: &[usize],
    changes: &[(usize, FxParamChange)],
) -> [Vec<f32>; 2] {
    let length = input[0].len();
    let mut wet = [vec![0.0; length], vec![0.0; length]];
    let mut changes = changes.iter().peekable();
    let mut start = 0;
    for block in blocks.iter().cycle() {
        if start == length {
            break;
        }
        while let Some((_, change)) = changes.next_if(|(at, _)| *at == start) {
            effect.set(*change).expect("a ranged timed change");
        }
        let due = changes.peek().map_or(length, |(at, _)| *at);
        let take = if *block == 0 { due - start } else { *block };
        let end = (start + take).min(due).min(length);
        if end == start {
            continue;
        }
        let [left, right] = &mut wet;
        effect
            .process(
                [&input[0][start..end], &input[1][start..end]],
                [&mut left[start..end], &mut right[start..end]],
            )
            .expect("partitioned stereo planes");
        start = end;
    }
    wet
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|sample| sample.to_bits()).collect()
}

fn tail_bound(latency: usize, longest_s: f64, feedback_v: f32) -> usize {
    let repeats = if feedback_v <= 0.0 {
        1.0
    } else {
        (f64::from(FLOOR).ln() / f64::from(feedback_v).ln()).ceil()
    };
    let body = (longest_s * f64::from(RATE) * repeats)
        .ceil()
        .to_usize()
        .expect("a finite tail frame count");
    2 * latency + body
}

fn assert_near_time(actual: usize, expected: usize, what: &str) {
    let slack = HOP;
    assert!(
        actual.abs_diff(expected) <= slack,
        "{what}: peak {actual} vs expected {expected} within {slack} frames"
    );
}

#[kithara::test]
fn spectral_delay_controls_admit_their_bounds_and_refuse_out_of_range_values() {
    assert_eq!(Longest::default(), Longest::DEFAULT);
    assert_eq!(Tilt::default(), Tilt::DEFAULT);
    assert!((f64::from(Longest::MIN) - 0.001).abs() < f64::EPSILON);
    assert!((f64::from(Longest::MAX) - 2.0).abs() < f64::EPSILON);
    assert!((f64::from(Longest::DEFAULT) - 0.25).abs() < f64::EPSILON);
    assert!((f32::from(Tilt::MIN) + 1.0).abs() < f32::EPSILON);
    assert!((f32::from(Tilt::MAX) - 1.0).abs() < f32::EPSILON);
    assert_eq!(f32::from(Tilt::DEFAULT), 0.0);
    for bad in [
        f64::from(Longest::MIN).next_down(),
        f64::from(Longest::MAX).next_up(),
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ] {
        assert!(Longest::checked(bad).is_none(), "refuse longest {bad}");
    }
    for ok in [
        f64::from(Longest::MIN),
        f64::from(Longest::MAX),
        f64::from(Longest::DEFAULT),
        1.0,
    ] {
        assert_eq!(
            f64::from(Longest::checked(ok).expect("admitted longest")).to_bits(),
            ok.to_bits()
        );
    }
    for bad in [
        f32::from(Tilt::MIN).next_down(),
        f32::from(Tilt::MAX).next_up(),
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ] {
        assert!(Tilt::checked(bad).is_none(), "refuse tilt {bad}");
    }
    for ok in [
        f32::from(Tilt::MIN),
        f32::from(Tilt::MAX),
        f32::from(Tilt::DEFAULT),
        0.5,
    ] {
        assert_eq!(
            f32::from(Tilt::checked(ok).expect("admitted tilt")).to_bits(),
            ok.to_bits()
        );
    }
}

#[kithara::test]
fn spectral_delay_config_keeps_declared_defaults_and_refuses_longest_past_max_delay() {
    let defaults = SpectralDelayConfig::default();
    let built = SpectralDelayConfig::builder()
        .build()
        .expect("builder defaults");
    assert_eq!(defaults.fft_len(), fft_len());
    assert_eq!(built.fft_len(), fft_len());
    assert_eq!(defaults.max_delay(), Longest::MAX);
    assert_eq!(defaults.longest(), Longest::DEFAULT);
    assert_eq!(defaults.tilt(), Tilt::DEFAULT);
    assert_eq!(defaults.feedback(), Feedback::MIN);
    assert_eq!(built.longest(), defaults.longest());
    assert_eq!(built.tilt(), defaults.tilt());
    assert_eq!(built.feedback(), defaults.feedback());
    assert_eq!(built.max_delay(), defaults.max_delay());
    let from_default = SpectralDelay::new(rate_of(RATE), rate_of(MAX_RATE), defaults, &pools())
        .expect("default spectral delay");
    let from_builder = SpectralDelay::new(rate_of(RATE), rate_of(MAX_RATE), built, &pools())
        .expect("builder-default spectral delay");
    assert_eq!(from_default.latency(), FFT);
    assert_eq!(from_builder.latency(), FFT);
    assert!(
        SpectralDelayConfig::builder()
            .max_delay(longest(0.25))
            .longest(longest(1.0))
            .build()
            .is_err(),
        "longest past max delay is refused"
    );
}

#[kithara::test]
fn max_delay_fitting_keeps_the_history_inside_the_byte_budget() {
    let seconds = |bytes: usize, hz: u32| {
        f64::from(SpectralDelayConfig::max_delay_fitting(bytes, rate_of(hz)))
    };
    assert_eq!(seconds(8 * 1024 * 1024, 192_000), 261_632.0 / 192_000.0);
    assert_eq!(seconds(2 * 1024 * 1024, 768_000), 65_024.0 / 768_000.0);
    assert_eq!(
        SpectralDelayConfig::max_delay_fitting(usize::MAX, rate_of(48_000)),
        Longest::MAX
    );
    assert_eq!(
        SpectralDelayConfig::max_delay_fitting(0, rate_of(48_000)),
        Longest::MIN
    );
}

#[kithara::test]
fn spectral_delay_descriptors_are_longest_tilt_and_feedback() {
    let mut delay = effect(0.25, 2.0, 0.0, 0.0);
    let descriptors = DeckEffect::parameters(&delay).to_vec();
    assert_eq!(descriptors.len(), 3);
    let expected = [
        (
            f64::from(Longest::MIN)..=f64::from(Longest::MAX),
            FxParamUnit::Seconds,
            FxParamMapping::Log,
        ),
        (
            f64::from(f32::from(Tilt::MIN))..=f64::from(f32::from(Tilt::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(Feedback::MIN))..=f64::from(f32::from(Feedback::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
    ];
    for (descriptor, (range, unit, mapping)) in descriptors.iter().zip(expected) {
        assert_eq!(descriptor.range(), &range);
        assert_eq!(descriptor.unit(), unit);
        assert_eq!(descriptor.mapping(), Some(mapping));
        assert!(descriptor.contains(*range.start()) && descriptor.contains(*range.end()));
        assert!(!descriptor.contains(f64::NAN));
    }
    delay
        .set(param(LONGEST_INDEX, 1.0))
        .expect("longest in range");
    delay
        .set(param(TILT_INDEX, f64::from(TILT_HIGHS_LAST)))
        .expect("tilt in range");
    delay
        .set(param(FEEDBACK_INDEX, f64::from(FEEDBACK_HALF)))
        .expect("feedback in range");
    assert_eq!(DeckEffect::parameters(&delay), descriptors.as_slice());
}

#[kithara::test]
#[case(TILT_HIGHS_LAST)]
#[case(TILT_LOWS_LAST)]
#[case(TILT_FLAT)]
fn a_click_leaves_each_band_after_the_tilt_delay(#[case] tilt_v: f32) {
    let length = FFT + frames(RATE) + FFT;
    let input = click(length);
    let mut delay = effect(LONGEST_CLICK, 2.0, tilt_v, 0.0);
    assert_eq!(delay.latency(), FFT);
    let wet = process_stereo(&mut delay, &input[0], &input[1]);
    let peaks: Vec<usize> = CLICK_BANDS
        .iter()
        .map(|&hz| band_peak_frame(&wet[0], hz))
        .collect();
    for (hz, peak) in CLICK_BANDS.iter().zip(&peaks) {
        let expected = delay.latency() + delay_frames(*hz, LONGEST_CLICK, tilt_v);
        assert_near_time(*peak, expected, &format!("tilt {tilt_v} at {hz} Hz"));
    }
    if tilt_v > 0.0 {
        assert!(
            peaks.windows(2).all(|pair| pair[0] < pair[1]),
            "highs last keeps rising band order: {peaks:?}"
        );
        let spread = peaks[3].saturating_sub(peaks[0]);
        assert!(
            spread > frames(RATE) / 2,
            "10 kHz leaves about one second after 100 Hz, spread {spread}"
        );
    } else if tilt_v < 0.0 {
        assert!(
            peaks.windows(2).all(|pair| pair[0] > pair[1]),
            "lows last reverses band order: {peaks:?}"
        );
        let spread = peaks[0].saturating_sub(peaks[3]);
        assert!(
            spread > frames(RATE) / 2,
            "100 Hz leaves about one second after 10 kHz, spread {spread}"
        );
    } else {
        let expected = delay.latency() + delay_frames(TONE_HZ, LONGEST_CLICK, TILT_FLAT);
        for peak in &peaks {
            assert_near_time(*peak, expected, "flat tilt");
        }
        let latest = *peaks.iter().max().expect("four band peaks");
        let earliest = *peaks.iter().min().expect("four band peaks");
        assert!(
            latest.saturating_sub(earliest) <= HOP,
            "flat tilt keeps every band together: {peaks:?}"
        );
    }
}

#[kithara::test]
fn feedback_repeats_a_tone_burst_six_db_down_at_each_assigned_delay() {
    const LONGEST: f64 = 0.25;
    const BURST: usize = 2_400;
    let tone_delay = delay_frames(TONE_HZ, LONGEST, TILT_FLAT);
    let first = FFT + tone_delay;
    let length = first + 4 * tone_delay + FFT;
    let input = burst(length, TONE_HZ, BURST);
    let mut delay = effect(LONGEST, 2.0, TILT_FLAT, FEEDBACK_HALF);
    let wet = process_stereo(&mut delay, &input[0], &input[1]);
    let burst_centre = first + BURST / 2;
    assert_near_time(
        band_peak_frame(&wet[0], TONE_HZ),
        burst_centre,
        "first 1 kHz echo",
    );
    let energies: Vec<f64> = (1..=3)
        .map(|repeat| window_energy(&wet[0], burst_centre + (repeat - 1) * tone_delay, TONE_HZ))
        .collect();
    assert!(
        energies.iter().all(|energy| *energy > f64::from(FLOOR)),
        "each echo carries the 1 kHz burst: {energies:?}"
    );
    for pair in energies.windows(2) {
        let ratio_db = 20.0 * (pair[1] / pair[0]).log10();
        assert!(
            (ratio_db + 6.0).abs() <= REPEAT_DB,
            "repeat ratio {ratio_db} dB, energies {energies:?}"
        );
    }
}

#[kithara::test]
fn zero_hop_feedback_sums_the_coincident_repeats() {
    let input = music(8_192);
    let mut dry = effect(0.001, 0.25, TILT_FLAT, 0.0);
    let mut feedback = effect(0.001, 0.25, TILT_FLAT, FEEDBACK_HALF);
    let dry = process_stereo(&mut dry, &input[0], &input[1]);
    let wet = process_stereo(&mut feedback, &input[0], &input[1]);
    for (dry, wet) in dry.iter().zip(&wet) {
        assert!(dry.iter().any(|sample| sample.abs() > FLOOR));
        assert!(
            dry.iter()
                .zip(wet)
                .all(|(dry, wet)| (wet - 2.0 * dry).abs() < 1e-5)
        );
    }
}

#[kithara::test]
fn a_timed_tilt_change_is_bit_identical_across_block_partitions() {
    const CHANGE_AT: usize = 4096 + 37;
    const LONGEST_AT: usize = CHANGE_AT + 1_000;
    const FEEDBACK_AT: usize = CHANGE_AT + 2_000;
    let length = FEEDBACK_AT + FFT + frames(RATE / 2);
    let input = music(length);
    let changes = [
        (CHANGE_AT, param(TILT_INDEX, f64::from(TILT_HIGHS_LAST))),
        (LONGEST_AT, param(LONGEST_INDEX, 0.5)),
        (FEEDBACK_AT, param(FEEDBACK_INDEX, f64::from(FEEDBACK_HALF))),
    ];
    let mut regular = effect(0.25, 2.0, TILT_FLAT, 0.0);
    let mut uneven = effect(0.25, 2.0, TILT_FLAT, 0.0);
    let left = render_blocks(&mut regular, &input, &REGULAR, &changes);
    let right = render_blocks(&mut uneven, &input, &IRREGULAR, &changes);
    assert_eq!(bits(&left[0]), bits(&right[0]), "left partition identity");
    assert_eq!(bits(&left[1]), bits(&right[1]), "right partition identity");
    let mut unchanged = effect(0.25, 2.0, TILT_FLAT, 0.0);
    let baseline = render_blocks(&mut unchanged, &input, &REGULAR, &[]);
    let first_diff = left[0]
        .iter()
        .zip(&baseline[0])
        .position(|(changed, plain)| changed.to_bits() != plain.to_bits());
    assert!(
        first_diff.is_some_and(|frame| (CHANGE_AT..=CHANGE_AT + HOP).contains(&frame)),
        "timed tilt takes effect within one hop: {first_diff:?}"
    );
}

#[kithara::test]
fn timed_longest_and_feedback_changes_each_take_effect_after_their_frame() {
    const CHANGE_AT: usize = 4096 + 37;
    let input = music(CHANGE_AT + FFT);
    let mut plain = effect(0.01, 0.25, TILT_FLAT, 0.0);
    let baseline = render_blocks(&mut plain, &input, &REGULAR, &[]);
    for change in [
        param(LONGEST_INDEX, 0.02),
        param(FEEDBACK_INDEX, f64::from(FEEDBACK_HALF)),
    ] {
        let mut changed = effect(0.01, 0.25, TILT_FLAT, 0.0);
        let wet = render_blocks(&mut changed, &input, &REGULAR, &[(CHANGE_AT, change)]);
        let same_before = wet[0][..CHANGE_AT]
            .iter()
            .zip(&baseline[0][..CHANGE_AT])
            .all(|(changed, plain)| changed.to_bits() == plain.to_bits());
        assert!(
            same_before,
            "no effect before the command at index {}",
            change.index
        );
        let first_diff = wet[0][CHANGE_AT..]
            .iter()
            .zip(&baseline[0][CHANGE_AT..])
            .position(|(changed, plain)| changed.to_bits() != plain.to_bits());
        assert!(
            first_diff.is_some_and(|frame| frame < FFT),
            "the timed change at index {} takes effect within one window: {first_diff:?}",
            change.index
        );
    }
}

#[kithara::test]
fn silence_and_tail_retirement_do_not_change_partition_identity() {
    let mut input = click(32_768);
    input[0].fill(0.0);
    input[1].fill(0.0);
    for frame in [1_003, 17_111] {
        input[0][frame] = 0.5;
        input[1][frame] = -0.25;
    }
    let mut regular = effect(0.025, 0.25, TILT_FLAT, 0.0);
    let mut uneven = effect(0.025, 0.25, TILT_FLAT, 0.0);
    let left = render_blocks(&mut regular, &input, &[64], &[]);
    let right = render_blocks(&mut uneven, &input, &[1, 37, 513, 7], &[]);
    for (left, right) in left.iter().zip(&right) {
        assert!(
            left.iter()
                .zip(right)
                .all(|(left, right)| left.to_bits() == right.to_bits())
        );
    }
}

#[kithara::test]
fn extrema_and_retune_keep_finite_output() {
    let input = music(8_192);
    let mut delay = effect(0.25, 2.0, 0.0, 0.0);
    let sweep = [
        (LONGEST_INDEX, f64::from(Longest::MIN)),
        (TILT_INDEX, f64::from(f32::from(Tilt::MIN))),
        (FEEDBACK_INDEX, f64::from(f32::from(Feedback::MAX))),
        (LONGEST_INDEX, f64::from(Longest::MAX)),
        (TILT_INDEX, f64::from(f32::from(Tilt::MAX))),
        (FEEDBACK_INDEX, f64::from(f32::from(Feedback::MIN))),
        (LONGEST_INDEX, f64::from(Longest::DEFAULT)),
        (TILT_INDEX, f64::from(f32::from(Tilt::DEFAULT))),
    ];
    let chunk = HOP;
    for (step, (index, value)) in sweep.into_iter().enumerate() {
        delay.set(param(index, value)).expect("an extrema change");
        let start = step * chunk;
        let end = (start + chunk).min(input[0].len());
        let wet = process_stereo(&mut delay, &input[0][start..end], &input[1][start..end]);
        assert!(
            wet.iter().flatten().all(|sample| sample.is_finite()),
            "finite wet at index {index} value {value}"
        );
    }
    for hz in [44_100, 96_000, 8_000, 48_000] {
        delay.retune(rate_of(hz)).expect("a prepared retune");
        assert_eq!(delay.latency(), FFT);
        let wet = process_stereo(&mut delay, &input[0], &input[1]);
        assert!(
            wet.iter().flatten().all(|sample| sample.is_finite()),
            "finite wet after retune to {hz}"
        );
    }
    assert!(
        delay.retune(rate_of(192_000)).is_err(),
        "a rate above the prepared maximum is refused"
    );
}

#[kithara::test]
fn a_region_too_small_for_the_history_is_refused() {
    let error = SpectralDelay::new(
        rate_of(RATE),
        rate_of(MAX_RATE),
        config(2.0, 2.0, 0.0, 0.0),
        &pools_with_budget(64),
    )
    .expect_err("two seconds of spectra exceed a 64-byte region");
    assert!(matches!(error, SpectralDelayError::Pool(_)));
}

#[kithara::test]
fn silent_input_reports_exhaustion_within_the_declared_tail_bound() {
    const LONGEST: f64 = 0.25;
    let mut dry = effect(LONGEST, 2.0, TILT_FLAT, 0.0);
    let input = burst(2_400, TONE_HZ, 2_400);
    let _ = process_stereo(&mut dry, &input[0], &input[1]);
    assert!(!dry.tail_exhausted());
    let bound = tail_bound(dry.latency(), LONGEST, 0.0);
    let silence = vec![0.0; bound];
    let _ = process_stereo(&mut dry, &silence, &silence);
    assert!(
        dry.tail_exhausted(),
        "zero feedback exhausts within two windows plus longest"
    );

    let mut ringing = effect(LONGEST, 2.0, TILT_FLAT, FEEDBACK_HALF);
    let _ = process_stereo(&mut ringing, &input[0], &input[1]);
    assert!(!ringing.tail_exhausted());
    let bound = tail_bound(ringing.latency(), LONGEST, FEEDBACK_HALF);
    let silence = vec![0.0; bound];
    let _ = process_stereo(&mut ringing, &silence, &silence);
    assert!(
        ringing.tail_exhausted(),
        "feedback 0.5 exhausts within the declared decay bound"
    );
}

#[kithara::test]
fn a_tilted_tail_drains_before_the_effect_reports_exhaustion() {
    const LONGEST: f64 = 0.0625;
    let mut delay = effect(LONGEST, LONGEST, TILT_HIGHS_LAST, 0.0);
    let _ = process_stereo(&mut delay, &[1.0], &[-0.5]);
    let deadline = tail_bound(delay.latency(), LONGEST, 0.0);
    let silence = vec![0.0; deadline];
    let wet = process_stereo(&mut delay, &silence, &silence);
    assert!(
        delay.tail_exhausted(),
        "the tail ends at its declared bound"
    );
    let quiet = HOP / 4;
    let tail = &wet[0][deadline - quiet..deadline];
    assert!(
        tail.iter().all(|sample| sample.abs() < FLOOR),
        "the wet output is below the floor before exhaustion: {tail:?}"
    );
}

#[kithara::test]
#[case(1.0, 964_096)]
#[case(0.25, 244_096)]
fn hop_rounding_does_not_accumulate_past_the_tail_deadline(
    #[case] longest: f64,
    #[case] deadline: usize,
) {
    let mut delay = effect(longest, 2.0, TILT_FLAT, FEEDBACK_HALF);
    assert_eq!(
        deadline,
        tail_bound(delay.latency(), longest, FEEDBACK_HALF),
        "deadline matches two windows plus longest times repeats"
    );
    let _ = process_stereo(&mut delay, &[1.0], &[-0.5]);
    let silence = vec![0.0; deadline - 1];
    let _ = process_stereo(&mut delay, &silence, &silence);
    assert!(
        !delay.tail_exhausted(),
        "tail remains active before the deadline"
    );
    let _ = process_stereo(&mut delay, &[0.0], &[0.0]);
    assert!(
        delay.tail_exhausted(),
        "{longest} seconds at 48 kHz and feedback 0.5 drains by {deadline} silent frames"
    );
}

#[kithara::test]
fn repeated_unchanged_commands_preserve_elapsed_silence() {
    const LONGEST: f64 = 0.064;
    let mut delay = effect(LONGEST, 2.0, TILT_FLAT, FEEDBACK_HALF);
    let _ = process_stereo(&mut delay, &[1.0], &[-0.5]);
    let deadline = tail_bound(delay.latency(), LONGEST, FEEDBACK_HALF);
    let mut rendered = 0;
    while rendered < deadline {
        for change in [
            param(LONGEST_INDEX, LONGEST),
            param(TILT_INDEX, f64::from(TILT_FLAT)),
            param(FEEDBACK_INDEX, f64::from(FEEDBACK_HALF)),
        ] {
            delay.set(change).expect("unchanged valid control");
        }
        let count = 257.min(deadline - rendered);
        let silence = vec![0.0; count];
        let _ = process_stereo(&mut delay, &silence, &silence);
        rendered += count;
    }
    assert!(
        delay.tail_exhausted(),
        "unchanged automation does not restart the tail"
    );
}

#[kithara::test]
fn reset_clears_history_and_shape_errors_leave_the_wet_planes() {
    let mut delay = effect(0.25, 2.0, 0.0, 0.0);
    let input = click(FFT + 512);
    let _ = process_stereo(&mut delay, &input[0], &input[1]);
    delay.reset();
    assert!(delay.tail_exhausted());
    let silence = [0.0_f32; 64];
    let wet = process_stereo(&mut delay, &silence, &silence);
    assert!(
        wet.iter()
            .flatten()
            .all(|sample| sample.to_bits() == 0.0_f32.to_bits())
    );

    let (mut left, mut right) = ([0.125_f32; 8], [-0.25_f32; 7]);
    let error = delay
        .process([&silence, &silence], [&mut left[..], &mut right[..]])
        .expect_err("mismatched wet planes");
    assert!(matches!(error, SpectralDelayError::Shape));
    assert_eq!((left, right), ([0.125; 8], [-0.25; 7]));

    for (index, value) in [
        (3, 0.0),
        (LONGEST_INDEX, f64::from(Longest::MAX).next_up()),
        (TILT_INDEX, f64::NAN),
        (
            FEEDBACK_INDEX,
            f64::from(f32::from(Feedback::MAX)).next_up(),
        ),
    ] {
        assert!(matches!(
            delay.set(param(index, value)),
            Err(SpectralDelayError::Parameter {
                index: refused,
                value: refused_value
            }) if refused == index
                && (refused_value == value || (refused_value.is_nan() && value.is_nan()))
        ));
    }
}

#[kithara::test]
fn reset_matches_a_fresh_effect_for_the_next_signal() {
    let input = music(FFT * 4);
    let mut used = effect(0.05, 0.05, TILT_HIGHS_LAST, FEEDBACK_HALF);
    let primed = process_stereo(&mut used, &input[0], &input[1]);
    assert!(
        primed
            .iter()
            .flatten()
            .any(|sample| sample.to_bits() != 0.0_f32.to_bits()),
        "the first pass writes non-zero history"
    );
    used.reset();
    let after_reset = process_stereo(&mut used, &input[0], &input[1]);
    let mut fresh = effect(0.05, 0.05, TILT_HIGHS_LAST, FEEDBACK_HALF);
    let expected = process_stereo(&mut fresh, &input[0], &input[1]);
    assert_eq!(bits(&after_reset[0]), bits(&expected[0]));
    assert_eq!(bits(&after_reset[1]), bits(&expected[1]));
}
