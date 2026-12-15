use std::ops::Range;

use num_traits::cast::AsPrimitive;

use super::{RenderPass, fx::Ramp};
use crate::{
    consts::{FADE_CHUNK, MIN_STEREO},
    rt::command::DeckPrograms,
};

/// The level a unit sends the deck's post-fader output to its slot at.
#[derive(Clone, Copy, Debug)]
pub(super) struct SendLevel(Ramp);

/// The send level `route` asks for: a negative route sends its magnitude,
/// zero and a positive one send nothing.
fn level(route: f64) -> f32 {
    (-route).max(0.0).as_()
}

impl SendLevel {
    pub(super) const CLOSED: Self = Self(Ramp::at(0.0));

    /// Take the programmed `route` at once.
    pub(super) fn follow(&mut self, route: f64) {
        self.0 = Ramp::at(level(route));
    }

    /// Head for the level of `route` over `steps` frames from the level last carried.
    pub(super) fn route_to(&mut self, route: f64, steps: usize) {
        self.0.retarget(level(route), steps);
    }

    delegate::delegate! {
        to self.0 {
            pub(super) fn retune(&mut self, steps: usize);
            /// Move across `frames` that sounded nothing.
            pub(super) fn skip(&mut self, frames: usize);
        }
    }

    /// Whether the frames ahead send anything under `programmed`.
    fn sends(&self, programmed: Option<&[f64]>) -> bool {
        programmed.map_or_else(
            || !self.0.settled() || self.0.value() != 0.0,
            |values| values.iter().any(|value| *value < 0.0),
        )
    }

    /// Write `bus` under the level into `out`, frame for frame.
    fn write(&mut self, bus: [&[f32]; 2], out: [&mut [f32]; 2], programmed: Option<&[f64]>) {
        let [left, right] = bus;
        let [out_left, out_right] = out;
        let frames = left.len().min(right.len());
        let (out_left, out_right) = (&mut out_left[..frames], &mut out_right[..frames]);
        out_left.copy_from_slice(&left[..frames]);
        out_right.copy_from_slice(&right[..frames]);
        if programmed.is_none() && self.0.settled() {
            let level = self.0.value();
            kithara_dsp::scale_in_place(out_left, level);
            kithara_dsp::scale_in_place(out_right, level);
            return;
        }
        let mut levels = [0.0; FADE_CHUNK];
        for start in (0..frames).step_by(FADE_CHUNK) {
            let end = (start + FADE_CHUNK).min(frames);
            let levels = &mut levels[..end - start];
            if let Some(values) = programmed {
                for (level, value) in levels.iter_mut().zip(&values[start..end]) {
                    *level = self::level(*value);
                }
            } else {
                for level in &mut *levels {
                    *level = self.0.next();
                }
            }
            kithara_dsp::multiply_in_place(&mut out_left[start..end], levels);
            kithara_dsp::multiply_in_place(&mut out_right[start..end], levels);
        }
    }
}

impl RenderPass {
    /// Send the post-fader frames of `range` in `bus` to the output pair of
    /// each unit that sends: unit `k` writes `sends[2k]` and `sends[2k + 1]`.
    /// Samples outside `range` are cleared the first time a pair is written in a block.
    pub(in crate::rt) fn send_fx(
        &mut self,
        bus: [&[f32]; 2],
        sends: &mut [&mut [f32]],
        range: Range<usize>,
        programs: Option<&DeckPrograms>,
    ) {
        let frames = range.len();
        let mut pairs = sends.as_chunks_mut::<MIN_STEREO>().0.iter_mut();
        for (index, unit) in self.units.iter_mut().enumerate() {
            let pair = pairs.next();
            let programmed = programs.and_then(|rows| rows.route_values(index, frames));
            if !unit.send.sends(programmed) {
                continue;
            }
            let Some([left, right]) = pair else {
                unit.send.skip(frames);
                continue;
            };
            let bit = 1_u64 << index;
            if self.sent & bit == 0 {
                left[..range.start].fill(0.0);
                left[range.end..].fill(0.0);
                right[..range.start].fill(0.0);
                right[range.end..].fill(0.0);
                self.sent |= bit;
            }
            unit.send.write(
                bus,
                [&mut left[range.clone()], &mut right[range.clone()]],
                programmed,
            );
        }
    }

    /// The units that wrote their send pair since the last call, one bit each.
    pub(in crate::rt) const fn take_sent(&mut self) -> u64 {
        std::mem::replace(&mut self.sent, 0)
    }
}
