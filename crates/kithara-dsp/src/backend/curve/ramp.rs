use std::{
    num::NonZeroU32,
    ops::{Add, Mul, Sub},
};

use fearless_simd::prelude::*;
use num_traits::{AsPrimitive, ToPrimitive};

use crate::{
    backend::route::{route, table},
    interp::RateRamp,
};

pub(crate) fn positions(ramp: RateRamp, start: f64, end: f64, output: &mut [f32]) -> usize {
    route!(table::rate_ramp_positions => (ramp, start, end, output))
}

#[derive(Clone, Copy)]
struct RampScalars {
    from: f64,
    to: f64,
    step: f64,
    limit: f64,
}

impl RampScalars {
    fn new(ramp: RateRamp) -> Self {
        let (from, to, frames) = ramp.parts();
        let step =
            NonZeroU32::new(frames).map_or(0.0, |count| (to - from) / f64::from(count.get()));
        Self {
            from,
            to,
            step,
            limit: f64::from(frames),
        }
    }

    fn offset(self, frame: usize) -> f64 {
        let frames = frame.to_f64().unwrap_or(f64::INFINITY);
        let steps = frames.min(self.limit);
        let ramp = steps * self.from + self.step * steps * (steps - 1.0) * 0.5;
        (frames - steps) * self.to + ramp
    }
}

pub(in crate::backend) fn positions_scalar(
    ramp: RateRamp,
    start: f64,
    end: f64,
    output: &mut [f32],
) -> usize {
    let scalars = RampScalars::new(ramp);
    for (frame, slot) in output.iter_mut().enumerate() {
        let Some(position) = Some(start + scalars.offset(frame))
            .filter(|position| *position < end)
            .and_then(|position| position.to_f32())
        else {
            return frame;
        };
        *slot = position;
    }
    output.len()
}

#[derive(Clone, Copy)]
struct RampVectors<S: Simd> {
    from: S::f64s,
    to: S::f64s,
    step: S::f64s,
    limit: S::f64s,
    start: S::f64s,
    one: S::f64s,
    half: S::f64s,
}

impl<S: Simd> RampVectors<S> {
    /// Evaluates `steps * from + step * steps * (steps - 1) * 0.5`, associated
    /// like `RampScalars::offset` (a fused multiply-add would round differently).
    #[inline(always)]
    fn positions(&self, indices: S::u64s) -> S::f64s {
        let frames = S::f64s::float_from(indices);
        let steps = frames.min(self.limit);
        let ramp = steps
            .mul(self.from)
            .add(self.step.mul(steps).mul(steps.sub(self.one)).mul(self.half));
        let offset = frames.sub(steps).mul(self.to).add(ramp);
        self.start.add(offset)
    }
}

#[inline(always)]
pub(in crate::backend) fn positions_kernel<S: Simd>(
    simd: S,
    ramp: RateRamp,
    start: f64,
    end: f64,
    output: &mut [f32],
) -> usize {
    let scalars = RampScalars::new(ramp);
    let vectors = RampVectors::<S> {
        from: S::f64s::splat(simd, scalars.from),
        to: S::f64s::splat(simd, scalars.to),
        step: S::f64s::splat(simd, scalars.step),
        limit: S::f64s::splat(simd, scalars.limit),
        start: S::f64s::splat(simd, start),
        one: S::f64s::splat(simd, 1.0),
        half: S::f64s::splat(simd, 0.5),
    };
    let chunk_width = S::f32s::LEN;
    let half_width = S::f64s::LEN;
    let mut low_indices = S::u64s::from_fn(simd, AsPrimitive::as_);
    let mut high_indices = S::u64s::from_fn(simd, |lane| half_width.saturating_add(lane).as_());
    let stride = S::u64s::splat(simd, chunk_width.as_());
    let end_v = S::f64s::splat(simd, end);
    let mut written: usize = 0;
    let mut chunks = output.chunks_exact_mut(chunk_width);
    for chunk in &mut chunks {
        let low_pos = vectors.positions(low_indices);
        let high_pos = vectors.positions(high_indices);
        if (low_pos.simd_lt(end_v) & high_pos.simd_lt(end_v)).all_true() {
            low_pos.narrow(high_pos).store_slice(chunk);
            written = written.saturating_add(chunk_width);
        } else {
            for (slot, value) in chunk
                .iter_mut()
                .zip(low_pos.as_slice().iter().chain(high_pos.as_slice()))
            {
                let Some(position) = Some(*value)
                    .filter(|position| *position < end)
                    .and_then(|position| position.to_f32())
                else {
                    return written;
                };
                *slot = position;
                written = written.saturating_add(1);
            }
            return written;
        }
        low_indices = low_indices.add(stride);
        high_indices = high_indices.add(stride);
    }
    for slot in chunks.into_remainder() {
        let Some(position) = Some(start + scalars.offset(written))
            .filter(|position| *position < end)
            .and_then(|position| position.to_f32())
        else {
            return written;
        };
        *slot = position;
        written = written.saturating_add(1);
    }
    written
}
