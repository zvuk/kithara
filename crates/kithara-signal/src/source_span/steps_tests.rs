use std::num::{NonZeroU32, NonZeroU128};

use kithara_test_utils::kithara;
use num_traits::ToPrimitive;
use proptest::{
    prelude::*,
    test_runner::{Config, TestRunner},
};

use super::{
    SourceSpan, SourceStep, SourceSteps,
    affine::{Affine, Offset},
    approach::{Approach, PreparedDenominator, exact_ratio_f64, u128_to_f64},
    mapping::{Mapping, Rational},
    quantize::{Dyadic, advance_q32, decode_positive_dyadic, nearest_q32_dyadic},
    ratio::Ratio,
};
use crate::ExponentialApproach;

#[derive(Clone, Copy, Debug)]
struct OracleSteps(OracleState);

#[derive(Clone, Copy, Debug)]
enum OracleState {
    Rational(OracleRationalSteps),
    Approach(OracleApproachSteps),
}

#[derive(Clone, Copy, Debug)]
struct OracleRationalSteps {
    whole: u128,
    rest: u128,
    denominator: u128,
    scale: f64,
    step: u128,
    step_whole: u128,
    step_rest: u128,
    advance: f64,
    change: i128,
}

#[derive(Clone, Copy, Debug)]
struct OracleApproachSteps {
    mapping: Approach,
    frame: u64,
    current: Ratio,
}

impl OracleSteps {
    fn new(mapping: Mapping) -> Option<Self> {
        Some(Self(match mapping {
            Mapping::Rational(rational) => {
                OracleState::Rational(OracleRationalSteps::new(rational)?)
            }
            Mapping::Approach(mapping) => OracleState::Approach(OracleApproachSteps {
                mapping,
                frame: 0,
                current: mapping.ratio_at(0)?,
            }),
        }))
    }

    fn next_step(&mut self) -> Option<SourceStep> {
        match &mut self.0 {
            OracleState::Rational(steps) => steps.next_step(),
            OracleState::Approach(steps) => steps.next_step(),
        }
    }
}

impl OracleRationalSteps {
    fn new(
        Rational {
            numerator,
            denominator,
            step,
            step_change,
        }: Rational,
    ) -> Option<Self> {
        let denominator = denominator.get();
        let scale = Self::u128_to_f64(denominator)?;
        let advance = Self::u128_to_f64(step)? / scale;
        Some(Self {
            whole: numerator / denominator,
            rest: numerator % denominator,
            denominator,
            scale,
            step,
            step_whole: step / denominator,
            step_rest: step % denominator,
            advance,
            change: step_change,
        })
    }

    fn accelerate(&mut self) -> Option<()> {
        let change = self.change.unsigned_abs();
        self.step = if self.change < 0 {
            self.step.checked_sub(change)?
        } else {
            self.step.checked_add(change)?
        };
        self.step_whole = self.step / self.denominator;
        self.step_rest = self.step % self.denominator;
        self.advance = Self::u128_to_f64(self.step)? / self.scale;
        Some(())
    }

    fn next_step(&mut self) -> Option<SourceStep> {
        let fraction = if self.rest == 0 {
            0.0
        } else {
            Self::u128_to_f64(self.rest)? / self.scale
        };
        let item = SourceStep {
            fraction,
            frame: u64::try_from(self.whole).ok()?,
            advance: self.advance,
        };
        self.whole = self.whole.checked_add(self.step_whole)?;
        self.rest += self.step_rest;
        if self.rest >= self.denominator {
            self.rest -= self.denominator;
            self.whole = self.whole.checked_add(1)?;
        }
        if self.change != 0 {
            self.accelerate()?;
        }
        Some(item)
    }

    fn u128_to_f64(value: u128) -> Option<f64> {
        u64::try_from(value).map_or_else(|_| value.to_f64(), |small| small.to_f64())
    }
}

impl OracleApproachSteps {
    fn next_step(&mut self) -> Option<SourceStep> {
        self.frame = self.frame.checked_add(1)?;
        let next = self.mapping.ratio_at(self.frame)?;
        let advance = next.checked_sub(self.current)?;
        let current = self.current;
        let item = SourceStep {
            frame: current.source_frame()?,
            fraction: (current.numerator % current.denominator).to_f64()?
                / current.denominator.get().to_f64()?,
            advance: advance.numerator.to_f64()? / advance.denominator.get().to_f64()?,
        };
        self.current = next;
        Some(item)
    }
}

fn join_words(words: &[u64]) -> u128 {
    u128::from(words[0]) | (u128::from(words[1]) << 64)
}

fn read_wire_ratio(words: &[u64]) -> Ratio {
    let denominator = NonZeroU128::new(join_words(&words[2..])).expect("wire ratio denominator");
    Ratio::new(join_words(words), denominator).expect("wire ratio")
}

fn mapping_of(span: SourceSpan) -> Mapping {
    let words: [u64; 24] = span.into();
    match words[1] {
        0 => Mapping::Rational(Rational {
            numerator: join_words(&words[6..8]),
            denominator: NonZeroU128::new(join_words(&words[8..10])).expect("rational denominator"),
            step: join_words(&words[10..12]),
            step_change: i128::from_le_bytes(join_words(&words[12..14]).to_le_bytes()),
        }),
        1 => {
            let offset_ratio = read_wire_ratio(&words[19..23]);
            let offset = match words[18] {
                0 => Offset::Add(offset_ratio),
                1 => Offset::Subtract(offset_ratio),
                tag => panic!("unexpected wire offset tag {tag}"),
            };
            Mapping::Approach(Approach {
                curve: ExponentialApproach::new(
                    f64::from_bits(words[6]),
                    f64::from_bits(words[7]),
                    f64::from_bits(words[8]),
                )
                .expect("wire approach curve"),
                elapsed: words[9],
                origin: read_wire_ratio(&words[10..14]),
                affine: Affine {
                    scale: read_wire_ratio(&words[14..18]),
                    offset,
                },
            })
        }
        kind => panic!("unexpected wire mapping kind {kind}"),
    }
}

fn step_bits(step: Option<SourceStep>) -> Option<(u64, u64, u64)> {
    step.map(|step| (step.frame, step.fraction.to_bits(), step.advance.to_bits()))
}

fn assert_bulk_matches_scalar(mut bulk: SourceSteps) {
    let mut scalar = bulk;
    let seed = SourceStep {
        frame: u64::MAX,
        fraction: -0.0,
        advance: 0.0,
    };
    for count in [0, 1, 7, 8, 31, 32, 33] {
        let mut output = [seed; 33];
        let written = bulk.fill(&mut output[..count]);
        let mut expected = 0;
        for value in &output[..count] {
            let Some(step) = scalar.next_step() else {
                break;
            };
            assert_eq!(step_bits(Some(*value)), step_bits(Some(step)));
            expected += 1;
        }
        assert_eq!(written, expected);
        for value in &output[written..] {
            assert_eq!(step_bits(Some(*value)), step_bits(Some(seed)));
        }
        for _ in 0..2 {
            assert_eq!(step_bits(bulk.next_step()), step_bits(scalar.next_step()));
        }
    }
}

fn assert_mapping_matches_oracle(mapping: Mapping, steps: u64, label: &str) {
    let actual = SourceSteps::new(mapping);
    let expected = OracleSteps::new(mapping);
    assert_eq!(
        actual.is_some(),
        expected.is_some(),
        "{label}: constructor Some/None mismatch for {mapping:?}",
    );
    let (Some(mut actual), Some(mut expected)) = (actual, expected) else {
        return;
    };
    assert_bulk_matches_scalar(actual);
    for idx in 0..steps {
        let got = step_bits(actual.next_step());
        let want = step_bits(expected.next_step());
        assert_eq!(got, want, "{label}: mismatch at step {idx} for {mapping:?}");
    }
}

fn assert_span_matches_oracle(span: SourceSpan, extra_steps: u64, label: &str) {
    let actual = span.source_steps();
    let expected = OracleSteps::new(mapping_of(span));
    assert_eq!(
        actual.is_some(),
        expected.is_some(),
        "{label}: constructor Some/None mismatch for {span:?}",
    );
    let (Some(mut actual), Some(mut expected)) = (actual, expected) else {
        return;
    };
    assert_bulk_matches_scalar(actual);
    let total = span.output_frames().saturating_add(extra_steps);
    for idx in 0..total {
        let got = step_bits(actual.next_step());
        let want = step_bits(expected.next_step());
        assert_eq!(got, want, "{label}: mismatch at step {idx} for {span:?}");
    }
}

fn nz128(value: u128) -> NonZeroU128 {
    NonZeroU128::new(value).expect("non-zero u128")
}

fn rate_48k() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("48 kHz")
}

fn rate_44k() -> NonZeroU32 {
    NonZeroU32::new(44_100).expect("44.1 kHz")
}

#[kithara::test]
#[case::constant_pow2(
    SourceSpan::try_from((5, 3, nz128(8), rate_48k(), 64)).expect("constant pow2")
)]
#[case::ramp_audio_rate(
    SourceSpan::try_from((100, 44_100 * 1024, 37, nz128(44_100 * 1024), rate_44k(), 64))
        .expect("ramp audio rate")
)]
#[case::approach_unscaled(
    SourceSpan::approaching(
        0,
        NonZeroU128::MIN,
        ExponentialApproach::new(1.0, 1.05, 240.0).expect("curve"),
        0,
        rate_48k(),
        64,
    )
    .expect("approach unscaled")
)]
#[case::approach_resumed_odd_origin(
    SourceSpan::approaching(
        30_001,
        nz128(3),
        ExponentialApproach::new(1.0, 1.033_333_333_333_333_4, 240.0)
            .expect("curve")
            .resumed(383)
            .expect("resumed"),
        0,
        rate_48k(),
        64,
    )
    .expect("approach resumed")
)]
#[case::approach_scaled_44k_48k(
    SourceSpan::approaching(
        1,
        nz128(3),
        ExponentialApproach::new(1.2, 0.9, 240.0).expect("curve"),
        11,
        rate_44k(),
        64,
    )
    .expect("approach")
    .scaled_from((0, NonZeroU128::MIN), (17, nz128(5)), (147, nz128(160)))
    .expect("scaled 147/160")
)]
fn oracle_parity_smoke(#[case] span: SourceSpan) {
    assert_span_matches_oracle(span, 4, "smoke");
    assert_mapping_matches_oracle(mapping_of(span), 16, "smoke-mapping");
}

enum BoundaryExpectation {
    /// B1: prepared step ratio or common denominator overflows `u128` in
    /// `SourceSteps::new`, returning `None` upfront while the oracle constructs.
    ApproachNewNone,
    /// B2/B3: prepared stepping avoids a spurious intermediate `u128` overflow
    /// in `Ratio`, yielding exact `Some` while the oracle returns `None`.
    ApproachStepSomeOverOracleNone { expected: (u64, u64, u64) },
    /// B4: `delta_q * S_n` overflows `u128` without per-frame GCD pre-cancel,
    /// returning `None` while the oracle returns `Some`.
    ApproachStepNoneOverOracleSome,
    /// B5: `RationalSteps` with `denominator > (u128::MAX / 2) + 1` where
    /// `rest + step_rest >= 2^128` carries cleanly without panic or wrap.
    RationalExactCarry { steps: usize },
}

fn exact_rational_carry_sequence(rational: Rational, count: usize) -> Vec<Option<(u64, u64, u64)>> {
    let den = rational.denominator.get();
    let scale = den.to_f64().expect("denominator f64");
    let mut whole = rational.numerator / den;
    let mut rest = rational.numerator % den;
    let mut step = rational.step;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let frame = u64::try_from(whole).ok();
        let fraction = if rest == 0 {
            0.0
        } else {
            rest.to_f64().expect("rest f64") / scale
        };
        let advance = step.to_f64().expect("step f64") / scale;
        let Some(frame) = frame else {
            out.push(None);
            continue;
        };
        let step_whole = step / den;
        let step_rest = step % den;
        let (sum_lo, overflow) = rest.overflowing_add(step_rest);
        let (next_rest, carry) = if overflow {
            (sum_lo.wrapping_sub(den), 1u128)
        } else if sum_lo >= den {
            (sum_lo - den, 1u128)
        } else {
            (sum_lo, 0u128)
        };
        let Some(next_whole) = whole
            .checked_add(step_whole)
            .and_then(|value| value.checked_add(carry))
        else {
            out.push(None);
            continue;
        };
        whole = next_whole;
        rest = next_rest;
        if rational.step_change != 0 {
            let change = rational.step_change.unsigned_abs();
            let next_step = if rational.step_change < 0 {
                step.checked_sub(change)
            } else {
                step.checked_add(change)
            };
            let Some(next_step) = next_step else {
                out.push(None);
                continue;
            };
            step = next_step;
        }
        out.push(Some((frame, fraction.to_bits(), advance.to_bits())));
    }
    out
}

fn b1_prepared_denominator_overflow_mapping() -> Mapping {
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(1.0, 2.0, 10.0).expect("curve"),
        elapsed: 0,
        origin: Ratio::new(1, nz128((1u128 << 100) + 1)).expect("origin"),
        affine: Affine::identity().expect("identity"),
    })
}

fn b2_origin_add_cancelled_by_scale_case() -> (Mapping, (u64, u64, u64)) {
    let curve = ExponentialApproach::new(1.0, 2.0, 10.0).expect("curve");
    let k = (1u128 << 21) + 1;
    let p = (1u128 << 75) + 1;
    let origin = Ratio::new(1, nz128(k * p)).expect("origin");
    let scale = Ratio::new(p, nz128(1u128 << 72)).expect("scale");
    let approach = Approach {
        curve,
        elapsed: 0,
        origin,
        affine: Affine {
            scale,
            offset: Offset::Add(Ratio::new(0, NonZeroU128::MIN).expect("zero")),
        },
    };
    let adv_1 = approach.advance_at(1).expect("adv(1)");
    let q32_1 = adv_1.at(nz128(1u128 << 32)).expect("q32 units for frame 1");
    let expected_fraction = 1.0_f64 / (k * (1u128 << 72)).to_f64().expect("den f64");
    let expected_advance =
        (q32_1 * p).to_f64().expect("adv num f64") / (1u128 << 104).to_f64().expect("adv den f64");
    (
        Mapping::Approach(approach),
        (0, expected_fraction.to_bits(), expected_advance.to_bits()),
    )
}

fn b3_whole_times_denominator_overflow_case() -> (Mapping, (u64, u64, u64)) {
    let curve = ExponentialApproach::new(1.0, 2.0, 10.0).expect("curve");
    let o_d = (1u128 << 64) + 1;
    let whole_offset = 1u128 << 40;
    let approach = Approach {
        curve,
        elapsed: 0,
        origin: Ratio::new(1, nz128(o_d)).expect("origin"),
        affine: Affine {
            scale: Ratio::new(1, NonZeroU128::MIN).expect("unit scale"),
            offset: Offset::Add(Ratio::new(whole_offset, NonZeroU128::MIN).expect("offset")),
        },
    };
    let adv_1 = approach.advance_at(1).expect("adv(1)");
    let expected_fraction = 1.0_f64 / o_d.to_f64().expect("o_d f64");
    let expected_advance = adv_1.numerator.to_f64().expect("adv num")
        / adv_1.denominator.get().to_f64().expect("adv den");
    (
        Mapping::Approach(approach),
        (
            u64::try_from(whole_offset).expect("frame u64"),
            expected_fraction.to_bits(),
            expected_advance.to_bits(),
        ),
    )
}

fn b4_delta_q_times_step_num_overflow_mapping() -> Mapping {
    let curve = ExponentialApproach::new(1.0, 2.0, 1.0).expect("curve");
    let s_n = (1u128 << 96) + 1;
    let s_d = (1u128 << 95) + 1;
    Mapping::Approach(Approach {
        curve,
        elapsed: 1_000,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine {
            scale: Ratio::new(s_n, nz128(s_d)).expect("scale"),
            offset: Offset::Add(Ratio::new(0, NonZeroU128::MIN).expect("zero")),
        },
    })
}

fn b5_rational_headroom_carry_mapping() -> Mapping {
    Mapping::Rational(Rational {
        numerator: (1u128 << 127) + (1u128 << 120),
        denominator: nz128(u128::MAX),
        step: (1u128 << 127) + (1u128 << 121),
        step_change: 17,
    })
}

#[kithara::test]
#[case::b1_prepared_denominator_overflow(
    b1_prepared_denominator_overflow_mapping(),
    BoundaryExpectation::ApproachNewNone
)]
#[case::b2_origin_add_cancelled_by_scale(
    b2_origin_add_cancelled_by_scale_case().0,
    BoundaryExpectation::ApproachStepSomeOverOracleNone {
        expected: b2_origin_add_cancelled_by_scale_case().1,
    }
)]
#[case::b3_whole_times_denominator_overflow(
    b3_whole_times_denominator_overflow_case().0,
    BoundaryExpectation::ApproachStepSomeOverOracleNone {
        expected: b3_whole_times_denominator_overflow_case().1,
    }
)]
#[case::b4_delta_q_times_step_num_overflow(
    b4_delta_q_times_step_num_overflow_mapping(),
    BoundaryExpectation::ApproachStepNoneOverOracleSome
)]
#[case::b5_rational_headroom_carry(
    b5_rational_headroom_carry_mapping(),
    BoundaryExpectation::RationalExactCarry { steps: 8 }
)]
fn non_bit_exact_boundary(#[case] mapping: Mapping, #[case] expectation: BoundaryExpectation) {
    match expectation {
        BoundaryExpectation::ApproachNewNone => {
            assert!(
                OracleSteps::new(mapping).is_some(),
                "B1 precondition: oracle must construct",
            );
            assert!(
                SourceSteps::new(mapping).is_none(),
                "B1: prepared cursor must return None when S or D overflows u128",
            );
        }
        BoundaryExpectation::ApproachStepSomeOverOracleNone { expected } => {
            let mut oracle = OracleSteps::new(mapping).expect("B2/B3 oracle constructs");
            assert_eq!(
                step_bits(oracle.next_step()),
                None,
                "B2/B3 precondition: oracle must fail on unsimplified intermediate overflow",
            );
            let mut actual = SourceSteps::new(mapping).expect("B2/B3 prepared cursor constructs");
            assert_eq!(
                step_bits(actual.next_step()),
                Some(expected),
                "B2/B3: prepared cursor must yield exact SourceStep",
            );
        }
        BoundaryExpectation::ApproachStepNoneOverOracleSome => {
            let mut oracle = OracleSteps::new(mapping).expect("B4 oracle constructs");
            assert!(
                oracle.next_step().is_some(),
                "B4 precondition: oracle must succeed via per-frame GCD cancellation",
            );
            let mut actual = SourceSteps::new(mapping).expect("B4 prepared cursor constructs");
            assert_eq!(
                step_bits(actual.next_step()),
                None,
                "B4: prepared cursor must return None on delta_q * S_n overflow",
            );
        }
        BoundaryExpectation::RationalExactCarry { steps } => {
            let Mapping::Rational(rational) = mapping else {
                panic!("expected rational mapping for B5");
            };
            let expected = exact_rational_carry_sequence(rational, steps);
            let mut actual = SourceSteps::new(mapping).expect("B5 cursor should construct");
            for (idx, want) in expected.into_iter().enumerate() {
                let got = step_bits(actual.next_step());
                assert_eq!(got, want, "B5 mismatch at step {idx}");
            }
        }
    }
}

struct Rng {
    state: u64,
}

impl Rng {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u128(&mut self) -> u128 {
        let hi = u128::from(self.next_u64());
        let lo = u128::from(self.next_u64());
        (hi << 64) | lo
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }
}

#[kithara::test]
#[case::pow2_unit(Mapping::Rational(Rational { numerator: 0, denominator: NonZeroU128::MIN, step: 1, step_change: 0 }), 32)]
#[case::pow2_q32(Mapping::Rational(Rational { numerator: (1u128 << 32) + 7, denominator: nz128(1 << 32), step: (3u128 << 31) + 5, step_change: 13 }), 64)]
#[case::pow2_wide_90(Mapping::Rational(Rational { numerator: (6_912_000_000u128 << 90) + 1, denominator: nz128(1 << 90), step: 1u128 << 90, step_change: 1 }), 64)]
#[case::pow2_wide_96(Mapping::Rational(Rational { numerator: (1u128 << 96) - 1, denominator: nz128(1 << 96), step: (1u128 << 96) + 3, step_change: -1 }), 32)]
#[case::pow2_max_127(Mapping::Rational(Rational { numerator: (1u128 << 127) - 5, denominator: nz128(1 << 127), step: (1u128 << 127) - 7, step_change: 3 }), 16)]
#[case::odd_small(Mapping::Rational(Rational { numerator: 100, denominator: nz128(3), step: 5, step_change: -1 }), 10)]
#[case::decel_hits_zero_then_underflows(Mapping::Rational(Rational { numerator: 2, denominator: nz128(7), step: 3, step_change: -1 }), 8)]
#[case::step_change_i128_min(Mapping::Rational(Rational { numerator: 9, denominator: nz128(13), step: (1u128 << 127) + 5, step_change: i128::MIN }), 4)]
#[case::step_change_i128_max(Mapping::Rational(Rational { numerator: 9, denominator: nz128(13), step: 5, step_change: i128::MAX }), 4)]
#[case::whole_u64_max_then_r1_fail(Mapping::Rational(Rational { numerator: u128::from(u64::MAX), denominator: NonZeroU128::MIN, step: 1, step_change: 0 }), 4)]
#[case::whole_u128_max_r2_fail(Mapping::Rational(Rational { numerator: u128::MAX, denominator: NonZeroU128::MIN, step: 1, step_change: 0 }), 3)]
#[case::wide_step_r2_failure(Mapping::Rational(Rational { numerator: 1, denominator: NonZeroU128::MIN, step: u128::MAX, step_change: 0 }), 3)]
#[case::carry_r3_fail(Mapping::Rational(Rational { numerator: u128::MAX, denominator: nz128(2), step: 1, step_change: 0 }), 4)]
#[case::declining_r4_fail_post_state(Mapping::Rational(Rational { numerator: 0, denominator: NonZeroU128::MIN, step: 1, step_change: -2 }), 4)]
#[case::standing_zero_step(Mapping::Rational(Rational { numerator: 5, denominator: nz128(3), step: 0, step_change: 0 }), 8)]
#[case::wide_u128_max_non_wrapping(Mapping::Rational(Rational { numerator: 5, denominator: nz128(u128::MAX), step: (1u128 << 124) + 11, step_change: -7 }), 8)]
fn rational_edge_and_failure_parity(#[case] mapping: Mapping, #[case] steps: u64) {
    assert_mapping_matches_oracle(mapping, steps, "rational_edge");
}

#[kithara::test]
#[case::accelerating_audio_100k(100_000, 44_100 * 1024, 44_100 * 1024, 17)]
#[case::decelerating_audio_100k(100_000, 44_100 * 1024, 2 * 44_100 * 1024, -17)]
#[case::accelerating_pow2_100k(100_000, 1u128 << 32, 1u128 << 32, 9_999)]
fn rational_long_ramp_parity(
    #[case] frames: u64,
    #[case] denominator: u128,
    #[case] step: u128,
    #[case] change: i128,
) {
    let steps = if cfg!(miri) { 64 } else { frames };
    let mapping = Mapping::Rational(Rational {
        numerator: denominator * 17 + 5,
        denominator: nz128(denominator),
        step,
        step_change: change,
    });
    assert_mapping_matches_oracle(mapping, steps, "long_ramp");
}

#[kithara::test]
fn rational_compositions_and_wire_roundtrip_parity() {
    let base = SourceSpan::try_from((100, 50, 3, nz128(105), rate_44k(), 64)).expect("base ramp");
    let first = base.for_output_range(0..19).expect("first half");
    let second = base.for_output_range(19..64).expect("second half");
    let joined = first.followed_by(second).expect("joined");
    assert_eq!(joined, base);

    let mut joined_steps = joined.source_steps().expect("joined steps");
    let mut first_steps = first.source_steps().expect("first steps");
    let mut second_steps = second.source_steps().expect("second steps");
    for idx in 0..19 {
        assert_eq!(
            step_bits(joined_steps.next_step()),
            step_bits(first_steps.next_step()),
            "joined vs first at {idx}",
        );
    }
    for idx in 19..64 {
        assert_eq!(
            step_bits(joined_steps.next_step()),
            step_bits(second_steps.next_step()),
            "joined vs second at {idx}",
        );
    }

    let nested = base
        .for_output_range(5..55)
        .expect("outer slice")
        .for_output_range(7..33)
        .expect("inner slice");
    let scaled = base
        .scaled_from((100, nz128(105)), (2, nz128(5)), (147, nz128(160)))
        .expect("scaled ramp");
    let constant = SourceSpan::try_from((17, 5, nz128(3), rate_48k(), 48)).expect("constant");
    let rebased = constant.rebase_output(10, 37).expect("rebased");
    let mapped = constant
        .map_output_span(0, SourceSpan::new(0, 48, rate_44k(), 48).expect("phys"))
        .expect("mapped 147/160");
    let empty = base.for_output_range(12..12).expect("empty slice");

    for (label, span) in [
        ("base", base),
        ("nested", nested),
        ("scaled", scaled),
        ("rebased", rebased),
        ("mapped", mapped),
        ("empty", empty),
    ] {
        assert_span_matches_oracle(span, 4, label);
        let words: [u64; 24] = span.into();
        let restored = SourceSpan::try_from(words).expect("wire roundtrip");
        assert_span_matches_oracle(restored, 4, "wire_roundtrip");
    }
}

#[kithara::test]
fn rational_randomized_property_parity() {
    let mut rng = Rng::new(0x51a1_e700_0000_0001);
    let cases = if cfg!(miri) { 16 } else { 512 };
    let den_choices: [u128; 10] = [
        1,
        2,
        3,
        7,
        160,
        44_100 * 1024,
        1u128 << 32,
        1u128 << 90,
        1u128 << 127,
        u128::MAX,
    ];
    for case_idx in 0..cases {
        let den = den_choices[usize::try_from(rng.range(10)).expect("den idx")];
        let frames = rng.range(24) + 1;
        let max_num = if den > (u128::MAX / 4) {
            den - 1
        } else {
            den.saturating_mul(u128::from(rng.range(1_000) + 1))
        };
        let numerator = if max_num == 0 {
            0
        } else {
            rng.next_u128() % max_num
        };
        let step = if den > (u128::MAX / 4) {
            rng.next_u128() % den
        } else {
            rng.next_u128() % den.saturating_mul(4).max(1)
        };
        let change_mag = if rng.range(3) == 0 {
            0
        } else {
            rng.next_u128() % (den / 4 + 1).max(1)
        };
        let step_change = if change_mag == 0 {
            0
        } else {
            let signed = i128::try_from(change_mag.min(i128::MAX.unsigned_abs())).expect("i128");
            if rng.range(2) == 0 { signed } else { -signed }
        };

        let rational = Rational {
            numerator,
            denominator: nz128(den),
            step,
            step_change,
        };
        if den > (u128::MAX / 2) + 1 {
            let count = usize::try_from(frames + 2).expect("count");
            let expected = exact_rational_carry_sequence(rational, count);
            let mut actual = SourceSteps::new(Mapping::Rational(rational)).expect("wide rational");
            for (idx, want) in expected.into_iter().enumerate() {
                assert_eq!(
                    step_bits(actual.next_step()),
                    want,
                    "wide rational case {case_idx} step {idx}",
                );
            }
            continue;
        }

        assert_mapping_matches_oracle(Mapping::Rational(rational), frames + 2, "prop_rational");

        if let Ok(span) =
            SourceSpan::try_from((numerator, step, step_change, nz128(den), rate_48k(), frames))
        {
            assert_span_matches_oracle(span, 2, "prop_span");
            let split = rng.range(frames + 1);
            if let Some(sliced) = span.for_output_range(split..frames) {
                assert_span_matches_oracle(sliced, 2, "prop_sliced");
            }
            if let Some(scaled) =
                span.scaled_from((0, NonZeroU128::MIN), (3, nz128(5)), (147, nz128(160)))
            {
                assert_span_matches_oracle(scaled, 2, "prop_scaled");
            }
        }
    }
}

#[kithara::test]
#[case::pos_zero(0.0, None)]
#[case::neg_zero(-0.0, None)]
#[case::neg_one(-1.0, None)]
#[case::subnormal_min(f64::from_bits(1), None)]
#[case::subnormal_max(f64::from_bits((1u64 << 52) - 1), None)]
#[case::nan(f64::NAN, None)]
#[case::pos_inf(f64::INFINITY, None)]
#[case::neg_inf(f64::NEG_INFINITY, None)]
#[case::pow2_neg_127(2.0_f64.powi(-127), Some((1, 127)))]
#[case::pow2_neg_128(2.0_f64.powi(-128), None)]
#[case::pow2_pos_127(2.0_f64.powi(127), Some((1u128 << 127, 0)))]
#[case::max_exp_75(
    f64::from_bits((u64::from(1075u32 + 75u32) << 52) | ((1u64 << 52) - 1)),
    Some((((1u128 << 53) - 1) << 75, 0))
)]
#[case::exp_76_overflow(2.0_f64.powi(128), None)]
#[case::half(0.5, Some((1, 1)))]
#[case::one(1.0, Some((1, 0)))]
#[case::three_halves(1.5, Some((3, 1)))]
#[case::one_plus_eps(1.0 + f64::EPSILON, Some(((1u128 << 52) + 1, 52)))]
fn decode_positive_dyadic_matches_ratio_try_from(
    #[case] value: f64,
    #[case] expected: Option<(u128, u32)>,
) {
    assert_eq!(decode_positive_dyadic(value), expected);
    if value > 0.0 && value.is_finite() {
        let ratio = Ratio::try_from(value).ok().map(|r| {
            assert!(r.denominator.is_power_of_two());
            (r.numerator, r.denominator.trailing_zeros())
        });
        assert_eq!(decode_positive_dyadic(value), ratio);
    }
}

#[kithara::test]
#[case::tie_half_q32(1, 33, Some(1))]
#[case::tie_three_halves_q32(3, 33, Some(2))]
#[case::below_tie_q32((1u128 << 32) - 1, 65, Some(0))]
#[case::exact_tie_wide(1u128 << 32, 65, Some(1))]
#[case::above_tie_q32((1u128 << 32) + 1, 65, Some(1))]
#[case::exact_max_shift_left((1u128 << 96) - 1, 0, Some(((1u128 << 96) - 1) << 32))]
#[case::overflow_shift_left(1u128 << 96, 0, None)]
#[case::exact_q32_max(u128::MAX, 32, Some(u128::MAX))]
#[case::round_up_from_u128_max_33(u128::MAX, 33, Some(1u128 << 127))]
#[case::round_up_from_u128_max_127(u128::MAX, 127, Some(1u128 << 33))]
fn nearest_q32_dyadic_matches_ratio_nearest_q32(
    #[case] numerator: u128,
    #[case] den_bits: u32,
    #[case] expected: Option<u128>,
) {
    assert_eq!(nearest_q32_dyadic(numerator, den_bits), expected);
    let ratio = Ratio::new(numerator, nz128(1u128 << den_bits)).expect("dyadic ratio");
    let oracle_q32 = ratio
        .nearest_q32()
        .map(|r| r.at(nz128(1u128 << 32)).expect("q32 units"));
    assert_eq!(nearest_q32_dyadic(numerator, den_bits), oracle_q32);
}

#[kithara::test]
#[case::pos_zero_transient(1, 33, 0.0, Some(1))]
#[case::neg_zero_transient(1, 33, -0.0, Some(1))]
#[case::subnormal_transient(1, 0, f64::from_bits(1), None)]
#[case::rising_crosses_half_tie(1, 0, -(0.5 * 2.0_f64.powi(-32)), Some(1u128 << 32))]
#[case::falling_crosses_half_tie(1, 0, 0.5 * 2.0_f64.powi(-32), Some((1u128 << 32) + 1))]
#[case::combine_dyadic_shift_overflow(((1u128 << 52) + 1) * 64, 52, -2.0_f64.powi(-122), None)]
#[case::integer_combined_bound(1_u128 << 63, 0, 2.0_f64.powi(-100), None)]
#[case::integer_subtracted_bound(1_u128 << 63, 0, -2.0_f64.powi(-100), None)]
#[case::integer_wide_cancellation(1_u128 << 100, 0, -2.0_f64.powi(100), Some(0))]
#[case::integer_negative_before_rounding(0, 0, -2.0_f64.powi(-34), None)]
fn advance_q32_edge_cases(
    #[case] linear_num: u128,
    #[case] t_bits: u32,
    #[case] transient: f64,
    #[case] expected: Option<u128>,
) {
    assert_eq!(
        advance_q32(
            Dyadic {
                num: linear_num,
                bits: t_bits,
            },
            transient,
        ),
        expected
    );
}

#[kithara::test]
#[case::zero(0)]
#[case::exact_limit(1_u128 << f64::MANTISSA_DIGITS)]
#[case::rounding((1_u128 << f64::MANTISSA_DIGITS) + 3)]
#[case::signed_max((1_u128 << 63) - 1)]
#[case::signed_overflow(1_u128 << 63)]
#[case::unsigned_max(u128::from(u64::MAX))]
#[case::unsigned_overflow(1_u128 << 64)]
#[case::wide_max(u128::MAX)]
fn source_integer_conversion_preserves_bits(#[case] value: u128) {
    assert_eq!(
        u128_to_f64(value).map(f64::to_bits),
        OracleRationalSteps::u128_to_f64(value).map(f64::to_bits),
    );
}

#[kithara::test]
fn advance_q32_preserves_reduced_combine_failures() {
    let strategy = (
        prop_oneof![any::<u128>(), any::<u64>().prop_map(u128::from)],
        prop_oneof![Just(0_u32), 0_u32..128],
        prop_oneof![
            any::<u64>(),
            (-1000.0_f64..1000.0_f64).prop_map(f64::to_bits)
        ],
    );
    let mut runner = TestRunner::new(Config {
        cases: if cfg!(miri) { 16 } else { 4096 },
        ..Config::default()
    });
    runner
        .run(&strategy, |(num, bits, transient_bits)| {
            let transient = f64::from_bits(transient_bits);
            let expected = (|| {
                if transient == 0.0 {
                    return nearest_q32_dyadic(num, bits);
                }
                let (correction, correction_bits) = decode_positive_dyadic(transient.abs())?;
                let cancel = num.trailing_zeros().min(bits);
                let reduced_bits = bits - cancel;
                let common_bits = reduced_bits.max(correction_bits);
                let first = (num >> cancel).checked_mul(1_u128 << (common_bits - reduced_bits))?;
                let second = correction.checked_mul(1_u128 << (common_bits - correction_bits))?;
                let combined = if transient < 0.0 {
                    first.checked_sub(second)?
                } else {
                    first.checked_add(second)?
                };
                nearest_q32_dyadic(combined, common_bits)
            })();
            prop_assert_eq!(advance_q32(Dyadic { num, bits }, transient), expected);
            Ok(())
        })
        .expect("reduced-combine parity");
}

#[kithara::test]
#[case::zero_num(0, 3 * (1u128 << 32))]
#[case::pow2_q32((1u128 << 32) - 1, 1u128 << 32)]
#[case::pow2_wide_127(u128::MAX, 1u128 << 127)]
#[case::audio_odd_small(12_345, 3 * (1u128 << 32))]
#[case::audio_160_small(147 * 999, 160 * (1u128 << 32))]
#[case::odd_gt_2p53_den_cancel(3, 3 * ((1u128 << 53) + 1))]
#[case::odd_gt_2p53_both_cancel(3 * ((1u128 << 51) + 1), 3 * (1u128 << 52))]
#[case::odd_gt_2p53_num_cancel(3 * ((1u128 << 53) + 1), 3 * (1u128 << 32))]
#[case::odd_gt_2p53_coprime(1, (1u128 << 53) + 1)]
#[case::odd_gt_2p53_common_factor((1u128 << 53) + 1, 3 * ((1u128 << 53) + 1))]
fn exact_ratio_f64_matches_reduced_ratio_bits(#[case] num: u128, #[case] den: u128) {
    let denom = PreparedDenominator::new(nz128(den)).expect("prepared den");
    let got = exact_ratio_f64(num, denom).expect("exact_ratio_f64");
    let reduced = Ratio::new(num, nz128(den)).expect("reduced ratio");
    let want = reduced.numerator.to_f64().expect("num f64")
        / reduced.denominator.get().to_f64().expect("den f64");
    assert_eq!(got.to_bits(), want.to_bits(), "num={num}, den={den}");
}

#[kithara::test]
#[case::exact_half_q32_tie_instant(1.0, 1.0 + 2.0_f64.powi(-33), 0.0, 0, 1, 1, 1, 1, 32)]
#[case::below_half_q32_instant(1.0, 1.0 + 2.0_f64.powi(-33) - f64::EPSILON, 0.0, 0, 1, 1, 1, 1, 32)]
#[case::above_half_q32_instant(1.0, 1.0 + 2.0_f64.powi(-33) + f64::EPSILON, 0.0, 0, 1, 1, 1, 1, 32)]
#[case::rising_active_q32_crossings(0.75, 1.0 + 2.0_f64.powi(-33), 16.0, 0, 1, 3, 1, 1, 64)]
#[case::falling_active_q32_crossings(1.25, 1.0 + 2.0_f64.powi(-33), 16.0, 0, 1, 3, 1, 1, 64)]
#[case::neg_zero_tau(1.2, 0.9, -0.0, 0, 5, 3, 1, 1, 32)]
#[case::equal_rates(1.05, 1.05, 240.0, 0, 30_001, 3, 1, 1, 32)]
#[case::neg_zero_transient_max_tau(1.0, 2.0, f64::MAX, 0, 1, 3, 1, 1, 16)]
#[case::target_t_bits_0(2.0, 3.0, 12.0, 0, 7, 5, 1, 1, 32)]
#[case::target_t_bits_32(1.0, 1.0 + 2.0_f64.powi(-32), 20.0, 0, 1, 3, 1, 1, 32)]
#[case::target_t_bits_53(1.0, 0.9, 240.0, 0, 1, 3, 1, 1, 32)]
#[case::target_t_bits_96(2.0_f64.powi(-95), 2.0_f64.powi(-96), 10.0, 0, 1, 1, 1, 1, 16)]
#[case::target_t_bits_127(2.0_f64.powi(-127), 2.0_f64.powi(-127), 0.0, 0, 1, 1, 1, 1, 16)]
#[case::elapsed_above_2p53(1.75, 1.25, 220.5, (1u64 << 53) + 3, 1, 3, 1, 1, 16)]
#[case::elapsed_u64_max_half(1.2, 0.9, 240.0, u64::MAX / 2, 30_001, 3, 1, 1, 16)]
#[case::wide_origin_1_shl_90(1.2, 0.9, 240.0, 11, (1u128 << 100) + 1, 1u128 << 90, 1, 2, 16)]
#[case::odd_gt_2p53_scale_den(1.0, 2.0, 0.0, 0, 3, 1, 1, 3 * ((1u128 << 53) + 1), 8)]
#[case::odd_gt_2p53_d_3_2p52(
    1.0,
    1.0 + 2.0_f64.powi(-32),
    0.0,
    0,
    3 * ((1u128 << 51) + 1),
    3 * (1u128 << 52),
    1,
    1,
    8
)]
#[case::odd_gt_2p53_delta_q_third(
    f64::from(1u32 << 22) + 1.0,
    f64::from(1u32 << 22),
    10.0,
    0,
    0,
    1,
    1,
    3,
    16
)]
fn approach_edge_parity(
    #[case] initial: f64,
    #[case] target: f64,
    #[case] time_constant: f64,
    #[case] elapsed: u64,
    #[case] origin_num: u128,
    #[case] origin_den: u128,
    #[case] scale_num: u128,
    #[case] scale_den: u128,
    #[case] steps: u64,
) {
    let mapping = Mapping::Approach(Approach {
        curve: ExponentialApproach::new(initial, target, time_constant).expect("curve"),
        elapsed,
        origin: Ratio::new(origin_num, nz128(origin_den)).expect("origin"),
        affine: Affine {
            scale: Ratio::new(scale_num, nz128(scale_den)).expect("scale"),
            offset: Offset::Add(Ratio::new(0, NonZeroU128::MIN).expect("zero")),
        },
    });
    assert_mapping_matches_oracle(mapping, steps, "approach_edge");
}

#[kithara::test]
#[case::target_2_neg_128_rejected(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(2.0_f64.powi(-128), 2.0_f64.powi(-128), 0.0).expect("curve"),
        elapsed: 0,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    4
)]
#[case::target_2_pos_127_q32_overflow(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(2.0_f64.powi(127), 2.0_f64.powi(127), 0.0).expect("curve"),
        elapsed: 0,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    4
)]
#[case::subnormal_transient_rejected(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(1.0, 1.0 + f64::EPSILON, f64::MIN_POSITIVE).expect("curve"),
        elapsed: 0,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    4
)]
#[case::elapsed_plus_frame_overflow(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(1.0, 1.25, 24.0).expect("curve"),
        elapsed: u64::MAX - 2,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    6
)]
#[case::elapsed_overflow_across_transient_blocks(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(1.0, 1.25, 24.0).expect("curve"),
        elapsed: u64::MAX - 10,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    20
)]
#[case::linear_num_overflow(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(2.0_f64.powi(100), 2.0_f64.powi(100), 0.0).expect("curve"),
        elapsed: (1u64 << 28) - 2,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    6
)]
#[case::combine_dyadic_shift_overflow(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(1.0, 1.0 + f64::EPSILON, 2.0_f64.powi(-70)).expect("curve"),
        elapsed: 60,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    10
)]
#[case::whole_u64_max_then_fail(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(1.0, 1.0, 0.0).expect("curve"),
        elapsed: 0,
        origin: Ratio::new(u128::from(u64::MAX), NonZeroU128::MIN).expect("u64 max"),
        affine: Affine::identity().expect("id"),
    }),
    4
)]
#[case::unit_elapsed_overflow_across_blocks(
    Mapping::Approach(Approach {
        curve: ExponentialApproach::new(0.75, 1.0, 24.0).expect("curve"),
        elapsed: u64::MAX - u64::try_from(crate::consts::TRANSIENT_BLOCK).expect("block") - 2,
        origin: Ratio::new(0, NonZeroU128::MIN).expect("zero"),
        affine: Affine::identity().expect("id"),
    }),
    u64::try_from(crate::consts::TRANSIENT_BLOCK).expect("block") + 4
)]
fn approach_failure_and_recovery_parity(#[case] mapping: Mapping, #[case] steps: u64) {
    assert_mapping_matches_oracle(mapping, steps, "approach_failure");
}

#[kithara::test]
#[case::rising(0.75, 0)]
#[case::falling(1.25, 0)]
#[case::settled(1.03, 200_000)]
#[case::resumed(1.03, 383)]
#[case::wide_elapsed(0.75, (1_u64 << 53) + 3)]
#[case::held(1.0, 383)]
fn unit_target_bulk_matches_the_rational_oracle(#[case] initial: f64, #[case] elapsed: u64) {
    let curve = ExponentialApproach::new(initial, 1.0, 4_800.0).expect("curve");
    let span = SourceSpan::approaching(
        (10_000_u128 << 32) + 777,
        nz128(1_u128 << 32),
        curve,
        elapsed,
        rate_48k(),
        128,
    )
    .expect("span");
    assert_span_matches_oracle(span, 4, "unit-target bulk");
}

#[kithara::test]
fn approach_transient_underflow_and_non_monotonic_recover_in_lockstep() {
    let underflow_curve =
        ExponentialApproach::new(2.0_f64.powi(-200), 1.0 + f64::EPSILON, 2.0_f64.powi(60))
            .expect("underflow curve");
    let underflow_mapping = Mapping::Approach(Approach {
        curve: underflow_curve,
        elapsed: 0,
        origin: Ratio::new(1, nz128(3)).expect("origin"),
        affine: Affine::identity().expect("id"),
    });
    let mut oracle = OracleSteps::new(underflow_mapping).expect("oracle");
    let mut actual = SourceSteps::new(underflow_mapping).expect("actual");
    let mut saw_none = false;
    let mut saw_recovery = false;
    for step in 0..8 {
        let got = step_bits(actual.next_step());
        let want = step_bits(oracle.next_step());
        assert_eq!(got, want, "underflow lockstep mismatch at step {step}");
        if want.is_none() {
            saw_none = true;
        } else if saw_none {
            saw_recovery = true;
        }
    }
    assert!(saw_none, "must exercise linear < correction underflow");
    assert!(
        saw_recovery,
        "must recover after linear < correction underflow"
    );

    let drop_curve =
        ExponentialApproach::new(2.0_f64.powi(-200), 1.0 + f64::EPSILON, 2.0_f64.powi(57))
            .expect("non-monotonic curve");
    let drop_mapping = Mapping::Approach(Approach {
        curve: drop_curve,
        elapsed: (1u64 << 22) + (1u64 << 21) - 1,
        origin: Ratio::new(1, nz128(3)).expect("origin"),
        affine: Affine::identity().expect("id"),
    });
    let mut oracle = OracleSteps::new(drop_mapping).expect("drop oracle");
    let mut actual = SourceSteps::new(drop_mapping).expect("drop actual");
    let mut saw_drop_none = false;
    for step in 0..6 {
        let got = step_bits(actual.next_step());
        let want = step_bits(oracle.next_step());
        assert_eq!(got, want, "non-monotonic mismatch at step {step}");
        if want.is_none() {
            saw_drop_none = true;
        }
    }
    assert!(saw_drop_none, "must exercise next_q < current_q failure");
}

#[kithara::test]
fn approach_compositions_and_wire_roundtrip_parity() {
    let curve = ExponentialApproach::new(1.0, 1.033_333_333_333_333_4, 240.0).expect("curve");
    let base = SourceSpan::approaching(30_001, nz128(3), curve, 0, rate_48k(), 128).expect("base");
    let first = base.for_output_range(0..47).expect("first");
    let second = base.for_output_range(47..128).expect("second");
    let joined = first.followed_by(second).expect("joined");
    assert_eq!(joined, base);

    let mut joined_steps = joined.source_steps().expect("joined steps");
    let mut first_steps = first.source_steps().expect("first steps");
    let mut second_steps = second.source_steps().expect("second steps");
    for idx in 0..47 {
        assert_eq!(
            step_bits(joined_steps.next_step()),
            step_bits(first_steps.next_step()),
            "joined vs first at {idx}",
        );
    }
    for idx in 47..128 {
        assert_eq!(
            step_bits(joined_steps.next_step()),
            step_bits(second_steps.next_step()),
            "joined vs second at {idx}",
        );
    }

    let nested = base
        .for_output_range(11..119)
        .expect("outer")
        .for_output_range(5..73)
        .expect("inner");
    let resumed = SourceSpan::approaching(
        30_001,
        nz128(3),
        curve.resumed(383).expect("resumed"),
        0,
        rate_48k(),
        96,
    )
    .expect("resumed span");
    let scaled = resumed
        .scaled_from((30_001, nz128(3)), (1001, nz128(7)), (147, nz128(160)))
        .expect("scaled resumed");
    let host_clock = SourceSpan::new(0, 96, rate_48k(), 96).expect("host clock");
    let src_44k =
        SourceSpan::approaching(30_001, nz128(3), curve, 17, rate_44k(), 96).expect("src 44k");
    let mapped = host_clock
        .map_output_span(0, src_44k)
        .expect("mapped 147/160");
    let empty = resumed.for_output_range(12..12).expect("empty approach");

    for (label, span) in [
        ("base", base),
        ("nested", nested),
        ("resumed", resumed),
        ("scaled", scaled),
        ("mapped", mapped),
        ("empty", empty),
    ] {
        assert_span_matches_oracle(span, 4, label);
        let words: [u64; 24] = span.into();
        let restored = SourceSpan::try_from(words).expect("wire roundtrip");
        assert_span_matches_oracle(restored, 4, "wire_roundtrip");
    }
}

#[kithara::test]
fn approach_randomized_property_parity() {
    let mut rng = Rng::new(0xa990_ac00_0000_0002);
    let cases = if cfg!(miri) { 12 } else { 384 };
    let rate_choices: [f64; 10] = [
        0.25,
        0.5,
        0.9,
        1.0,
        1.0 + 2.0_f64.powi(-33),
        1.033_333_333_333_333_4,
        1.25,
        1.5,
        2.0,
        3.75,
    ];
    let tau_choices: [f64; 8] = [0.0, -0.0, 1.0, 8.0, 64.0, 220.5, 240.0, 48_000.0];
    let origin_dens: [u128; 7] = [1, 2, 3, 7, 160, 1u128 << 32, 1u128 << 64];
    let scales: [(u128, u128); 6] = [(1, 1), (1, 2), (3, 2), (2, 3), (147, 160), (48_000, 44_100)];

    for case_idx in 0..cases {
        let initial = rate_choices[usize::try_from(rng.range(10)).expect("idx")];
        let target = rate_choices[usize::try_from(rng.range(10)).expect("idx")];
        let tau = tau_choices[usize::try_from(rng.range(8)).expect("idx")];
        let mut curve = ExponentialApproach::new(initial, target, tau).expect("curve");
        if rng.range(2) == 0 {
            let phase = rng.range(512) + 1;
            curve = curve.resumed(phase).expect("resumed");
        }
        let origin_den = origin_dens[usize::try_from(rng.range(7)).expect("idx")];
        let origin_num =
            u128::from(rng.range(10_000)) * origin_den + (rng.next_u128() % origin_den);
        let elapsed = match rng.range(5) {
            0 => 0,
            1 => (1u64 << 53) + rng.range(16),
            _ => rng.range(10_000),
        };
        let frames = rng.range(32) + 1;
        let Some(span) = SourceSpan::approaching(
            origin_num,
            nz128(origin_den),
            curve,
            elapsed,
            rate_48k(),
            frames,
        ) else {
            continue;
        };

        assert_span_matches_oracle(span, 2, "prop_approach");

        let (sn, sd) = scales[usize::try_from(rng.range(6)).expect("idx")];
        if let Some(scaled) = span.scaled_from(
            (0, NonZeroU128::MIN),
            (u128::from(rng.range(50)), nz128(5)),
            (sn, nz128(sd)),
        ) {
            assert_span_matches_oracle(scaled, 2, "prop_approach_scaled");
            let split = rng.range(frames + 1);
            if let Some(sliced) = scaled.for_output_range(split..frames) {
                assert_span_matches_oracle(sliced, 2, "prop_approach_sliced");
                if let (Some(a), Some(b)) = (
                    scaled.for_output_range(0..split),
                    scaled.for_output_range(split..frames),
                ) && let Some(rejoined) = a.followed_by(b)
                {
                    assert_eq!(rejoined, scaled, "case {case_idx}");
                }
            }
        }
    }
}

fn assert_composed_span_matches_oracle(span: SourceSpan, split: u64) {
    assert_span_matches_oracle(span, 2, "shrinking span");
    let empty = span.for_output_range(0..0).expect("empty slice");
    assert_span_matches_oracle(empty, 2, "shrinking empty");
    let words: [u64; 24] = span.into();
    let restored = SourceSpan::try_from(words).expect("wire roundtrip");
    assert_eq!(restored, span);
    assert_span_matches_oracle(restored, 2, "shrinking wire");
    let split = 1 + split % (span.output_frames() - 1);
    let first = span.for_output_range(0..split).expect("first");
    let second = span
        .for_output_range(split..span.output_frames())
        .expect("second");
    assert_eq!(first.followed_by(second), Some(span));
    assert_span_matches_oracle(second, 2, "shrinking slice");
    let nested = second.for_output_range(0..1).expect("nested slice");
    assert_span_matches_oracle(nested, 2, "shrinking nested");
    if let Some(scaled) = span.scaled_from((0, NonZeroU128::MIN), (3, nz128(5)), (147, nz128(160)))
    {
        assert_span_matches_oracle(scaled, 2, "shrinking affine");
    }
}

#[kithara::test]
fn rational_shrinking_property_parity() {
    let denominators = vec![1u128, 3, 160, 44_100 * 1024, 1 << 32, 1 << 90, 1 << 96];
    let strategy = (
        proptest::sample::select(denominators),
        0u128..1_000,
        1u128..1_000,
        -16i128..17,
        2u64..33,
        any::<u64>(),
    );
    let mut runner = TestRunner::new(Config {
        cases: if cfg!(miri) { 8 } else { 128 },
        source_file: Some(file!()),
        ..Config::default()
    });
    runner
        .run(&strategy, |(den, origin, step, change, frames, split)| {
            let rational = Rational {
                numerator: origin * den + 1,
                denominator: nz128(den),
                step: step * den / 160,
                step_change: change,
            };
            assert_mapping_matches_oracle(
                Mapping::Rational(rational),
                frames + 2,
                "shrinking rational",
            );
            if let Ok(span) = SourceSpan::try_from((
                rational.numerator,
                rational.step,
                change,
                rational.denominator,
                rate_48k(),
                frames,
            )) {
                assert_composed_span_matches_oracle(span, split);
            }
            Ok(())
        })
        .expect("shrinking rational parity");
}

#[kithara::test]
fn rational_headroom_shrinking_property() {
    let mut runner = TestRunner::new(Config {
        cases: if cfg!(miri) { 8 } else { 128 },
        source_file: Some(file!()),
        ..Config::default()
    });
    runner
        .run(&(any::<u128>(), any::<u128>()), |(origin, step)| {
            let mut actual = SourceSteps::new(Mapping::Rational(Rational {
                numerator: origin,
                denominator: nz128(u128::MAX),
                step,
                step_change: 0,
            }))
            .expect("wide cursor");
            let mut high = 0u128;
            let mut low = origin;
            for _ in 0..16 {
                // Two limbs retain the full position; 2^128 == 1 modulo u128::MAX.
                let (reduced, carry) = low.overflowing_add(high);
                let (whole, rest) = if carry {
                    (high + 1, reduced + 1)
                } else if reduced == u128::MAX {
                    (high + 1, 0)
                } else {
                    (high, reduced)
                };
                let expected = (
                    u64::try_from(whole).expect("small whole"),
                    (rest.to_f64().expect("rest") / u128::MAX.to_f64().expect("den")).to_bits(),
                    (step.to_f64().expect("step") / u128::MAX.to_f64().expect("den")).to_bits(),
                );
                assert_eq!(step_bits(actual.next_step()), Some(expected));
                let (next_low, carry) = low.overflowing_add(step);
                low = next_low;
                high += u128::from(carry);
            }
            Ok(())
        })
        .expect("shrinking headroom parity");
}

#[kithara::test]
fn approach_shrinking_property_parity() {
    let strategy = (
        (16u32..241, 16u32..241, 0u32..48_001),
        0u64..513,
        prop_oneof![0u64..10_000, Just((1u64 << 53) + 3), Just(u64::MAX / 2)],
        (
            0u128..10_000,
            proptest::sample::select(vec![1u128, 3, 160, 1 << 32, 1 << 90]),
        ),
        2u64..33,
        any::<u64>(),
    );
    let mut runner = TestRunner::new(Config {
        cases: if cfg!(miri) { 8 } else { 128 },
        source_file: Some(file!()),
        ..Config::default()
    });
    runner
        .run(
            &strategy,
            |((initial, target, tau), phase, elapsed, (origin, den), frames, split)| {
                let curve = ExponentialApproach::new(
                    f64::from(initial) / 64.0,
                    f64::from(target) / 64.0,
                    f64::from(tau),
                )
                .expect("curve")
                .resumed(phase)
                .expect("resumed");
                if let Some(span) = SourceSpan::approaching(
                    origin * den + 1,
                    nz128(den),
                    curve,
                    elapsed,
                    rate_48k(),
                    frames,
                ) {
                    assert_composed_span_matches_oracle(span, split);
                }
                Ok(())
            },
        )
        .expect("shrinking approach parity");
}
