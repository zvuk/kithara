use fearless_simd::Simd;

use crate::backend::route::{route, table};

pub(crate) fn attack_release(release: f32, gain: &mut f32, targets: &mut [f32]) -> usize {
    route!(table::attack_release => (release, gain, targets))
}

#[inline(always)]
pub(in crate::backend) fn attack_release_kernel<S: Simd>(
    _simd: S,
    release: f32,
    gain: &mut f32,
    targets: &mut [f32],
) -> usize {
    for target in targets.iter_mut() {
        *gain = (1.0 - *gain).mul_add(-release, 1.0);
        if *target < *gain {
            *gain = *target;
        }
        *target = *gain;
    }
    targets.len()
}

#[cfg(test)]
mod tests {
    use fearless_simd::{Level, dispatch};
    use kithara_test_utils::kithara;

    use super::*;

    type Envelope = fn(f32, &mut f32, &mut [f32]) -> usize;

    #[kithara::test]
    fn native_and_fallback_keep_the_same_recursion() {
        let fallback: Envelope = |release, gain, targets| dispatch!(Level::fallback(), simd => attack_release_kernel(simd, release, gain, targets));
        let forms: Vec<(&str, Envelope)> = table::attack_release::routes()
            .chain([("fallback", fallback)])
            .collect();
        let mut fallback_gain = 1.0;
        let mut gains = vec![1.0; forms.len()];
        for count in [0, 1, 7, 255, 256, 257, 600] {
            let input: Vec<f32> = [1.0, 0.25, 0.8, 1.0, 0.0, 0.99]
                .into_iter()
                .cycle()
                .take(count)
                .collect();
            let mut reference = input.clone();
            assert_eq!(
                fallback(0.999_583_4, &mut fallback_gain, &mut reference),
                count
            );
            for ((name, run), gain) in forms.iter().zip(&mut gains) {
                let mut actual = input.clone();
                assert_eq!(run(0.999_583_4, gain, &mut actual), count, "{name}");
                assert_eq!(
                    actual
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>(),
                    reference
                        .iter()
                        .map(|value| value.to_bits())
                        .collect::<Vec<_>>(),
                    "{name}"
                );
                assert_eq!(gain.to_bits(), fallback_gain.to_bits(), "{name}");
            }
        }
    }
}
