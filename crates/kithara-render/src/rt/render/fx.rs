use std::num::NonZeroU32;

use kithara_bufpool::SampleBuffer;
use kithara_dsp::param::SmoothedParam;
use kithara_effects::{DeckEffect, FxParamChange, FxParamDescriptor};
use num_traits::cast::AsPrimitive;

use super::{RenderPass, core::smoothed};
use crate::{bridge::DeckFxChange, consts::FADE_CHUNK, rt::command::DeckPrograms};

/// One FX unit: the effect it holds for the deck's lifetime, its dry/wet and
/// its power.
pub(super) struct FxUnit {
    pub(super) effect: Box<dyn DeckEffect>,
    pub(super) mix: SmoothedParam,
    pub(super) on: bool,
    /// The value last delivered to each parameter the effect declares.
    pub(super) delivered: Box<[Option<f64>]>,
}

impl RenderPass {
    pub(crate) const fn fx_units(&self) -> usize {
        self.units.len()
    }

    /// Build one unit for each of `fx`, in order, each effect tuned to
    /// `sample_rate`, off and fully dry.
    pub(crate) fn hold_fx(&mut self, fx: Vec<Box<dyn DeckEffect>>, sample_rate: NonZeroU32) {
        self.units = fx
            .into_iter()
            .map(|mut effect| {
                effect.update_sample_rate(sample_rate);
                FxUnit {
                    delivered: vec![None; effect.parameters().len()].into_boxed_slice(),
                    effect,
                    mix: smoothed(0.0, sample_rate),
                    on: false,
                }
            })
            .collect();
    }

    /// The dry/wet each unit applies, in unit order.
    pub(crate) fn fx_mixes(&self) -> impl Iterator<Item = f64> + '_ {
        self.units
            .iter()
            .map(|unit| f64::from(unit.mix.target_value()))
    }

    /// The descriptor of parameter `index` of the effect `unit` holds.
    pub(crate) fn fx_param(&self, unit: usize, index: usize) -> Option<&FxParamDescriptor> {
        self.units
            .get(unit)
            .and_then(|unit| unit.effect.parameters().get(index))
    }

    /// The value `unit` last delivered to effect parameter `index`.
    pub(crate) fn fx_delivered(&self, unit: usize, index: usize) -> Option<f64> {
        self.units
            .get(unit)
            .and_then(|unit| unit.delivered.get(index).copied().flatten())
    }

    /// Check a parameter against the effect `unit` holds.
    pub(crate) fn accepts_fx(&self, unit: usize, change: FxParamChange) -> bool {
        self.fx_param(unit, change.index)
            .is_some_and(|descriptor| descriptor.contains(change.value))
    }

    /// Apply `change` to its unit.
    pub(crate) fn change_fx(&mut self, change: &DeckFxChange) {
        let Some(unit) = self.units.get_mut(change.unit()) else {
            return;
        };
        match *change {
            DeckFxChange::Power { on, .. } => {
                if on && !unit.on {
                    unit.effect.reset();
                }
                unit.on = on;
            }
            DeckFxChange::Mix { value, .. } => unit.mix.set_value(f32::from(value)),
            DeckFxChange::Param { change: param, .. } => {
                unit.effect.set(param);
                if let Some(value) = unit.delivered.get_mut(param.index) {
                    *value = Some(param.value);
                }
            }
        }
    }
}

impl FxUnit {
    /// On and audible under its program or manual glide.
    pub(super) fn running(&self, programmed: Option<&[f64]>) -> bool {
        self.on
            && programmed.map_or_else(
                || !self.mix.has_settled_at(0.0),
                |values| values.iter().any(|value| *value != 0.0),
            )
    }

    /// Deliver to the effect each parameter value a program prepared for
    /// `frame` that differs from the last one delivered.
    fn deliver(&mut self, rows: &DeckPrograms, unit: usize, frame: usize, frames: usize) {
        let effect = &mut self.effect;
        for (index, last) in self.delivered.iter_mut().enumerate() {
            if let Some(&value) = rows
                .param_values(unit, index, frames)
                .and_then(|values| values.get(frame))
                && Some(value.to_bits()) != last.map(f64::to_bits)
            {
                effect.set(FxParamChange { index, value });
                *last = Some(value);
            }
        }
    }

    /// Whether a program prepared a parameter value for `frame` that differs
    /// from the last one delivered.
    fn changes_at(&self, rows: &DeckPrograms, unit: usize, frame: usize, frames: usize) -> bool {
        self.delivered.iter().enumerate().any(|(index, last)| {
            rows.param_values(unit, index, frames)
                .and_then(|values| values.get(frame))
                .is_some_and(|value| Some(value.to_bits()) != last.map(f64::to_bits))
        })
    }

    /// Run the unit over a stereo pair under the values programs prepared for
    /// this chunk. The effect processes in runs of frames between parameter
    /// changes and fully dry transitions, so each value applies on its frame whatever the chunking.
    pub(super) fn run(
        &mut self,
        unit: usize,
        [left, right]: [&mut [f32]; 2],
        wet: &mut [SampleBuffer; 2],
        programs: Option<&DeckPrograms>,
    ) {
        let frames = left.len().min(right.len());
        let mix = programs.and_then(|rows| rows.mix_values(unit, frames));
        let changes_audibility = mix.is_some_and(|values| {
            values
                .windows(2)
                .any(|pair| (pair[0] == 0.0) != (pair[1] == 0.0))
        });
        let Some(rows) = programs.filter(|rows| {
            changes_audibility
                || (0..self.delivered.len())
                    .any(|index| rows.param_values(unit, index, frames).is_some())
        }) else {
            self.process(left, right, wet, mix);
            return;
        };
        let mut start = 0;
        while start < frames {
            self.deliver(rows, unit, start, frames);
            let mut end = start + 1;
            while end < frames
                && mix.is_none_or(|values| (values[start] == 0.0) == (values[end] == 0.0))
                && !self.changes_at(rows, unit, end, frames)
            {
                end += 1;
            }
            self.process(
                &mut left[start..end],
                &mut right[start..end],
                wet,
                mix.map(|values| &values[start..end]),
            );
            start = end;
        }
    }

    /// Move over `frames` that sounded nothing: the last dry/wet and the last
    /// effect parameter values programs prepared take effect at once.
    pub(super) fn advance(&mut self, rows: &DeckPrograms, unit: usize, frames: usize) {
        self.hold(rows.mix_values(unit, frames));
        if let Some(last) = frames.checked_sub(1) {
            self.deliver(rows, unit, last, frames);
        }
    }

    /// Take the last dry/wet a program prepared, bypassing the ramp.
    pub(super) fn hold(&mut self, programmed: Option<&[f64]>) {
        if let Some(value) = programmed.and_then(<[f64]>::last) {
            self.mix.set_value(value.as_());
            self.mix.reset_to_target();
        }
    }

    /// Run the unit's effect on the frames of a stereo pair and mix its wet
    /// signal in. A program's dry/wet applies on each frame as prepared.
    /// While the manual dry/wet ramps, the effect runs up to the frame the
    /// ramp settles on, whatever block holds it; settled fully dry, the unit
    /// neither runs its effect nor touches the frames. Off, the unit is not
    /// heard, so its dry/wet takes its target at once.
    pub(super) fn process(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        wet: &mut [SampleBuffer; 2],
        programmed: Option<&[f64]>,
    ) {
        if !self.on {
            self.mix.reset_to_target();
            self.hold(programmed);
            return;
        }
        let effect = &mut self.effect;
        if let Some(values) = programmed {
            if values.iter().all(|value| *value == 0.0) {
                self.hold(programmed);
                return;
            }
            let frames = left.len().min(right.len()).min(values.len());
            let [wet_left, wet_right] = wet;
            let (left, right) = (&mut left[..frames], &mut right[..frames]);
            let (wet_left, wet_right) = (&mut wet_left[..frames], &mut wet_right[..frames]);
            effect.process([&*left, &*right], [&mut *wet_left, &mut *wet_right]);
            let mut mixes = [0.0; FADE_CHUNK];
            let mut keeps = [0.0; FADE_CHUNK];
            for start in (0..frames).step_by(FADE_CHUNK) {
                let end = (start + FADE_CHUNK).min(frames);
                let len = end - start;
                kithara_dsp::narrow_f64(&values[start..end], &mut mixes[..len]);
                for (keep, mix) in keeps.iter_mut().zip(&mixes[..len]) {
                    *keep = 1.0 - *mix;
                }
                for (dry, wet) in [
                    (&mut left[start..end], &wet_left[start..end]),
                    (&mut right[start..end], &wet_right[start..end]),
                ] {
                    kithara_dsp::multiply_in_place(dry, &keeps[..len]);
                    kithara_dsp::mul_add(wet, &mixes[..len], dry);
                }
            }
            self.hold(programmed);
            return;
        }
        if self.mix.has_settled_at(0.0) {
            return;
        }
        let frames = left.len().min(right.len());
        let [wet_left, wet_right] = wet;
        let mut mixes = [0.0; FADE_CHUNK];
        let mut keeps = [0.0; FADE_CHUNK];
        let mut start = 0;
        while start < frames && !self.mix.has_settled() {
            let chunk = FADE_CHUNK.min(frames - start);
            let len = ramp(&mut self.mix, &mut mixes[..chunk], &mut keeps[..chunk]);
            let end = start + len;
            let (left, right) = (&mut left[start..end], &mut right[start..end]);
            let (wet_left, wet_right) = (&mut wet_left[start..end], &mut wet_right[start..end]);
            effect.process([&*left, &*right], [&mut *wet_left, &mut *wet_right]);
            for (dry, wet) in [(left, &*wet_left), (right, &*wet_right)] {
                kithara_dsp::multiply_in_place(dry, &keeps[..len]);
                kithara_dsp::mul_add(wet, &mixes[..len], dry);
            }
            start = end;
        }
        if start == frames || self.mix.has_settled_at(0.0) {
            return;
        }
        let (left, right) = (&mut left[start..frames], &mut right[start..frames]);
        let (wet_left, wet_right) = (&mut wet_left[start..frames], &mut wet_right[start..frames]);
        effect.process([&*left, &*right], [&mut *wet_left, &mut *wet_right]);
        let mix = self.mix.target_value();
        for (dry, wet) in [(left, &*wet_left), (right, &*wet_right)] {
            kithara_dsp::scale_in_place(dry, 1.0 - mix);
            kithara_dsp::scale_add(wet, mix, dry);
        }
    }
}

/// Fill `mixes` with the next values of a ramping `mix` and `keeps` with their
/// complements, up to the frame the ramp settles on, and answer how many
/// frames that is. The ramp settles on the first frame close enough to its
/// target, whatever block holds it.
fn ramp(mix: &mut SmoothedParam, mixes: &mut [f32], keeps: &mut [f32]) -> usize {
    let frames = mixes.len().min(keeps.len());
    mixes
        .iter_mut()
        .zip(keeps)
        .position(|(value, keep)| {
            *value = mix.next_smoothed();
            *keep = 1.0 - *value;
            mix.settle()
        })
        .map_or(frames, |settled| settled + 1)
}
