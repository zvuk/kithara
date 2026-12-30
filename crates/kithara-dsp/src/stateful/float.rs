use kithara_sample::{Sample, SampleError, SamplePolicy};
use num_traits::ToPrimitive;

use super::{StatefulError, StatefulSample};
use crate::pcm::{Store, math};

fn finite(value: f64) -> Result<f64, SampleError> {
    if !value.is_finite() {
        Err(SampleError::ArithmeticOverflow)
    } else if value.is_subnormal() {
        Ok(0.0)
    } else {
        Ok(value)
    }
}

macro_rules! float {
    ($ty:ty, $convert:ident) => {
        impl StatefulSample for $ty {
            type History = f64;
            const ZERO: f64 = 0.0;
            fn checked_history(value: f64) -> Result<f64, SampleError> {
                value
                    .is_finite()
                    .then_some(value)
                    .ok_or(SampleError::ArithmeticOverflow)
            }
            fn coefficient(value: f64) -> Result<f64, StatefulError> {
                if value.is_finite() {
                    Ok(value)
                } else {
                    Err(StatefulError::Parameters)
                }
            }
            fn coefficient_value(value: f64) -> f64 {
                value
            }
            fn complement(value: f64) -> f64 {
                1.0 - value
            }
            fn stable_poles(negative_a1: f64, negative_a2: f64) -> bool {
                let magnitude = negative_a1.abs();
                negative_a2.abs() < 1.0
                    && if magnitude > negative_a2 {
                        negative_a2 < 1.0 - magnitude
                    } else {
                        magnitude < 1.0 - negative_a2
                    }
            }
            fn input<P: SamplePolicy<Self>>(sample: Sample<Self, P>) -> Result<f64, SampleError> {
                Ok(f64::from(sample.get()))
            }
            fn output<P: SamplePolicy<Self>>(
                value: f64,
                store: Store,
            ) -> Result<Sample<Self, P>, SampleError> {
                let raw = value.$convert().ok_or(SampleError::ArithmeticOverflow)?;
                math::finish_float(raw, store)
            }
            fn lerp(a: f64, b: f64, fraction: f64) -> Result<f64, SampleError> {
                let value = if size_of::<$ty>() == size_of::<f64>()
                    && a.is_sign_negative() != b.is_sign_negative()
                {
                    a * (1.0 - fraction) + b * fraction
                } else {
                    (b - a).mul_add(fraction, a)
                };
                finite(value)
            }
            fn weighted_from(base: f64, values: &[f64], gains: &[f64]) -> Result<f64, SampleError> {
                let terms = values.iter().zip(gains).filter(|(_, g)| **g != 0.0);
                finite(terms.fold(base, |sum, (x, g)| sum + (x - base) * g))
            }
            fn weighted(values: &[f64], gains: &[f64]) -> Result<f64, SampleError> {
                let terms = values.iter().zip(gains);
                finite(terms.fold(0.0, |sum, (x, g)| sum + x * g))
            }
            fn dot(values: &[f64], gains: &[f64]) -> Result<f64, SampleError> {
                let terms = values.iter().zip(gains);
                finite(terms.fold(0.0, |sum, (x, g)| x.mul_add(*g, sum)))
            }
        }
    };
}

float!(f32, to_f32);
float!(f64, to_f64);
