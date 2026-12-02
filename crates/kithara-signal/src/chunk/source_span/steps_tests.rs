use std::num::{NonZeroU32, NonZeroU128};

use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{
    SourceSpan, SourceStep, SourceSteps,
    affine::{Affine, Offset},
    approach::Approach,
    mapping::{Mapping, Rational},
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
    fn u128_to_f64(value: u128) -> Option<f64> {
        u64::try_from(value).map_or_else(|_| value.to_f64(), |small| small.to_f64())
    }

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

    fn next_step(&mut self) -> Option<SourceStep> {
        let fraction = if self.rest == 0 {
            0.0
        } else {
            Self::u128_to_f64(self.rest)? / self.scale
        };
        let item = SourceStep {
            frame: u64::try_from(self.whole).ok()?,
            fraction,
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
}

impl OracleApproachSteps {
    fn next_step(&mut self) -> Option<SourceStep> {
        self.frame = self.frame.checked_add(1)?;
        let next = self.mapping.ratio_at(self.frame)?;
        let advance = next.sub(self.current)?;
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

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_u128(&mut self) -> u128 {
        let hi = u128::from(self.next_u64());
        let lo = u128::from(self.next_u64());
        (hi << 64) | lo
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
