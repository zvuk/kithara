#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_dsp::{
    PreparedStorage,
    delay::TypedDelay,
    filter::{AllPassCascade, OnePoleLowPass, StatefulError, TypedFilter},
    pcm::Store::Checked,
};
use kithara_sample::{Bounded, RatioBound, Sample, SampleError};
use kithara_test_utils::kithara;

fn n(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("positive frame or channel count")
}

#[kithara::test]
fn first_order_filters_match_routed_stereo_impulse_decay_and_dc() {
    let rate = NonZeroU32::new(48_000).unwrap();
    let cutoff = [6_000.0; 4096];
    let g = std::f64::consts::FRAC_PI_8.tan();
    let input = [
        (0..4096).map(|i| if i == 0 { 0.75 } else { 0.0 }).collect(),
        vec![-0.25_f32; 4096],
    ];
    let mut low = OnePoleLowPass::<2>::new(0.992_187_5).unwrap();
    let mut all = AllPassCascade::<2, 1>::new();
    let mut typed_low = TypedFilter::<f32>::one_pole(n(2), n(4096), 0.992_187_5).unwrap();
    let mut typed_all = TypedFilter::<f32>::all_pass(n(2), n(4096), (1.0 - g) / (1.0 + g)).unwrap();
    let mut raw_low = input.clone();
    let mut raw_all = input.clone();
    let mut actual_low = input.map(|plane| {
        plane
            .into_iter()
            .map(|x| Sample::<f32>::new(x).unwrap())
            .collect::<Vec<_>>()
    });
    let mut actual_all = actual_low.clone();
    for range in [0..1, 1..16, 16..259, 259..4096] {
        low.process(&mut raw_low, range.clone()).unwrap();
        all.process(
            &mut raw_all,
            range.clone(),
            [&cutoff[range.clone()]; 2],
            rate,
            0.0,
        )
        .unwrap();
        typed_low
            .process(&mut actual_low, range.clone(), Checked)
            .unwrap();
        typed_all.process(&mut actual_all, range, Checked).unwrap();
    }
    for (typed, raw, tolerance) in [(actual_low, raw_low, 2e-6), (actual_all, raw_all, 1e-7)] {
        for (sample, expected) in typed.iter().flatten().zip(raw.iter().flatten()) {
            assert!((sample.get() - expected).abs() <= tolerance);
        }
    }
}

#[kithara::test]
fn a_short_ring_bounds_the_journal_even_for_long_blocks() {
    for (capacity, block) in [(1, 256), (5, 37), (31, 31), (4096, 17)] {
        let line = TypedDelay::<i64>::new(n(2), n(capacity), n(block)).unwrap();
        let history = (capacity + capacity.min(block)) * size_of::<i128>();
        let output = block * size_of::<Sample<i64>>();
        assert!(line.storage_bytes() <= 2 * (history + output));
    }
}

#[kithara::test]
fn integral_tap_without_feedback_copies_float_bits_across_wraps() {
    let values = [-0.0, f64::from_bits(1), 1.0 + f64::EPSILON, -f64::MAX];
    let mut line = TypedDelay::<f64>::new(n(1), n(2), n(4)).unwrap();
    let mut plane = [values.map(|x| Sample::<f64>::new(x).unwrap()).to_vec()];
    line.process(&mut plane, 0..4, 2.0, 0.0, Checked).unwrap();
    let mut tail = [vec![Sample::<f64>::silence().unwrap(); 2]];
    line.process(&mut tail, 0..2, 2.0, 0.0, Checked).unwrap();
    let delayed = plane[0].iter().skip(2).chain(&tail[0]);
    for (sample, expected) in delayed.zip(values) {
        assert_eq!(sample.get().to_bits(), expected.to_bits());
    }
}

#[kithara::test]
fn fractional_echo_matches_unbounded_history_across_wraps_and_tap_changes() {
    let mut line = TypedDelay::<f64>::new(n(1), n(7), n(257)).unwrap();
    let mut history = vec![0.0_f64; 7];
    for (frames, tap, feedback) in [
        (5, 1, 0.0),
        (257, 3, 0.995),
        (13, 6, -0.75),
        (7, 7, 0.5),
        (1, 2, 0.5),
        (256, 1, -0.5),
    ] {
        let fraction = if tap == 7 { 0.0 } else { 0.25 };
        let delay = f64::from(tap) + fraction;
        let mut block = vec![Sample::<f64>::silence().unwrap(); frames];
        if history.len() == 7 {
            block[0] = Sample::new(1.0 + f64::EPSILON).unwrap();
        }
        let mut expected = Vec::new();
        for x in &block {
            let index = history.len() - usize::try_from(tap).unwrap();
            let newer = history[index];
            let y = newer + fraction * (history[index - 1] - newer);
            history.push(x.get() + feedback * y);
            expected.push(y);
        }
        line.process(
            std::slice::from_mut(&mut block),
            0..frames,
            delay,
            feedback,
            Checked,
        )
        .unwrap();
        for (sample, reference) in block.iter().zip(expected) {
            assert!((sample.get() - reference).abs() < 1e-14);
        }
    }
}

#[kithara::test]
fn final_fractional_echo_rejection_restores_a_nonempty_ring_and_cursor() {
    type Unit = Sample<f64, Bounded<RatioBound<1>>>;
    let build = || TypedDelay::<f64, Bounded<RatioBound<1>>>::new(n(2), n(5), n(13)).unwrap();
    let (mut line, mut control, mut prefix) = (build(), build(), build());
    let zero = Unit::silence().unwrap();
    let quiet = Unit::new(0.125).unwrap();
    let peak = Unit::new(1.0).unwrap();
    for delay in [&mut line, &mut control, &mut prefix] {
        let mut seed = [vec![quiet, zero, quiet], vec![zero, quiet, zero]];
        delay.process(&mut seed, 0..3, 1.5, 0.5, Checked).unwrap();
    }
    let mut bad = [vec![quiet; 15], vec![zero; 15]];
    bad[1][11..13].fill(peak);
    let saved = bad.clone();
    prefix
        .process(&mut bad.clone(), 1..13, 1.5, 0.5, Checked)
        .unwrap();
    assert_eq!(
        line.process(&mut bad, 1..14, 1.5, 0.5, Checked),
        Err(StatefulError::Sample(SampleError::OutOfRange))
    );
    assert_eq!(bad, saved);
    for (tap, mut actual) in [
        (1.5, [vec![quiet; 15], vec![zero; 15]]),
        (5.0, [vec![zero; 15], vec![zero; 15]]),
    ] {
        let mut expected = actual.clone();
        line.process(&mut actual, 1..14, tap, 0.5, Checked).unwrap();
        for range in [1..3, 3..4, 4..9, 9..14] {
            control
                .process(&mut expected, range, tap, 0.5, Checked)
                .unwrap();
        }
        assert_eq!(actual, expected);
    }
}
