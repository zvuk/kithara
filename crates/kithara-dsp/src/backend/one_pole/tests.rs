use fearless_simd::{Level, dispatch};
use kithara_test_utils::kithara;

use super::kernel::low_pass_kernel;

type LowPass = fn(f32, &mut [f32], &mut [&mut [f32]]) -> usize;

fn parity<const CHANNELS: usize>() {
    let fallback: LowPass = |coefficient, state, planes| dispatch!(Level::fallback(), simd => low_pass_kernel(simd, coefficient, state, planes));
    let forms: Vec<(&str, LowPass)> = crate::backend::route::table::one_pole_low_pass::routes()
        .chain([("fallback", fallback)])
        .collect();
    let mut reference_state = [0.0; CHANNELS];
    let mut states = vec![reference_state; forms.len()];
    for frames in [0, 1, 2, 3, 4, 5, 7, 15, 255, 256, 257, 600] {
        let input: [Vec<f32>; CHANNELS] = std::array::from_fn(|channel| {
            [0.0, -0.0, 0.75, -0.25, 1e-30, 0.125]
                .into_iter()
                .cycle()
                .skip(channel)
                .take(frames)
                .collect()
        });
        let mut expected = input.clone();
        let mut expected_planes = expected.each_mut().map(Vec::as_mut_slice);
        assert_eq!(
            fallback(0.875, &mut reference_state, &mut expected_planes),
            frames
        );
        for ((name, run), state) in forms.iter().zip(&mut states) {
            let mut actual = input.clone();
            let mut planes = actual.each_mut().map(Vec::as_mut_slice);
            assert_eq!(run(0.875, state, &mut planes), frames, "{name}");
            for (actual, expected) in actual.iter().flatten().zip(expected.iter().flatten()) {
                assert_eq!(actual.to_bits(), expected.to_bits(), "{name}");
            }
            assert_eq!(
                state.map(f32::to_bits),
                reference_state.map(f32::to_bits),
                "{name}"
            );
        }
    }
}

#[kithara::test]
fn native_and_fallback_keep_the_same_low_pass_recursion() {
    parity::<1>();
    parity::<2>();
    parity::<3>();
    parity::<4>();
    parity::<5>();
    parity::<7>();
    parity::<8>();
    parity::<9>();
}
