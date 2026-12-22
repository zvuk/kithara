use std::num::NonZeroUsize;

use fearless_simd::{Level, dispatch};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{
    core::{
        constant_input, process_channel_scalar, process_kernel, process_scalar,
        run_pair_simd_chain, run_scalar_chain,
    },
    section::Section,
    split::Split,
};
use crate::{consts, filter::Response};

fn parity(channels: usize, bands: usize) {
    let count = NonZeroUsize::new(channels).expect("nonzero test channels");
    let gains: Vec<_> = (0..bands.checked_sub(1).expect("one high band"))
        .map(|index| {
            0.01 * index
                .saturating_add(1)
                .to_f64()
                .expect("bounded section index")
        })
        .collect();
    let make = || {
        gains
            .iter()
            .enumerate()
            .map(|(index, gain)| {
                Split::new(
                    count,
                    *gain,
                    gains.iter().copied().skip(index.saturating_add(1)),
                )
            })
            .collect::<Vec<Split>>()
    };
    let mut native = make();
    let mut fallback = make();
    let mut scalar = make();
    for retune in [false, true] {
        if retune {
            for splits in [&mut native, &mut fallback, &mut scalar] {
                for (index, split) in splits.iter_mut().enumerate() {
                    split.retune(
                        *gains.get(index).expect("prepared split gain") * 0.5,
                        gains
                            .iter()
                            .skip(index.saturating_add(1))
                            .map(|gain| gain * 0.5),
                    );
                }
            }
        }
        for reset in [false, true] {
            if reset {
                for split in native.iter_mut().chain(&mut fallback).chain(&mut scalar) {
                    split.reset();
                }
            }
            for frames in [0, 1, 7, 255, 256, 257, 8192, 513] {
                // The trailing zero blocks run consecutively: the long one
                // retires every section and the short one enters the
                // settled constant shortcut on this full channel/band matrix.
                let input_storage: Vec<Vec<f32>> = (0..channels)
                    .map(|channel| {
                        if frames == 8192 || frames == 513 {
                            return vec![0.0; frames];
                        }
                        [0.0, -0.0, 1.0, -0.5, f32::MIN_POSITIVE, f32::from_bits(1)]
                            .into_iter()
                            .cycle()
                            .skip(channel)
                            .take(frames)
                            .collect()
                    })
                    .collect();
                let input: Vec<&[f32]> = input_storage.iter().map(Vec::as_slice).collect();
                let mut actual_storage =
                    vec![vec![-7.0; bands.saturating_mul(frames).saturating_add(1)]; channels];
                let mut expected_storage = actual_storage.clone();
                let mut scalar_storage = actual_storage.clone();
                {
                    let mut actual: Vec<&mut [f32]> =
                        actual_storage.iter_mut().map(Vec::as_mut_slice).collect();
                    let mut expected: Vec<&mut [f32]> =
                        expected_storage.iter_mut().map(Vec::as_mut_slice).collect();
                    let mut scalar_output: Vec<&mut [f32]> =
                        scalar_storage.iter_mut().map(Vec::as_mut_slice).collect();
                    dispatch!(Level::new(), simd => process_kernel(simd, &mut native, &input, &mut actual, frames));
                    dispatch!(Level::fallback(), simd => process_kernel(simd, &mut fallback, &input, &mut expected, frames));
                    process_scalar(&mut scalar, &input, &mut scalar_output, frames);
                }
                for (actual, expected) in scalar_storage
                    .iter()
                    .flatten()
                    .zip(expected_storage.iter().flatten())
                {
                    assert_eq!(
                        actual.to_bits(),
                        expected.to_bits(),
                        "scalar channels{channels} bands{bands} frames{frames}"
                    );
                }
                for candidate in [&native, &scalar] {
                    for (actual, expected) in candidate.iter().zip(&fallback) {
                        let actual = actual
                            .lowpass
                            .iter()
                            .chain(&actual.highpass)
                            .chain(&actual.allpass);
                        let expected = expected
                            .lowpass
                            .iter()
                            .chain(&expected.highpass)
                            .chain(&expected.allpass);
                        for (actual, expected) in actual.zip(expected) {
                            assert_eq!(actual.quiet, expected.quiet);
                            for (actual, expected) in actual
                                .state1
                                .iter()
                                .chain(&actual.state2)
                                .zip(expected.state1.iter().chain(&expected.state2))
                            {
                                assert_eq!(
                                    actual.to_bits(),
                                    expected.to_bits(),
                                    "carried channels{channels} bands{bands} frames{frames}"
                                );
                            }
                        }
                    }
                }
                for (actual, expected) in actual_storage
                    .iter()
                    .flatten()
                    .zip(expected_storage.iter().flatten())
                {
                    assert_eq!(
                        actual.to_bits(),
                        expected.to_bits(),
                        "channels{channels} bands{bands} frames{frames}"
                    );
                }
            }
        }
    }
}

#[kithara::test]
#[case::bands_1_channels_1(1, 1)]
#[case::bands_1_channels_2(2, 1)]
#[case::bands_1_channels_3(3, 1)]
#[case::bands_1_channels_6(6, 1)]
#[case::bands_3_channels_1(1, 3)]
#[case::bands_3_channels_2(2, 3)]
#[case::bands_3_channels_3(3, 3)]
#[case::bands_3_channels_6(6, 3)]
#[case::bands_10_channels_1(1, 10)]
#[case::bands_10_channels_2(2, 10)]
#[case::bands_10_channels_3(3, 10)]
#[case::bands_10_channels_6(6, 10)]
fn scalar_simd_and_fallback_crossovers_keep_exact_state_across_partitions_and_retunes(
    #[case] channels: usize,
    #[case] bands: usize,
) {
    parity(channels, bands);
}

#[kithara::test]
#[case::same([0.25, 0.25], [0.0, 0.0], [0, 0])]
#[case::different_history([0.25, 0.25], [0.5, -0.5], [0, 0])]
#[case::different_quiet([0.0, 0.0], [0.0, 0.0], [0, consts::SECTION_MEMORY.saturating_sub(1)])]
#[case::signed_zero([0.0, -0.0], [0.0, 0.0], [0, 0])]
#[case::nan_payload([f32::from_bits(0x7fc0_0001); 2], [0.0, 0.0], [0, 0])]
#[case::nan_history([0.25; 2], [f64::from_bits(0x7ff8_0000_0000_0001); 2], [0, 0])]
#[case::large_input([f32::MAX; 2], [0.0, 0.0], [0, 0])]
#[case::large_history([0.25; 2], [f64::MAX; 2], [0, 0])]
fn matching_channels_keep_independent_pcm_and_history(
    #[case] values: [f32; 2],
    #[case] history: [f64; 2],
    #[case] quiet: [usize; 2],
) {
    let make = || {
        let channels = NonZeroUsize::new(2).expect("stereo");
        let mut splits = vec![
            Split::new(channels, 0.01, std::iter::once(0.02)),
            Split::new(channels, 0.02, std::iter::empty()),
        ];
        let section = splits
            .first_mut()
            .expect("prepared splits")
            .lowpass
            .first_mut()
            .expect("LR4 stage");
        section.state1.copy_from_slice(&history);
        section.quiet.copy_from_slice(&quiet);
        splits
    };
    let mut actual = make();
    let mut reference = make();
    let [first, second] = values;
    for frames in [0_usize, 1, 7, 255, 256, 257, 512] {
        let input = [vec![first; frames], vec![second; frames.saturating_add(1)]];
        let input = input.each_ref().map(Vec::as_slice);
        let length = frames.saturating_mul(3).saturating_add(1);
        let mut output = [vec![-7.0; length], vec![-7.0; length]];
        let mut expected = output.clone();
        process_scalar(
            &mut actual,
            &input,
            &mut output.each_mut().map(Vec::as_mut_slice),
            frames,
        );
        for (channel, (input, output)) in input.iter().zip(&mut expected).enumerate() {
            process_channel_scalar(&mut reference, channel, input, output, frames);
        }
        for (got, want) in output.iter().flatten().zip(expected.iter().flatten()) {
            assert_eq!(got.to_bits(), want.to_bits(), "frames{frames}");
        }
        for (got, want) in actual.iter().zip(&reference) {
            for (got, want) in got
                .lowpass
                .iter()
                .chain(&got.highpass)
                .chain(&got.allpass)
                .zip(
                    want.lowpass
                        .iter()
                        .chain(&want.highpass)
                        .chain(&want.allpass),
                )
            {
                let bits = |values: &[f64]| values.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
                assert_eq!(bits(&got.state1), bits(&want.state1));
                assert_eq!(bits(&got.state2), bits(&want.state2));
                assert_eq!(got.quiet, want.quiet);
            }
        }
    }
}

/// Script block: `(frames, per-lane input, per-lane state cycle at entry)`.
/// `None` inputs vary per frame; `Some(period)` cycles are asserted on the
/// one-frame reference before the block runs.
type Block = (usize, [Option<f32>; 2], [Option<usize>; 2]);

/// (a) consecutive settled silence blocks: `0.0`, `-0.0`, and subnormal
/// input from retired state, in odd and even lengths.
fn silence_script() -> Vec<Block> {
    let subnormal = f32::from_bits(1);
    vec![
        (8, [Some(0.0), Some(0.0)], [None, None]),
        (256, [Some(0.0), Some(0.0)], [Some(1), Some(1)]),
        (257, [Some(-0.0), Some(-0.0)], [Some(1), Some(1)]),
        (256, [Some(subnormal), Some(subnormal)], [Some(1), Some(1)]),
        (257, [Some(-0.0), Some(0.0)], [Some(1), Some(1)]),
        (255, [Some(subnormal), Some(-0.0)], [Some(1), Some(1)]),
        (257, [Some(0.0), None], [Some(1), None]),
        (255, [None, Some(0.0)], [None, None]),
        (256, [None, None], [None, None]),
    ]
}

/// (a) nonzero constant DC blocks: the warmup converges to exact steady
/// states, then odd and even blocks settle a one-sample cycle.
fn dc_script() -> Vec<Block> {
    vec![
        (1536, [Some(0.5), Some(-0.5)], [None, None]),
        (256, [Some(0.5), Some(-0.5)], [Some(1), Some(1)]),
        (257, [Some(0.5), Some(-0.5)], [Some(1), Some(1)]),
        (256, [Some(-0.5), Some(0.5)], [None, None]),
        (257, [Some(0.5), None], [None, None]),
        (256, [None, Some(-0.5)], [None, None]),
        (255, [None, None], [None, None]),
    ]
}

/// (a) Two-sample cycle blocks. Warmup locks the cycle, even blocks settle
/// `Some(2)`, and odd blocks make `frames.is_multiple_of` false so the
/// probe runs the recurrence.
fn cycle_script() -> Vec<Block> {
    let steady = std::f32::consts::E;
    vec![
        (2048, [Some(steady), Some(steady)], [None, None]),
        (256, [Some(steady), Some(steady)], [Some(2), Some(2)]),
        (257, [Some(steady), Some(steady)], [Some(2), Some(2)]),
        (255, [Some(steady), Some(steady)], [Some(2), Some(2)]),
        (512, [Some(steady), Some(steady)], [Some(2), Some(2)]),
        (257, [Some(steady), None], [Some(2), None]),
        (256, [None, None], [None, None]),
    ]
}

fn chain<const N: usize>(gain: f64) -> [Section; N] {
    let two = NonZeroUsize::MIN.saturating_add(1);
    std::array::from_fn(|_| Section::new(two, gain))
}

fn lane(frames: usize, value: Option<f32>, channel: usize) -> Vec<f32> {
    value.map_or_else(
        || {
            [0.25, -0.5, 0.75, -1.0, f32::MIN_POSITIVE, f32::from_bits(1)]
                .into_iter()
                .cycle()
                .skip(channel)
                .take(frames)
                .collect()
        },
        |value| vec![value; frames],
    )
}

/// One channel's carried state, bit-exact like the shortcut probe snapshot.
fn carried<const N: usize>(sections: &[Section; N], channel: usize) -> Vec<(u64, u64, usize)> {
    sections
        .iter()
        .map(|section| {
            let (s1, s2, quiet) = (
                section.state1.get(channel).copied().expect("state channel"),
                section.state2.get(channel).copied().expect("state channel"),
                section.quiet.get(channel).copied().expect("quiet channel"),
            );
            (s1.to_bits(), s2.to_bits(), quiet)
        })
        .collect()
}

/// Drives one scripted block through scalar, SIMD, fallback, and a
/// one-frame reference. Asserts bit-exact output, carried-state parity,
/// and the observed shortcut state cycle.
fn settled_block<const N: usize>(gain: f64, response: Response, script: &[Block]) {
    let mut scalar = chain::<N>(gain);
    let mut native = chain::<N>(gain);
    let mut fallback = chain::<N>(gain);
    let mut reference = chain::<N>(gain);
    for &(frames, [left_value, right_value], cycles) in script {
        let input: [Vec<f32>; 2] = [lane(frames, left_value, 0), lane(frames, right_value, 1)];
        assert_eq!(
            constant_input(&[&input[0], &input[1]]),
            [left_value, right_value].iter().all(Option::is_some),
            "constant classification frames{frames}"
        );
        let mut actual = input.clone();
        let mut simd_out = input.clone();
        let mut fallback_out = input.clone();
        let mut expected = input.clone();
        for (channel, out) in actual.iter_mut().enumerate() {
            run_scalar_chain(&mut scalar, channel, out.as_mut_slice(), response);
        }
        {
            let [left, right] = simd_out.each_mut().map(Vec::as_mut_slice);
            dispatch!(Level::new(), simd => run_pair_simd_chain(
                simd, &mut native, 0, [left, right], response));
        }
        {
            let [left, right] = fallback_out.each_mut().map(Vec::as_mut_slice);
            dispatch!(Level::fallback(), simd => run_pair_simd_chain(
                simd, &mut fallback, 0, [left, right], response));
        }
        let entry = [carried(&reference, 0), carried(&reference, 1)];
        let mut after_one = None;
        let mut after_two = None;
        for frame in 0..frames {
            for (channel, out) in expected.iter_mut().enumerate() {
                let one = out.get_mut(frame..=frame).expect("reference frame");
                run_scalar_chain(&mut reference, channel, one, response);
            }
            if frame == 0 {
                after_one = Some([carried(&reference, 0), carried(&reference, 1)]);
            }
            if frame == 1 {
                after_two = Some([carried(&reference, 0), carried(&reference, 1)]);
            }
        }
        let after_one = after_one.expect("first reference frame");
        let after_two = after_two.expect("second reference frame");
        for (channel, (((cycle, entry), after_one), after_two)) in cycles
            .iter()
            .zip(&entry)
            .zip(&after_one)
            .zip(&after_two)
            .enumerate()
        {
            match cycle {
                Some(1) => assert_eq!(
                    after_one, entry,
                    "settled period 1 frames{frames} channel{channel}"
                ),
                Some(_) => {
                    assert_ne!(
                        after_one, entry,
                        "two-sample cycle first step frames{frames} channel{channel}"
                    );
                    assert_eq!(
                        after_two, entry,
                        "settled period 2 frames{frames} channel{channel}"
                    );
                }
                None => {}
            }
        }
        for (label, out, sections) in [
            ("scalar", &actual, &scalar),
            ("simd", &simd_out, &native),
            ("fallback", &fallback_out, &fallback),
        ] {
            for (channel, (got, want)) in out.iter().zip(&expected).enumerate() {
                for (frame, (got, want)) in got.iter().zip(want).enumerate() {
                    assert_eq!(
                        got.to_bits(),
                        want.to_bits(),
                        "{label} output frames{frames} channel{channel} frame{frame}"
                    );
                }
                assert_eq!(
                    carried(sections, channel),
                    carried(&reference, channel),
                    "{label} carried frames{frames} channel{channel}"
                );
            }
        }
    }
}

/// Tests (a)(b)(c): settled silence, DC blocks, and a two-sample cycle
/// checking `frames.is_multiple_of`. Also checks asymmetric stereo and
/// resumed non-constant input right after shortcutted blocks.
#[kithara::test]
fn settled_constant_cycles_match_scalar_simd_and_fallback_state() {
    /// `tan(pi/8)`: constant DC converges to exact steady states within a warmup.
    const DC_GAIN: f64 = 0.414_213_562_373_095_1;
    /// `tan(pi*1000/48000)`: constant `e` locks a two-sample state cycle.
    const CYCLE_GAIN: f64 = 0.065_543_462_815_238_22;

    for response in [Response::LowPass, Response::HighPass, Response::AllPass] {
        settled_block::<2>(DC_GAIN, response, &silence_script());
        settled_block::<2>(DC_GAIN, response, &dc_script());
        settled_block::<2>(CYCLE_GAIN, response, &cycle_script());
        settled_block::<1>(DC_GAIN, response, &silence_script());
        settled_block::<1>(CYCLE_GAIN, response, &cycle_script());
    }
}
