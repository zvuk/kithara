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

fn b5_rational_headroom_carry_mapping() -> Mapping {
    Mapping::Rational(Rational {
        numerator: (1u128 << 127) + (1u128 << 120),
        denominator: nz128(u128::MAX),
        step: (1u128 << 127) + (1u128 << 121),
        step_change: 17,
    })
}

#[kithara::test]
#[case::b5_rational_headroom_carry(
    b5_rational_headroom_carry_mapping(),
    BoundaryExpectation::RationalExactCarry { steps: 8 }
)]
fn non_bit_exact_boundary(#[case] mapping: Mapping, #[case] expectation: BoundaryExpectation) {
    match expectation {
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
