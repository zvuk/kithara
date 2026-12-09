use std::ops::{Add, Mul, Sub};

use fearless_simd::prelude::*;

#[cfg(any(test, feature = "routes"))]
use crate::curve::CurveShape;
use crate::{
    backend::route::{route, table},
    curve::Progression,
};

pub(crate) fn interpolate(shape: Progression, positions: &mut [f64], endpoints: [f64; 2]) {
    match shape {
        Progression::Hold => route!(table::parameter_hold => (positions, endpoints)),
        Progression::Linear => route!(table::parameter_linear => (positions, endpoints)),
        Progression::Cubic { first, second } => {
            route!(table::parameter_cubic => (positions, endpoints, first, second));
        }
    }
}

#[cfg(any(test, feature = "routes"))]
pub(in crate::backend) fn hold(positions: &mut [f64], endpoints: [f64; 2]) {
    CurveShape::HOLD.process(positions, endpoints);
}

#[cfg(any(test, feature = "routes"))]
pub(in crate::backend) fn linear(positions: &mut [f64], endpoints: [f64; 2]) {
    CurveShape::LINEAR.process(positions, endpoints);
}

#[cfg(any(test, feature = "routes"))]
pub(in crate::backend) fn cubic(
    positions: &mut [f64],
    endpoints: [f64; 2],
    first: f64,
    second: f64,
) {
    interpolate(Progression::Cubic { first, second }, positions, endpoints);
}

pub(in crate::backend) fn hold_scalar(positions: &mut [f64], endpoints: [f64; 2]) {
    scalar(Progression::Hold, positions, endpoints);
}

pub(in crate::backend) fn linear_scalar(positions: &mut [f64], endpoints: [f64; 2]) {
    scalar(Progression::Linear, positions, endpoints);
}

pub(in crate::backend) fn cubic_scalar(
    positions: &mut [f64],
    endpoints: [f64; 2],
    first: f64,
    second: f64,
) {
    scalar(Progression::Cubic { first, second }, positions, endpoints);
}

#[inline(always)]
pub(in crate::backend) fn hold_kernel<S: Simd>(
    simd: S,
    positions: &mut [f64],
    endpoints: [f64; 2],
) {
    kernel(simd, Progression::Hold, positions, endpoints);
}

#[inline(always)]
pub(in crate::backend) fn linear_kernel<S: Simd>(
    simd: S,
    positions: &mut [f64],
    endpoints: [f64; 2],
) {
    kernel(simd, Progression::Linear, positions, endpoints);
}

#[inline(always)]
pub(in crate::backend) fn cubic_kernel<S: Simd>(
    simd: S,
    positions: &mut [f64],
    endpoints: [f64; 2],
    first: f64,
    second: f64,
) {
    kernel(
        simd,
        Progression::Cubic { first, second },
        positions,
        endpoints,
    );
}

/// The scalar form of [`kernel`]: the same operations per position, in the same order.
fn scalar(shape: Progression, positions: &mut [f64], endpoints: [f64; 2]) {
    let Some(segment) = Segment::new(shape, endpoints) else {
        positions.fill(endpoints[0]);
        return;
    };
    for slot in positions {
        *slot = segment.value(*slot);
    }
}

/// Lanes are evaluated by inline functions, not closures: under the size
/// profile a closure called twice stays out of line, outside the dispatched
/// target features, and every vector operation in it becomes a call.
#[inline(always)]
pub(in crate::backend) fn kernel<S: Simd>(
    simd: S,
    shape: Progression,
    positions: &mut [f64],
    endpoints: [f64; 2],
) {
    let Some(segment) = Segment::new(shape, endpoints) else {
        positions.fill(endpoints[0]);
        return;
    };
    let mut chunks = positions.chunks_exact_mut(S::f64s::LEN);
    for chunk in &mut chunks {
        segment
            .vector(simd, S::f64s::from_slice(simd, chunk))
            .store_slice(chunk);
    }
    let tail = chunks.into_remainder();
    if !tail.is_empty() {
        let time = S::f64s::from_fn(simd, |lane| tail.get(lane).copied().unwrap_or(0.0));
        let values = segment.vector(simd, time);
        for (slot, value) in tail.iter_mut().zip(values.as_slice()) {
            *slot = *value;
        }
    }
}

/// A segment's distinct endpoints and the progression between them.
#[derive(Clone, Copy)]
struct Segment {
    shape: Progression,
    left: f64,
    right: f64,
    /// Opposite-signed endpoints whose difference overflows blend by weights.
    wide: bool,
}

impl Segment {
    /// `None` when both endpoints are one value, which every position takes.
    #[inline(always)]
    fn new(shape: Progression, [left, right]: [f64; 2]) -> Option<Self> {
        if left == right && left.to_bits() == right.to_bits() {
            return None;
        }
        Some(Self {
            // Equal endpoints with distinct bits are signed zeros: hold the left one.
            shape: if left == right {
                Progression::Hold
            } else {
                shape
            },
            left,
            right,
            wide: left.is_sign_negative() != right.is_sign_negative()
                && left.abs() > f64::MAX - right.abs(),
        })
    }

    #[inline(always)]
    fn value(self, time: f64) -> f64 {
        if time >= 1.0 {
            return self.right;
        }
        match self.shape {
            Progression::Hold => self.left,
            Progression::Linear if time <= 0.0 => self.left,
            Progression::Linear => self.blend(time),
            Progression::Cubic { first, second } => {
                let remaining = 1.0 - time;
                let a = 3.0 * remaining * remaining * time * first;
                let b = 3.0 * remaining * time * time * second;
                let progress = ((a + b) + time * time * time).clamp(0.0, 1.0);
                if time <= 0.0 || progress == 0.0 {
                    self.left
                } else if progress == 1.0 {
                    self.right
                } else {
                    self.blend(progress)
                }
            }
        }
    }

    #[inline(always)]
    fn blend(self, progress: f64) -> f64 {
        if self.wide {
            self.left * (1.0 - progress) + self.right * progress
        } else {
            self.left + (self.right - self.left) * progress
        }
    }

    #[inline(always)]
    fn vector<S: Simd>(self, simd: S, time: S::f64s) -> S::f64s {
        let origin = S::f64s::splat(simd, self.left);
        let end = S::f64s::splat(simd, self.right);
        let one = S::f64s::splat(simd, 1.0);
        let zero = S::f64s::splat(simd, 0.0);
        let value = match self.shape {
            Progression::Hold => origin,
            Progression::Linear => time
                .simd_le(zero)
                .select(origin, self.blend_vector(simd, time)),
            Progression::Cubic { first, second } => {
                let three = S::f64s::splat(simd, 3.0);
                let remaining = one.sub(time);
                let a = three
                    .mul(remaining)
                    .mul(remaining)
                    .mul(time)
                    .mul(S::f64s::splat(simd, first));
                let b = three
                    .mul(remaining)
                    .mul(time)
                    .mul(time)
                    .mul(S::f64s::splat(simd, second));
                let progress = a.add(b).add(time.mul(time).mul(time)).max(zero).min(one);
                let value = progress
                    .simd_eq(one)
                    .select(end, self.blend_vector(simd, progress));
                (time.simd_le(zero) | progress.simd_eq(zero)).select(origin, value)
            }
        };
        time.simd_ge(one).select(end, value)
    }

    #[inline(always)]
    fn blend_vector<S: Simd>(self, simd: S, progress: S::f64s) -> S::f64s {
        let origin = S::f64s::splat(simd, self.left);
        if self.wide {
            let one = S::f64s::splat(simd, 1.0);
            let end = S::f64s::splat(simd, self.right);
            origin.mul(one.sub(progress)).add(end.mul(progress))
        } else {
            origin.add(S::f64s::splat(simd, self.right - self.left).mul(progress))
        }
    }
}
