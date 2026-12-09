use std::num::NonZeroUsize;

use kithara_test_fixtures::{
    portable::sine_440,
    unit_fixtures::{accelerate_ramp, accelerate_wave},
};
use kithara_test_utils::kithara;

use super::{
    BiquadError, DftError, MultichannelBiquad, OutOfWindow, RealDft, add_f32, affine_f32,
    correlate_f32, deinterleave_pair_f32, downmix_pair_f32, interleave_pair_f32,
    linear_interpolate_f32, max_magnitude_f32, multiply_f32, multiply_in_place_f32,
    quadratic_interpolate_f32, scale_add_f32, sine_f64, sub_f32, sum_squares_f32, tangent_f64,
};

const SPECIALS: [f32; 8] = [
    0.0,
    -0.0,
    f32::from_bits(1),
    f32::MIN_POSITIVE,
    f32::MAX,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NAN,
];
const UNWRITTEN: f32 = -1.0;

#[kithara::test(platform = apple, native)]
fn tangent_double_preserves_prefix_special_values_and_precision() {
    let input = [
        0.0,
        -0.0,
        f64::from_bits(1),
        -f64::from_bits(1),
        0.1,
        1.0,
        f64::NAN,
        f64::INFINITY,
    ];
    let mut output = [-7.0; 9];
    assert_eq!(tangent_f64(&input, &mut output), input.len());
    for (actual, input) in output.iter().zip(input) {
        let expected = input.tan();
        if input.abs() < f64::MIN_POSITIVE {
            assert_eq!(actual.to_bits(), expected.to_bits());
        } else if expected.is_nan() {
            assert!(actual.is_nan());
        } else {
            assert!((actual - expected).abs() <= 8.0 * f64::EPSILON * expected.abs());
        }
    }
    assert_eq!(output[8], -7.0);
    assert_eq!(tangent_f64(&input, &mut output[..2]), 2);
    let before = output;
    assert_eq!(tangent_f64(&[], &mut output), 0);
    assert_eq!(tangent_f64(&input, &mut []), 0);
    assert_eq!(output.map(f64::to_bits), before.map(f64::to_bits));
}

#[kithara::test(platform = apple, native)]
fn tangent_double_is_bit_identical_across_widths_offsets_and_partitions() {
    let angles = [
        0.0,
        f64::from_bits(1),
        1e-100,
        0.001,
        0.2,
        0.8,
        1.5,
        std::f64::consts::FRAC_PI_2,
    ];
    let input: Vec<_> = angles.into_iter().cycle().take(1_027).collect();
    let expected: Vec<_> = input
        .iter()
        .map(|&angle| {
            let mut output = [0.0];
            assert_eq!(tangent_f64(&[angle], &mut output), 1);
            output[0].to_bits()
        })
        .collect();
    for width in [1, 2, 3, 7, 13, 16, 31, 255, 256, 257, 1_027] {
        for offset in 0..4 {
            let mut output = vec![-7.0; input.len() + offset + 1];
            for (input, output) in input
                .chunks(width)
                .zip(output[offset..offset + input.len()].chunks_mut(width))
            {
                assert_eq!(tangent_f64(input, output), input.len());
            }
            assert_eq!(
                output[offset..offset + input.len()]
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(output[..offset].iter().all(|value| *value == -7.0));
            assert_eq!(output.last(), Some(&-7.0));
        }
    }
}

#[kithara::test(platform = apple, native)]
fn sine_double_preserves_prefix_special_values_and_precision() {
    let input = [
        0.0,
        -0.0,
        f64::from_bits(1),
        -f64::from_bits(1),
        0.1,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
        std::f64::consts::TAU,
        f64::NAN,
        f64::INFINITY,
    ];
    let mut output = [-7.0; 11];
    assert_eq!(sine_f64(&input, &mut output), input.len());
    for (actual, input) in output.iter().zip(input) {
        let expected = input.sin();
        if input.abs() < f64::MIN_POSITIVE {
            assert_eq!(actual.to_bits(), expected.to_bits());
        } else if expected.is_nan() {
            assert!(actual.is_nan());
        } else {
            assert!((actual - expected).abs() <= 8.0 * f64::EPSILON);
        }
    }
    assert_eq!(output[10], -7.0);
    assert_eq!(sine_f64(&input, &mut output[..2]), 2);
    let before = output;
    assert_eq!(sine_f64(&[], &mut output), 0);
    assert_eq!(sine_f64(&input, &mut []), 0);
    assert_eq!(output.map(f64::to_bits), before.map(f64::to_bits));
}

#[kithara::test(platform = apple, native)]
fn sine_double_is_bit_identical_across_widths_offsets_and_partitions() {
    let angles = [
        0.0,
        -0.0,
        f64::from_bits(1),
        1e-100,
        0.001,
        0.2,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
        5.5,
    ];
    let input: Vec<_> = angles.into_iter().cycle().take(1_027).collect();
    let expected: Vec<_> = input
        .iter()
        .map(|&angle| {
            let mut output = [0.0];
            assert_eq!(sine_f64(&[angle], &mut output), 1);
            output[0].to_bits()
        })
        .collect();
    for width in [1, 2, 3, 7, 13, 16, 31, 255, 256, 257, 1_027] {
        for offset in 0..4 {
            let mut output = vec![-7.0; input.len() + offset + 1];
            for (input, output) in input
                .chunks(width)
                .zip(output[offset..offset + input.len()].chunks_mut(width))
            {
                assert_eq!(sine_f64(input, output), input.len());
            }
            assert_eq!(
                output[offset..offset + input.len()]
                    .iter()
                    .map(|value| value.to_bits())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(output[..offset].iter().all(|value| *value == -7.0));
            assert_eq!(output.last(), Some(&-7.0));
        }
    }
}

/// `N` samples on the boundary `RealDft` takes its planes on.
#[repr(C, align(64))]
struct Plane<const N: usize>([f32; N]);

fn bits<const N: usize>(values: [f32; N]) -> [u32; N] {
    values.map(f32::to_bits)
}

#[kithara::test(platform = apple, native)]
fn interpolation_outputs_requested_frames(accelerate_ramp: Vec<f32>) {
    let source = accelerate_ramp;
    let positions = [0.0, 0.5, 1.0];
    let mut target = [0.0; 3];
    assert_eq!(
        linear_interpolate_f32(&source, &positions, &mut target),
        Ok(target.len())
    );
}

#[kithara::test(platform = apple, native)]
fn linear_interpolation_matches_scalar_positions(accelerate_ramp: Vec<f32>) {
    let source = accelerate_ramp;
    let positions = [1.0, 1.25, 1.5, 1.75];
    let mut target = [0.0; 4];

    assert_eq!(
        linear_interpolate_f32(&source, &positions, &mut target),
        Ok(4)
    );

    assert_eq!(target, [1.0, 1.25, 1.5, 1.75]);
}

#[kithara::test(platform = apple, native)]
fn quadratic_interpolation_matches_scalar_positions(accelerate_wave: Vec<f32>) {
    let source = accelerate_wave;
    let positions = [1.0, 1.25, 1.5, 1.75];
    let mut target = [0.0; 4];

    assert_eq!(
        quadratic_interpolate_f32(&source, &positions, &mut target),
        Ok(4)
    );

    let expected = [1.0, 0.9375, 0.75, 0.4375];
    for (actual, expected) in target.iter().zip(expected) {
        assert!((actual - expected).abs() < 0.000_001);
    }
}

#[kithara::test(platform = apple, native)]
fn interpolation_rejects_positions_outside_the_window(accelerate_ramp: Vec<f32>) {
    type Interpolate = fn(&[f32], &[f32], &mut [f32]) -> Result<usize, OutOfWindow>;
    let cases: [(&str, Interpolate, f32); 6] = [
        ("linear NaN", linear_interpolate_f32, f32::NAN),
        ("linear on the last frame", linear_interpolate_f32, 3.0),
        ("linear before the window", linear_interpolate_f32, -0.5),
        ("quadratic NaN", quadratic_interpolate_f32, f32::NAN),
        (
            "quadratic on the last frame",
            quadratic_interpolate_f32,
            3.0,
        ),
        (
            "quadratic without a left neighbour",
            quadratic_interpolate_f32,
            0.5,
        ),
    ];
    for (name, interpolate, bad) in cases {
        let mut output = [UNWRITTEN; 2];
        assert_eq!(
            interpolate(&accelerate_ramp, &[1.5, bad], &mut output),
            Err(OutOfWindow),
            "{name}"
        );
        assert_eq!(bits(output), bits([UNWRITTEN; 2]), "{name}");
    }
}

#[kithara::test(platform = apple, native)]
fn interleave_pair_writes_only_the_common_prefix() {
    let mut output = [9.0_f32; 7];
    assert_eq!(
        interleave_pair_f32(&[1.0, 2.0, 3.0, 4.0], &[-1.0, -2.0, -3.0], &mut output),
        3
    );
    assert_eq!(bits(output), bits([1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 9.0]));
}

#[kithara::test(platform = apple, native)]
fn deinterleave_pair_reads_only_whole_pairs() {
    let (mut left, mut right) = ([9.0_f32; 4], [9.0_f32; 4]);
    assert_eq!(
        deinterleave_pair_f32(&[1.0, -1.0, 2.0, -2.0, 3.0], &mut left, &mut right),
        2
    );
    assert_eq!(bits(left), bits([1.0, 2.0, 9.0, 9.0]));
    assert_eq!(bits(right), bits([-1.0, -2.0, 9.0, 9.0]));
}

#[kithara::test(platform = apple, native)]
fn downmix_pair_averages_only_whole_pairs() {
    let mut mono = [9.0_f32; 3];
    assert_eq!(downmix_pair_f32(&[1.0, 3.0, -2.0, 2.0, 5.0], &mut mono), 2);
    assert_eq!(bits(mono), bits([2.0, 0.0, 9.0]));
}

#[kithara::test(platform = apple, native)]
fn layout_moves_special_values_bit_for_bit() {
    let mut interleaved = [1.0_f32; 16];
    assert_eq!(
        interleave_pair_f32(&SPECIALS, &SPECIALS, &mut interleaved),
        8
    );
    let (mut left, mut right) = ([1.0_f32; 8], [1.0_f32; 8]);
    assert_eq!(
        deinterleave_pair_f32(&interleaved, &mut left, &mut right),
        8
    );
    assert_eq!(bits(left), bits(SPECIALS));
    assert_eq!(bits(right), bits(SPECIALS));
}

#[kithara::test(platform = apple, native)]
fn multichannel_biquad_rejects_a_shape_it_was_not_built_for() {
    let two = NonZeroUsize::MIN.saturating_add(1);
    let mut filter = MultichannelBiquad::new(two, NonZeroUsize::MIN)
        .unwrap_or_else(|err| panic!("vDSP setup: {err}"));
    let mut one = [vec![0.0_f32; 8]];
    let mut short = [vec![0.0_f32; 8], vec![0.0_f32; 4]];
    let other = MultichannelBiquad::new(NonZeroUsize::MIN, NonZeroUsize::MIN)
        .unwrap_or_else(|err| panic!("vDSP setup: {err}"));

    assert_eq!(filter.process(&mut one, 0..8), Err(BiquadError::Shape));
    assert_eq!(filter.process(&mut short, 0..8), Err(BiquadError::Shape));
    assert_eq!(
        filter.set_section(1, 0..2, [1.0, 0.0, 0.0, 0.0, 0.0]),
        Err(BiquadError::Shape)
    );
    assert_eq!(
        filter.set_section(0, 0..0, [1.0, 0.0, 0.0, 0.0, 0.0]),
        Err(BiquadError::Shape)
    );
    assert_eq!(
        filter.set_section(0, 2..3, [1.0, 0.0, 0.0, 0.0, 0.0]),
        Err(BiquadError::Shape)
    );
    assert_eq!(filter.copy_state_from(&other), Err(BiquadError::Shape));
    assert_eq!(filter.process(&mut short, 2..4), Ok(()));
}

#[kithara::test(platform = apple, native)]
fn multichannel_biquad_keeps_a_finite_prefix_before_a_future_nan() {
    let mut filter =
        MultichannelBiquad::new(NonZeroUsize::MIN, NonZeroUsize::MIN).expect("native setup");
    filter
        .set_section(0, 0..1, [1.0, 0.0, 0.0, -0.5, 0.0])
        .expect("one section");
    let mut plane = vec![1.0, 0.0, f32::NAN, 1.0e-10, 1.0];
    filter
        .process(&mut [plane.as_mut_slice()], 0..5)
        .expect("whole stream");
    assert_eq!(bits([plane[0], plane[1]]), bits([1.0, 0.5]));
    assert!(plane[2..].iter().all(|sample| sample.is_nan()));
}

#[kithara::test(platform = apple, native)]
fn multichannel_biquad_reapplying_equal_coefficients_is_bit_neutral() {
    // RBJ low-pass, 800 Hz at 44.1 kHz, Q = 1/sqrt(2).
    let w = std::f32::consts::TAU * 800.0 / 44_100.0;
    let alpha = w.sin() * std::f32::consts::FRAC_1_SQRT_2;
    let a0 = 1.0 + alpha;
    let b = (1.0 - w.cos()) / 2.0 / a0;
    let section = [b, 2.0 * b, b, -2.0 * w.cos() / a0, (1.0 - alpha) / a0];
    let mut once =
        MultichannelBiquad::new(NonZeroUsize::MIN, NonZeroUsize::MIN).expect("native setup");
    let mut repeated =
        MultichannelBiquad::new(NonZeroUsize::MIN, NonZeroUsize::MIN).expect("native setup");
    once.set_section(0, 0..1, section).expect("one section");
    repeated.set_section(0, 0..1, section).expect("one section");
    let input: Vec<f32> = (0_u16..256)
        .map(|frame| (f32::from(frame) * 0.142_5).sin())
        .collect();
    let mut expected = input.clone();
    let frames = expected.len();
    once.process(&mut [expected.as_mut_slice()], 0..frames)
        .expect("whole stream");
    let mut actual = input;
    for frame in 0..actual.len() {
        repeated
            .set_section(0, 0..1, section)
            .expect("same section");
        repeated
            .process(&mut [actual.as_mut_slice()], frame..frame + 1)
            .expect("one frame");
    }
    assert_eq!(
        actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
        expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
    );
}

#[kithara::test(platform = apple, native)]
fn multichannel_biquad_refuses_the_entire_shape_without_advancing_history() {
    let mut filter =
        MultichannelBiquad::new(NonZeroUsize::MIN.saturating_add(1), NonZeroUsize::MIN)
            .expect("native setup");
    filter
        .set_section(0, 0..2, [1.0, 0.0, 0.0, -0.5, 0.0])
        .expect("one section");
    let mut short = [vec![1.0, 0.0, 0.0], vec![0.0]];
    let before = short.clone();
    assert_eq!(filter.process(&mut short, 0..3), Err(BiquadError::Shape));
    assert_eq!(short, before);
    let mut probe = [vec![0.0; 3], vec![0.0; 3]];
    filter.process(&mut probe, 0..3).expect("complete planes");
    assert_eq!(probe, [vec![0.0; 3], vec![0.0; 3]]);
}

#[kithara::test(platform = apple, native)]
fn max_magnitude_reads_the_largest_absolute_value() {
    assert_eq!(
        max_magnitude_f32(&[0.5, -2.0, 1.0]).to_bits(),
        2.0_f32.to_bits()
    );
    assert_eq!(max_magnitude_f32(&[]).to_bits(), 0.0_f32.to_bits());
    // NaNs and subnormals have backend-specific maximum ordering.
    let specials = [
        0.0,
        -0.0,
        f32::MIN_POSITIVE,
        f32::MAX,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    for len in [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 63, 64, 66, 258, 1023, 4096,
    ] {
        let sine = &sine_440()[..len];
        let with_specials: Vec<f32> = specials
            .iter()
            .copied()
            .chain(sine.iter().copied())
            .take(len)
            .collect();
        for samples in [sine, with_specials.as_slice()] {
            let expected = samples
                .iter()
                .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
            assert_eq!(
                max_magnitude_f32(samples).to_bits(),
                expected.to_bits(),
                "native peak at {len}"
            );
        }
    }
}

#[kithara::test(platform = apple, native)]
fn real_dft_of_an_impulse_is_flat_and_doubled() {
    let dft = RealDft::new(16).unwrap_or_else(|err| panic!("vDSP setup: {err}"));
    let even = Plane([1.0_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    let odd = Plane([0.0_f32; 8]);
    let (mut re, mut im) = (Plane([UNWRITTEN; 8]), Plane([UNWRITTEN; 8]));
    assert_eq!(
        dft.execute([&even.0, &odd.0], [&mut re.0, &mut im.0]),
        Ok(())
    );
    assert_eq!(re.0, [2.0; 8], "every bin of an impulse is one, doubled");
    assert_eq!(
        im.0,
        [2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        "the Nyquist bin rides in im[0]; the rest is real"
    );
}

#[kithara::test(platform = apple, native)]
#[case::empty(0)]
#[case::single(1)]
#[case::odd(17)]
#[case::too_few_twos(24)]
fn real_dft_refuses_a_length_vdsp_has_no_setup_for(#[case] len: usize) {
    assert_eq!(RealDft::new(len).err(), Some(DftError::Setup));
}

#[kithara::test(platform = apple, native)]
fn real_dft_refuses_planes_of_another_length() {
    let dft = RealDft::new(32).unwrap_or_else(|err| panic!("vDSP setup: {err}"));
    let (even, odd, short) = (
        Plane([0.0_f32; 16]),
        Plane([0.0_f32; 16]),
        Plane([0.0_f32; 8]),
    );
    let (mut re, mut im) = (Plane([0.0_f32; 16]), Plane([0.0_f32; 16]));
    let mut short_im = Plane([0.0_f32; 15]);
    assert_eq!(
        dft.execute([&even.0, &short.0], [&mut re.0, &mut im.0]),
        Err(DftError::Shape)
    );
    assert_eq!(
        dft.execute([&even.0, &odd.0], [&mut re.0, &mut short_im.0]),
        Err(DftError::Shape)
    );
    assert_eq!(
        dft.execute([&even.0, &odd.0], [&mut re.0, &mut im.0]),
        Ok(())
    );
}

/// vDSP picks its algorithm by where the planes sit, so one off the boundary
/// could round the same frame differently.
#[kithara::test(platform = apple, native)]
#[case::even([1, 0, 0, 0])]
#[case::odd([0, 1, 0, 0])]
#[case::re([0, 0, 1, 0])]
#[case::im([0, 0, 0, 1])]
fn real_dft_refuses_a_plane_off_the_boundary(#[case] shift: [usize; 4]) {
    let dft = RealDft::new(32).unwrap_or_else(|err| panic!("vDSP setup: {err}"));
    let (even, odd) = (Plane([0.0_f32; 17]), Plane([0.0_f32; 17]));
    let (mut re, mut im) = (Plane([0.0_f32; 17]), Plane([0.0_f32; 17]));
    let [e, o, r, i] = shift;
    assert_eq!(
        dft.execute(
            [&even.0[e..e + 16], &odd.0[o..o + 16]],
            [&mut re.0[r..r + 16], &mut im.0[i..i + 16]],
        ),
        Err(DftError::Shape)
    );
    assert_eq!(
        dft.execute(
            [&even.0[..16], &odd.0[..16]],
            [&mut re.0[..16], &mut im.0[..16]]
        ),
        Ok(())
    );
}

#[kithara::test(platform = apple, native)]
fn multiply_writes_the_product_of_the_common_prefix() {
    let mut output = [UNWRITTEN; 4];
    assert_eq!(
        multiply_f32(&[1.5, -2.0, 4.0], &[2.0, 0.5, -0.25, 8.0], &mut output),
        3
    );
    assert_eq!(bits(output), bits([3.0, -1.0, -1.0, UNWRITTEN]));
    assert_eq!(multiply_f32(&[], &[1.0], &mut output), 0);
}

#[kithara::test(platform = apple)]
fn in_place_multiply_uses_the_short_side_count() {
    let mut values = [1.5, -2.0, 4.0, UNWRITTEN];
    assert_eq!(multiply_in_place_f32(&mut values, &[2.0, 0.5]), 2);
    assert_eq!(values, [3.0, -1.0, 4.0, UNWRITTEN]);
    assert_eq!(multiply_in_place_f32(&mut values[..1], &[2.0, 3.0]), 1);
    assert_eq!(values, [6.0, -1.0, 4.0, UNWRITTEN]);
    assert_eq!(multiply_in_place_f32(&mut values, &[]), 0);
    assert_eq!(values, [6.0, -1.0, 4.0, UNWRITTEN]);
}

#[kithara::test(platform = apple, native)]
fn singleton_multiply_preserves_ieee_prefix_and_tails() {
    for sample in SPECIALS.into_iter().chain([0.7, -1.5]) {
        for gain in SPECIALS.into_iter().chain([0.7, -1.5]) {
            for (sample_count, gain_count) in [(1, 1), (1, 3), (3, 1)] {
                let mut samples = [sample, -0.0, f32::from_bits(0x7f80_0001)];
                let before = samples;
                let gains = [gain, -9.0, f32::INFINITY];
                let expected = sample * gain;
                assert_eq!(
                    multiply_in_place_f32(&mut samples[..sample_count], &gains[..gain_count]),
                    1
                );
                if expected.is_nan() {
                    assert!(samples[0].is_nan());
                } else {
                    assert_eq!(samples[0].to_bits(), expected.to_bits());
                }
                assert_eq!(samples[1].to_bits(), before[1].to_bits());
                assert_eq!(samples[2].to_bits(), before[2].to_bits());
            }
        }
    }
    let mut samples = [-0.0, f32::from_bits(0x7f80_0001)];
    let before = bits(samples);
    assert_eq!(multiply_in_place_f32(&mut samples, &[]), 0);
    assert_eq!(bits(samples), before);
    assert_eq!(multiply_in_place_f32(&mut samples[..0], &[f32::NAN]), 0);
    assert_eq!(bits(samples), before);
}

#[kithara::test(platform = apple, native)]
fn correlate_slides_the_kernel_along_the_signal() {
    let signal = [1.0_f32, 2.0, 3.0, 4.0, 5.0];
    let kernel = [1.0_f32, 0.5, -1.0];
    let mut output = [UNWRITTEN; 4];
    assert_eq!(correlate_f32(&signal, &kernel, &mut output), 3);
    assert_eq!(output, [-1.0, -0.5, 0.0, UNWRITTEN]);
    let mut short = [UNWRITTEN; 2];
    assert_eq!(
        correlate_f32(&signal, &kernel, &mut short),
        2,
        "as many lags as the output holds"
    );
    assert_eq!(short, [-1.0, -0.5]);
    assert_eq!(
        correlate_f32(&kernel, &signal, &mut output),
        0,
        "a kernel longer than the signal"
    );
    assert_eq!(
        correlate_f32(&signal, &[], &mut output),
        0,
        "an empty kernel"
    );
}

#[kithara::test(platform = apple, native)]
fn sum_squares_adds_the_square_of_every_sample() {
    assert_eq!(sum_squares_f32(&[1.0, -2.0, 3.0, 0.5]), 14.25);
    assert_eq!(
        sum_squares_f32(&[]).to_bits(),
        0.0_f32.to_bits(),
        "an empty slice"
    );
    assert!(
        sum_squares_f32(&[1.0, f32::NAN]).is_nan(),
        "a NaN carries through"
    );
}

#[kithara::test(platform = apple, native)]
fn affine_scales_then_offsets_every_sample() {
    let mut x = [0.5_f32, -1.0, 2.0, 0.0];
    let expected = x.map(|value| value * -2.0 + 1.0);
    assert_eq!(affine_f32(&mut x, -2.0, 1.0), 4);
    assert_eq!(bits(x), bits(expected));
    assert_eq!(affine_f32(&mut [], -2.0, 1.0), 0, "an empty slice");
}

#[kithara::test(platform = apple, native)]
fn sub_takes_the_second_slice_from_the_common_prefix() {
    let mut x = [1.0_f32, 0.5, -2.0, UNWRITTEN];
    let y = [0.25_f32, 1.5, -3.0];
    let expected = [1.0 - 0.25, 0.5 - 1.5, -2.0 - -3.0, UNWRITTEN];
    assert_eq!(sub_f32(&mut x, &y), 3);
    assert_eq!(bits(x), bits(expected));
    assert_eq!(sub_f32(&mut x[..2], &y), 2, "the shorter minuend");
    assert_eq!(sub_f32(&mut x, &[]), 0, "an empty subtrahend");
}

#[kithara::test(platform = apple, native)]
fn scale_add_accumulates_the_scaled_common_prefix() {
    let x = [1.0_f32, -0.5, 4.0, 8.0];
    let mut acc = [0.25_f32, 1.0, -1.0];
    let expected = [0.25 + 1.0 * 0.5, 1.0 + -0.5 * 0.5, -1.0 + 4.0 * 0.5];
    assert_eq!(scale_add_f32(&x, 0.5, &mut acc), 3);
    assert_eq!(bits(acc), bits(expected));
    assert_eq!(scale_add_f32(&[], 0.5, &mut acc), 0, "an empty source");
    assert_eq!(bits(acc), bits(expected), "an empty source writes nothing");
}

#[kithara::test(platform = apple, native)]
fn add_accumulates_the_common_prefix() {
    let mut acc = [0.25_f32, 1.0, UNWRITTEN];
    assert_eq!(add_f32(&[1.0, -0.5], &mut acc), 2);
    assert_eq!(bits(acc), bits([0.25 + 1.0, 1.0 + -0.5, UNWRITTEN]));
    assert_eq!(
        add_f32(&[1.0, 2.0, 3.0, 4.0], &mut acc[..1]),
        1,
        "the shorter sum"
    );
    assert_eq!(add_f32(&[], &mut acc), 0, "an empty source");
}

#[kithara::test(platform = apple)]
fn multichannel_biquad_validates_the_mutable_borrow_before_ffi() {
    struct Plane([f32; 4]);

    impl std::ops::Deref for Plane {
        type Target = [f32];

        fn deref(&self) -> &[f32] {
            &self.0
        }
    }

    impl std::ops::DerefMut for Plane {
        fn deref_mut(&mut self) -> &mut [f32] {
            &mut self.0[..0]
        }
    }
    let mut filter =
        MultichannelBiquad::new(NonZeroUsize::MIN, NonZeroUsize::MIN).expect("identity setup");
    let mut planes = [Plane([0.25; 4])];
    assert_eq!(filter.process(&mut planes, 0..4), Err(BiquadError::Shape));

    assert_eq!(planes[0].0, [0.25; 4]);
}
