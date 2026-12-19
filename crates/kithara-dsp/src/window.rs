use crate::backend;

/// `output[i]` = ordered `f32` sum of the window of `2*half + 1` samples
/// centred on `input[first + i]`, edges replicated; returns the number of
/// outputs written (the common prefix of the requested centres and
/// `output`), leaving the rest of `output` untouched.
///
/// The in-range samples are summed left to right, then `input[0]` times the
/// count of missing left samples and the last sample times the count of
/// missing right samples are added in that order, including zero-count
/// products. No rolling, prefix or tree sum replaces this order, so the
/// result is bit-identical to the plain loop. The whole `input` stays the
/// halo whatever `first` and `output.len()` select. No allocation.
pub fn centred_sums(input: &[f32], half: usize, first: usize, output: &mut [f32]) -> usize {
    backend::centred::sums(input, half, first, output)
}

/// `output[i]` = largest sample of the neighbourhood of `2*half + 1` samples
/// centred on `input[first + i]`, clipped to the input and including the
/// centre; returns the number of outputs written, leaving the rest of
/// `output` untouched.
///
/// `NaN` samples never win a comparison, so a window holding only `NaN`
/// yields negative infinity; infinities and equal values compare as in
/// `>`, and no tie is resolved: the value is the maximum, not its position.
/// The whole `input` stays the halo whatever `first` and `output.len()`
/// select. No allocation.
pub fn centred_maxima(input: &[f32], half: usize, first: usize, output: &mut [f32]) -> usize {
    backend::centred::maxima(input, half, first, output)
}

#[cfg(test)]
mod tests {
    use fearless_simd::{Level, dispatch};
    use kithara_test_utils::kithara;
    use num_traits::AsPrimitive;

    use super::*;

    const HALVES: [usize; 5] = [0, 1, 2, 8, 40];
    const SIZES: [usize; 13] = [0, 1, 2, 3, 7, 8, 9, 16, 17, 33, 100, 129, 257];
    const SPECIALS: [f32; 8] = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        1e30,
    ];

    /// The contract spelled out as data: the terms of a centre are its
    /// in-range samples in index order, then `head * missing_left`, then
    /// `tail * missing_right`; the sum folds them one by one from negative
    /// zero.
    fn terms(values: &[f32], half: usize, centre: usize) -> Vec<f32> {
        let head = values.first().copied().unwrap_or(0.0);
        let tail = values.last().copied().unwrap_or(0.0);
        let low = centre.saturating_sub(half);
        let high = centre.saturating_add(half);
        let mut terms: Vec<f32> = values
            .iter()
            .enumerate()
            .filter(|&(index, _)| index >= low && index <= high)
            .map(|(_, &value)| value)
            .collect();
        let missing_left: f32 = half.saturating_sub(centre).as_();
        let missing_right: f32 = high.saturating_sub(values.len().saturating_sub(1)).as_();
        terms.push(head * missing_left);
        terms.push(tail * missing_right);
        terms
    }

    fn sums_oracle(values: &[f32], half: usize) -> Vec<f32> {
        (0..values.len())
            .map(|centre| {
                let mut total = -0.0_f32;
                for term in terms(values, half, centre) {
                    total += term;
                }
                total
            })
            .collect()
    }

    fn neighbourhood(values: &[f32], half: usize, at: usize) -> &[f32] {
        let end = at.saturating_add(half).saturating_add(1).min(values.len());
        values
            .get(at.saturating_sub(half)..end)
            .expect("the clipped window is in range")
    }

    fn maxima_oracle(values: &[f32], half: usize) -> Vec<f32> {
        (0..values.len())
            .map(|at| {
                neighbourhood(values, half, at)
                    .iter()
                    .copied()
                    .filter(|value| !value.is_nan())
                    .fold(f32::NEG_INFINITY, f32::max)
            })
            .collect()
    }

    fn candidates_oracle(values: &[f32], half: usize, threshold: f32) -> Vec<bool> {
        values
            .iter()
            .enumerate()
            .map(|(at, &centre)| {
                centre > threshold
                    && !neighbourhood(values, half, at)
                        .iter()
                        .any(|&neighbour| neighbour > centre)
            })
            .collect()
    }

    fn candidates(values: &[f32], maxima: &[f32], threshold: f32) -> Vec<bool> {
        values
            .iter()
            .zip(maxima)
            .map(|(&centre, &largest)| centre > threshold && largest <= centre)
            .collect()
    }

    type Operation = fn(&[f32], usize, usize, &mut [f32]) -> usize;

    fn sum_forms() -> Vec<(&'static str, Operation)> {
        let mut forms: Vec<(&'static str, Operation)> =
            backend::route::table::centred_sums::routes().collect();
        forms.push(("fallback", |input, half, first, output| {
            dispatch!(Level::fallback(), simd => backend::centred::sums_kernel(simd, input, half, first, output))
        }));
        forms
    }

    fn maxima_forms() -> Vec<(&'static str, Operation)> {
        let mut forms: Vec<(&'static str, Operation)> =
            backend::route::table::centred_maxima::routes().collect();
        forms.push(("fallback", |input, half, first, output| {
            dispatch!(Level::fallback(), simd => backend::centred::maxima_kernel(simd, input, half, first, output))
        }));
        forms
    }

    /// Magnitudes of 1e8 beside fractions: another association of the terms
    /// changes the rounded sum.
    fn cancelling(len: usize) -> Vec<f32> {
        (0..len)
            .map(|index| {
                let fraction: f32 = index.as_();
                match index.checked_rem(4) {
                    Some(0) => 1e8,
                    Some(1) => 0.3 + fraction * 1e-3,
                    Some(2) => -1e8,
                    _ => 0.7,
                }
            })
            .collect()
    }

    fn mixed(len: usize) -> Vec<f32> {
        SPECIALS.iter().copied().cycle().take(len).collect()
    }

    fn same(left: &[f32], right: &[f32]) {
        assert_eq!(left.len(), right.len());
        for (a, b) in left.iter().zip(right) {
            assert!(
                a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()),
                "{a} != {b}"
            );
        }
    }

    #[kithara::test]
    fn sums_match_the_ordered_oracle_bit_for_bit_in_every_form() {
        for (name, sums) in sum_forms() {
            for size in SIZES {
                for half in HALVES {
                    for values in [cancelling(size), mixed(size)] {
                        let mut output = vec![0.0; size];
                        assert_eq!(sums(&values, half, 0, &mut output), size, "{name}");
                        same(&output, &sums_oracle(&values, half));
                    }
                }
            }
        }
    }

    #[kithara::test]
    fn sums_follow_the_left_to_right_contract_order_in_every_form() {
        let values = [1e20, 1.0, -1e20, 1.0, 0.0];
        let want = [2e20, 1e20, 1.0, -1e20, -1e20];
        for (name, sums) in sum_forms() {
            let mut output = [7.0; 5];
            assert_eq!(sums(&values, 2, 0, &mut output), 5, "{name}");
            same(&output, &want);
            same(&sums_oracle(&values, 2), &want);
        }
    }

    #[kithara::test]
    fn sums_of_an_offset_range_keep_the_full_halo() {
        let values = cancelling(50);
        let want = sums_oracle(&values, 8);
        let mut output = vec![-7.0; 10];
        assert_eq!(centred_sums(&values, 8, 20, &mut output), 10);
        same(&output, want.get(20..30).expect("fixture range"));
    }

    #[kithara::test]
    fn short_and_out_of_range_outputs_write_only_the_common_prefix() {
        let values = cancelling(12);
        let want = sums_oracle(&values, 2);
        let mut output = [-7.0; 20];
        assert_eq!(centred_sums(&values, 2, 8, &mut output), 4);
        same(
            output.get(..4).expect("four written"),
            want.get(8..).expect("fixture range"),
        );
        assert!(output.iter().skip(4).all(|&value| value == -7.0));

        let mut short = [-7.0; 3];
        assert_eq!(centred_sums(&values, 2, 0, &mut short), 3);
        same(&short, want.get(..3).expect("fixture range"));
        assert_eq!(centred_sums(&values, 2, 12, &mut output), 0);
        assert_eq!(centred_sums(&values, 2, usize::MAX, &mut output), 0);
        assert_eq!(centred_sums(&[], 2, 0, &mut output), 0);
        assert_eq!(centred_maxima(&values, 2, usize::MAX, &mut output), 0);
        assert_eq!(centred_maxima(&[], 2, 0, &mut output), 0);
    }

    #[kithara::test]
    fn a_huge_half_width_does_not_overflow() {
        let values = cancelling(5);
        let mut output = [0.0; 5];
        assert_eq!(centred_maxima(&values, usize::MAX, 0, &mut output), 5);
        assert_eq!(centred_sums(&values, usize::MAX, 0, &mut output), 5);
    }

    #[kithara::test]
    fn maxima_and_candidate_masks_match_their_oracles_in_every_form() {
        for (name, maxima) in maxima_forms() {
            for size in SIZES {
                for half in HALVES {
                    for values in [cancelling(size), mixed(size)] {
                        let mut output = vec![0.0; size];
                        assert_eq!(maxima(&values, half, 0, &mut output), size, "{name}");
                        assert_eq!(output, maxima_oracle(&values, half), "{name} {size} {half}");
                        for threshold in [f32::NEG_INFINITY, 0.0, 0.5] {
                            assert_eq!(
                                candidates(&values, &output, threshold),
                                candidates_oracle(&values, half, threshold),
                                "{name} {size} {half} {threshold}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[kithara::test]
    fn chunked_outputs_keep_the_full_halo_in_every_form() {
        let values = cancelling(300);
        let largest = maxima_oracle(&values, 8);
        let sums = sums_oracle(&values, 8);
        for (name, maxima) in maxima_forms() {
            for first in (0..300).step_by(37) {
                let mut output = [0.0; 37];
                let count = maxima(&values, 8, first, &mut output);
                assert_eq!(
                    output.get(..count),
                    largest.get(first..first.saturating_add(count)),
                    "{name}"
                );
            }
        }
        for (_, sum) in sum_forms() {
            for first in (0..300).step_by(37) {
                let mut output = [0.0; 37];
                let count = sum(&values, 8, first, &mut output);
                same(
                    output.get(..count).expect("count fits"),
                    sums.get(first..first.saturating_add(count))
                        .expect("count fits"),
                );
            }
        }
    }

    #[kithara::test]
    fn the_candidate_predicate_keeps_equal_plateaus() {
        let values = [0.0, 2.0, 2.0, 2.0, 1.0, f32::NAN, 3.0, f32::NEG_INFINITY];
        let mut maxima = [0.0; 8];
        centred_maxima(&values, 1, 0, &mut maxima);
        let admitted = candidates(&values, &maxima, 0.5);
        assert_eq!(admitted, candidates_oracle(&values, 1, 0.5));
        assert_eq!(
            admitted,
            [false, true, true, true, false, false, true, false]
        );
    }

    #[kithara::test]
    fn maxima_ignore_nan_and_keep_signed_zero_ordering_neutral() {
        let values = [f32::NAN, -0.0, 0.0, f32::NAN];
        let mut maxima = [0.0; 4];
        centred_maxima(&values, 1, 0, &mut maxima);
        assert_eq!(maxima[0], 0.0);
        assert!(maxima.iter().all(|value| *value == 0.0));
    }
}
