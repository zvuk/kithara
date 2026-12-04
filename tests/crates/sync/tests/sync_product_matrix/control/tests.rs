use std::num::NonZeroU128;

use kithara_integration_tests::kithara;

use super::SourceSpeeds;

#[kithara::test(native)]
fn physical_source_speeds_preserve_exact_steps_and_checked_rejections() {
    let advance = "physical source advance overflows or reverses";
    let denominator = "physical source denominator overflows";
    let represented = "physical source speed cannot be represented";
    let cases = [
        (((0_u128, 1_u128), (3_u128, 2_u128)), Ok(1.5_f64)),
        (((2, 4), (8, 8)), Ok(0.5)),
        (((4, 8), (2, 2)), Ok(0.5)),
        (((1, 3), (2, 3)), Ok(1.0 / 3.0)),
        (((3, 6), (6, 6)), Ok(0.5)),
        ((((1 << 90), 1), ((1 << 90) + 1, 1)), Ok(1.0)),
        (((7, 2), (7, 2)), Err(represented)),
        (((2, 1), (1, 1)), Err(advance)),
        (((0, u128::MAX), (1, u128::MAX)), Err(denominator)),
        (((1, u128::MAX), (2, u128::MAX)), Err(advance)),
        (((0, 4), (1, 2)), Ok(0.5)),
        (((0, 16), (8, 16)), Ok(0.5)),
    ];
    let mut speeds = SourceSpeeds::default();
    for _ in 0..3 {
        for ((position, next), expected) in cases {
            let position = (
                position.0,
                NonZeroU128::new(position.1).expect("source denominator"),
            );
            let next = (
                next.0,
                NonZeroU128::new(next.1).expect("source denominator"),
            );
            assert_eq!(
                speeds.between(position, next).map(f64::to_bits),
                expected.map(f64::to_bits).map_err(str::to_owned),
                "{position:?} -> {next:?}"
            );
        }
    }
}
