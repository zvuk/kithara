use std::{
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use fearless_simd::prelude::*;

use crate::{
    backend::route::{route, table},
    filter::FilterError,
};

mod consts {
    /// Section memory below this on every entry restarts from zero at the
    /// end of each sample, before its free decay reaches subnormals.
    pub(super) const FLUSH_FLOOR: f32 = 1.0e-30;
}

/// Direct form I sections run on every channel, `S::f32s::LEN` channels per
/// vector. Channel `c`, section `s` keeps `[x1, x2, y1, y2]` at
/// `state[c × sections + s]`. Each sample zeroes section memory
/// only when every entry is below `1e-30`, so a silent channel beside a playing one
/// stops ringing before subnormals.
pub(crate) struct Cascade {
    channels: NonZeroUsize,
    pub(in crate::backend) sections: NonZeroUsize,
    pub(in crate::backend) coefficients: Box<[[f32; 5]]>,
    pub(in crate::backend) state: Box<[[f32; 4]]>,
}

impl Cascade {
    pub(crate) fn new(channels: NonZeroUsize, sections: NonZeroUsize) -> Result<Self, FilterError> {
        let states = channels
            .get()
            .checked_mul(sections.get())
            .ok_or(FilterError::Shape)?;
        Ok(Self {
            channels,
            sections,
            coefficients: vec![crate::consts::BIQUAD_IDENTITY; states].into_boxed_slice(),
            state: vec![[0.0; 4]; states].into_boxed_slice(),
        })
    }

    #[cfg(any(test, not(any(target_os = "macos", target_os = "ios"))))]
    pub(crate) fn copy_state_from(&mut self, source: &Self) -> Result<(), FilterError> {
        if self.channels != source.channels || self.state.len() != source.state.len() {
            return Err(FilterError::Shape);
        }
        self.state.copy_from_slice(&source.state);
        Ok(())
    }

    pub(crate) fn process<P: DerefMut<Target = [f32]>>(
        &mut self,
        planes: &mut [P],
        range: Range<usize>,
    ) -> Result<(), FilterError> {
        if planes.len() != self.channels.get()
            || planes
                .iter()
                .any(|plane| plane.get(range.clone()).is_none())
        {
            return Err(FilterError::Shape);
        }
        route!(table::cascade_process => (&self.coefficients, &mut self.state, self.sections, planes, range));
        Ok(())
    }

    #[cfg(any(test, not(any(target_os = "macos", target_os = "ios"))))]
    pub(crate) fn process_window(&mut self, samples: &mut [f32]) -> Result<(), FilterError> {
        if !samples.len().is_multiple_of(self.channels.get()) {
            return Err(FilterError::Shape);
        }
        let sections = self.sections.get();
        crate::backend::biquad_window(samples, self.channels.get(), sections, |plane, section| {
            *self
                .coefficients
                .chunks_exact(sections)
                .nth(plane)
                .expect("validated plane")
                .get(section)
                .expect("validated section")
        });
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        self.state.fill([0.0; 4]);
    }

    pub(crate) fn set_section(
        &mut self,
        section: usize,
        planes: Range<usize>,
        coefficients: [f32; 5],
    ) -> Result<(), FilterError> {
        if section >= self.sections.get() || planes.is_empty() || planes.end > self.channels.get() {
            return Err(FilterError::Shape);
        }
        let selected = self
            .coefficients
            .get_mut(
                planes.start.saturating_mul(self.sections.get())
                    ..planes.end.saturating_mul(self.sections.get()),
            )
            .ok_or(FilterError::Shape)?;
        for channel in selected.chunks_exact_mut(self.sections.get()) {
            if let Some(slot) = channel.get_mut(section) {
                *slot = coefficients;
            }
        }
        Ok(())
    }
}

#[inline(always)]
fn section_coefficients<S: Simd>(
    simd: S,
    designs: &[[f32; 5]],
    sections: usize,
    section: usize,
) -> [S::f32s; 5] {
    let mut values = [S::f32s::splat(simd, 0.0); 5];
    for (lane, channel) in designs.chunks_exact(sections).enumerate() {
        if let Some(&[b0, b1, b2, a1, a2]) = channel.get(section) {
            for (vector, value) in values.iter_mut().zip([b0, b1, b2, -a1, -a2]) {
                if let Some(slot) = vector.as_mut_slice().get_mut(lane) {
                    *slot = value;
                }
            }
        }
    }
    values
}

/// Runs every section over `range` of each plane in place; the caller has
/// checked the shape.
#[inline(always)]
pub(in crate::backend) fn cascade_kernel<S: Simd, P: DerefMut<Target = [f32]>>(
    simd: S,
    coefficients: &[[f32; 5]],
    state: &mut [[f32; 4]],
    sections: NonZeroUsize,
    planes: &mut [P],
    range: Range<usize>,
) {
    let lanes = S::f32s::LEN;
    let sections = sections.get();
    let zero = S::f32s::splat(simd, 0.0);
    for ((group, states), designs) in planes
        .chunks_mut(lanes)
        .zip(state.chunks_mut(lanes.saturating_mul(sections)))
        .zip(coefficients.chunks(lanes.saturating_mul(sections)))
    {
        for section in 0..sections {
            let [b0, b1, b2, na1, na2] = section_coefficients(simd, designs, sections, section);
            let [mut x1, mut x2, mut y1, mut y2] = [zero; 4];
            for (lane, channel) in states.chunks(sections).enumerate() {
                let Some(delay) = channel.get(section) else {
                    continue;
                };
                for (vector, value) in [&mut x1, &mut x2, &mut y1, &mut y2].into_iter().zip(delay) {
                    if let Some(slot) = vector.as_mut_slice().get_mut(lane) {
                        *slot = *value;
                    }
                }
            }
            for frame in range.clone() {
                let mut x = zero;
                for (slot, plane) in x.as_mut_slice().iter_mut().zip(group.iter()) {
                    *slot = plane.get(frame).copied().unwrap_or(0.0);
                }
                let y = x.mul_add(
                    b0,
                    x1.mul_add(b1, x2.mul_add(b2, y1.mul_add(na1, y2.mul_add(na2, zero)))),
                );
                (x2, x1, y2, y1) = (x1, x, y1, y);
                for (plane, sample) in group.iter_mut().zip(y.as_slice()) {
                    if let Some(slot) = plane.get_mut(frame) {
                        *slot = *sample;
                    }
                }
                let floor = S::f32s::splat(simd, consts::FLUSH_FLOOR);
                let below = x1.abs().simd_lt(floor)
                    & x2.abs().simd_lt(floor)
                    & y1.abs().simd_lt(floor)
                    & y2.abs().simd_lt(floor);
                (x1, x2, y1, y2) = (
                    below.select(zero, x1),
                    below.select(zero, x2),
                    below.select(zero, y1),
                    below.select(zero, y2),
                );
            }
            for (lane, channel) in states.chunks_mut(sections).enumerate() {
                if let Some(delay) = channel.get_mut(section) {
                    let memory = [x1, x2, y1, y2]
                        .map(|vector| vector.as_slice().get(lane).copied().unwrap_or(0.0));
                    *delay = memory;
                }
            }
        }
    }
}
