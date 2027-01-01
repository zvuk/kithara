use std::num::NonZeroU32;

use kithara_bufpool::SampleBuffer;
use kithara_effects::{DeckEffect, FxParamChange, FxParamDescriptor};
use num_traits::cast::AsPrimitive;

use super::{RenderPass, send::SendLevel};
use crate::{
    bridge::{DeckFxChange, FxSlotAddress},
    consts::{FADE_CHUNK, MIN_STEREO, ROUTE_TRANSITION_MS},
    rt::command::DeckPrograms,
};

pub(super) struct FxBuffers {
    pub(super) input: [SampleBuffer; MIN_STEREO],
    pub(super) wet: [SampleBuffer; MIN_STEREO],
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Ramp {
    from: f32,
    to: f32,
    step: usize,
    steps: usize,
}

impl Ramp {
    pub(super) const fn at(value: f32) -> Self {
        Self {
            from: value,
            to: value,
            step: 0,
            steps: 0,
        }
    }

    pub(super) fn next(&mut self) -> f32 {
        self.step = (self.step + 1).min(self.steps);
        self.value()
    }

    const fn remaining(&self) -> usize {
        self.steps.saturating_sub(self.step)
    }

    pub(super) fn retarget(&mut self, to: f32, steps: usize) {
        let from = self.value();
        if from == to {
            *self = Self::at(to);
        } else if to != self.to {
            *self = Self {
                from,
                to,
                steps,
                step: 0,
            };
        }
    }

    pub(super) fn retune(&mut self, steps: usize) {
        if !self.settled() {
            *self = Self {
                steps,
                from: self.value(),
                to: self.to,
                step: 0,
            };
        }
    }

    pub(super) const fn settled(&self) -> bool {
        self.step >= self.steps
    }

    pub(super) fn skip(&mut self, frames: usize) {
        self.step = self.step.saturating_add(frames).min(self.steps);
    }

    pub(super) fn value(&self) -> f32 {
        if self.settled() {
            self.to
        } else {
            let step: f32 = self.step.as_();
            let steps: f32 = self.steps.as_();
            self.from + (self.to - self.from) * (step / steps)
        }
    }
}

pub(super) struct FxUnit {
    effect: Box<dyn DeckEffect>,
    route: f64,
    mix: Ramp,
    gate: Ramp,
    pub(super) send: SendLevel,
    steps: usize,
    delivered: Box<[Option<f64>]>,
}

impl RenderPass {
    pub(crate) fn change_fx(&mut self, change: &DeckFxChange) {
        let Some(unit) = self.units.get_mut(change.unit()) else {
            return;
        };
        match *change {
            DeckFxChange::Param { change, .. } => unit.deliver_value(change.index, change.value),
            DeckFxChange::Route { value, .. } => unit.route_to(f64::from(f32::from(value))),
        }
    }

    pub(in crate::rt) fn seed_route(&mut self, unit: usize, value: f64) {
        if let Some(unit) = self.units.get_mut(unit) {
            unit.follow(value);
        }
    }

    pub(in crate::rt) fn fx_delivered(&self, unit: usize, index: usize) -> Option<f64> {
        self.units
            .get(unit)
            .and_then(|unit| unit.delivered.get(index).copied().flatten())
    }

    pub(in crate::rt) fn fx_param(&self, unit: usize, index: usize) -> Option<&FxParamDescriptor> {
        self.units
            .get(unit)
            .and_then(|unit| unit.effect.parameters().get(index))
    }

    pub(in crate::rt) fn hold_fx(&mut self, fx: Vec<Box<dyn DeckEffect>>, sample_rate: NonZeroU32) {
        self.units = fx
            .into_iter()
            .map(|mut effect| {
                effect.update_sample_rate(sample_rate);
                FxUnit {
                    delivered: vec![None; effect.parameters().len()].into_boxed_slice(),
                    effect,
                    route: 0.0,
                    mix: Ramp::at(0.0),
                    gate: Ramp::at(0.0),
                    send: SendLevel::CLOSED,
                    steps: transition_steps(sample_rate),
                }
            })
            .collect();
    }

    pub(in crate::rt) fn route_transition(
        &self,
        programs: Option<&DeckPrograms>,
        frames: usize,
    ) -> bool {
        self.units.iter().enumerate().any(|(index, unit)| {
            unit.moving()
                || programs
                    .and_then(|rows| rows.route_values(index, frames))
                    .is_some_and(|values| unit.route_changes(values))
        })
    }

    pub(super) fn run_fx(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        programs: Option<&DeckPrograms>,
    ) {
        for (index, unit) in self.units.iter_mut().enumerate() {
            unit.run(index, [left, right], &mut self.fx, programs);
        }
    }

    pub(in crate::rt) fn sync_fx_slots(
        &mut self,
        store: &crate::rt::FxSlotStore,
        programs: &DeckPrograms,
        offset: usize,
    ) {
        for (unit_idx, unit) in self.units.iter_mut().enumerate() {
            for param_idx in 0..unit.delivered.len() {
                let Some((seq, value)) =
                    store.param_at(FxSlotAddress::Rack(unit_idx), param_idx, offset)
                else {
                    continue;
                };
                if programs.accepts_param(unit_idx, param_idx, seq) {
                    unit.deliver_value(param_idx, value);
                }
            }
        }
    }

    delegate::delegate! {
        to self.units {
            #[call(len)]
            pub(in crate::rt) fn fx_units(&self) -> usize;
            #[call(iter)]
            #[expr($.map(|unit| unit.route))]
            pub(in crate::rt) fn fx_routes(&self) -> impl Iterator<Item = f64> + '_;
        }
    }
}

fn opens(route: f64) -> bool {
    route > 0.0
}

fn transition_steps(sample_rate: NonZeroU32) -> usize {
    (u64::from(sample_rate.get()) * ROUTE_TRANSITION_MS)
        .div_ceil(1000)
        .as_()
}

impl FxUnit {
    pub(super) fn advance(&mut self, rows: &DeckPrograms, unit: usize, frames: usize) {
        self.send.skip(frames);
        if let Some(value) = rows.route_values(unit, frames).and_then(<[f64]>::last) {
            self.follow(*value);
        }
        if let Some(last) = frames.checked_sub(1) {
            self.deliver(rows, unit, last, frames);
        }
    }

    fn changes_at(&self, rows: &DeckPrograms, unit: usize, frame: usize, frames: usize) -> bool {
        self.delivered.iter().enumerate().any(|(index, last)| {
            rows.param_values(unit, index, frames)
                .and_then(|values| values.get(frame))
                .is_some_and(|value| Some(value.to_bits()) != last.map(f64::to_bits))
        })
    }

    fn deliver(&mut self, rows: &DeckPrograms, unit: usize, frame: usize, frames: usize) {
        for index in 0..self.delivered.len() {
            if let Some(&value) = rows
                .param_values(unit, index, frames)
                .and_then(|values| values.get(frame))
            {
                self.deliver_value(index, value);
            }
        }
    }

    fn deliver_value(&mut self, index: usize, value: f64) {
        if let Some(last) = self.delivered.get_mut(index)
            && Some(value.to_bits()) != last.map(f64::to_bits)
        {
            self.effect.set(FxParamChange { index, value });
            *last = Some(value);
        }
    }

    fn feed(&mut self, [left, right]: [&[f32]; 2], buffers: &mut FxBuffers) {
        let frames = left.len().min(right.len());
        let [wet_left, wet_right] = &mut buffers.wet;
        let wet = [&mut wet_left[..frames], &mut wet_right[..frames]];
        if self.gate.settled() && self.gate.to == 1.0 {
            self.effect.process([left, right], wet);
            return;
        }
        let [input_left, input_right] = &mut buffers.input;
        let (input_left, input_right) = (&mut input_left[..frames], &mut input_right[..frames]);
        if self.gate.settled() {
            input_left.fill(0.0);
            input_right.fill(0.0);
            self.effect.process([input_left, input_right], wet);
            return;
        }
        input_left.copy_from_slice(left);
        input_right.copy_from_slice(right);
        if frames == 1 {
            let gate = self.gate.next();
            input_left[0] *= gate;
            input_right[0] *= gate;
            self.effect.process([input_left, input_right], wet);
            return;
        }
        let mut gates = [0.0; FADE_CHUNK];
        for start in (0..frames).step_by(FADE_CHUNK) {
            let end = (start + FADE_CHUNK).min(frames);
            let gates = &mut gates[..end - start];
            for gate in &mut *gates {
                *gate = self.gate.next();
            }
            kithara_dsp::multiply_in_place(&mut input_left[start..end], gates);
            kithara_dsp::multiply_in_place(&mut input_right[start..end], gates);
        }
        self.effect.process([input_left, input_right], wet);
    }

    fn follow(&mut self, value: f64) {
        if opens(value) != opens(self.route) {
            self.gate.retarget(f32::from(opens(value)), self.steps);
        }
        self.route = value;
        self.mix = Ramp::at(value.max(0.0).as_());
        self.send.follow(value);
    }

    pub(super) fn has_tail(&self) -> bool {
        !self.effect.tail_exhausted()
    }

    fn mix_in(
        &mut self,
        [left, right]: [&mut [f32]; 2],
        [wet_left, wet_right]: [&[f32]; 2],
        programmed: Option<&[f64]>,
    ) {
        if programmed.is_none() && self.mix.settled() {
            let mix = self.mix.to;
            if mix != 0.0 {
                for (dry, wet) in [(left, wet_left), (right, wet_right)] {
                    kithara_dsp::scale_in_place(dry, 1.0 - mix);
                    kithara_dsp::scale_add(wet, mix, dry);
                }
            }
            return;
        }
        let frames = left.len().min(right.len());
        if frames == 1 {
            let mix = programmed.map_or_else(|| self.mix.next(), |values| values[0].as_());
            let keep = 1.0 - mix;
            let mixes = [mix];
            for (dry, wet) in [(left, wet_left), (right, wet_right)] {
                dry[0] *= keep;
                kithara_dsp::mul_add(&wet[..1], &mixes, &mut dry[..1]);
            }
            return;
        }
        let mut mixes = [0.0; FADE_CHUNK];
        let mut keeps = [0.0; FADE_CHUNK];
        for start in (0..frames).step_by(FADE_CHUNK) {
            let end = (start + FADE_CHUNK).min(frames);
            let len = end - start;
            if let Some(programmed) = programmed {
                kithara_dsp::narrow_f64(&programmed[start..end], &mut mixes[..len]);
            } else {
                for mix in &mut mixes[..len] {
                    *mix = self.mix.next();
                }
            }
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
    }

    fn moving(&self) -> bool {
        !self.mix.settled() || !self.gate.settled()
    }

    fn process(
        &mut self,
        [left, right]: [&mut [f32]; 2],
        buffers: &mut FxBuffers,
        programmed: Option<&[f64]>,
        closed_tail: &mut Option<bool>,
    ) {
        let frames = left.len().min(right.len());
        let mut start = 0;
        while start < frames {
            let moving = self.mix.remaining().max(self.gate.remaining());
            let fed = moving != 0 || self.gate.to != 0.0;
            let end = if moving == 0 {
                frames
            } else {
                start + moving.min(frames - start)
            };
            if fed {
                *closed_tail = None;
            } else if !*closed_tail.get_or_insert_with(|| self.has_tail()) {
                return;
            }

            let (dry_left, dry_right) = (&mut left[start..end], &mut right[start..end]);
            self.feed([dry_left, dry_right], buffers);
            if !self.mix.settled()
                || self.mix.to != 0.0
                || (programmed.is_some() && opens(self.route))
            {
                let [wet_left, wet_right] = &buffers.wet;
                let len = end - start;
                self.mix_in(
                    [dry_left, dry_right],
                    [&wet_left[..len], &wet_right[..len]],
                    programmed.map(|values| &values[start..end]),
                );
            }
            start = end;
        }
    }

    fn route_changes(&self, values: &[f64]) -> bool {
        let open = opens(self.route);
        values
            .iter()
            .fold(false, |changes, &value| changes | (opens(value) != open))
    }

    /// Open the INSERT at a positive `value`, or close it, from the next frame.
    /// Opening sets gate to one and mix to `value`; closing sets both to zero.
    /// A new value while open moves the mix alone.
    fn route_to(&mut self, value: f64) {
        self.route = value;
        self.gate.retarget(f32::from(opens(value)), self.steps);
        self.mix.retarget(value.max(0.0).as_(), self.steps);
        self.send.route_to(value, self.steps);
    }

    fn run(
        &mut self,
        unit: usize,
        [left, right]: [&mut [f32]; 2],
        buffers: &mut FxBuffers,
        programs: Option<&DeckPrograms>,
    ) {
        let Some(rows) = programs else {
            self.process([left, right], buffers, None, &mut None);
            return;
        };
        let frames = left.len().min(right.len());
        let route = rows.route_values(unit, frames);
        let parameters =
            (0..self.delivered.len()).any(|index| rows.param_values(unit, index, frames).is_some());
        if parameters || route.is_some_and(|values| self.route_changes(values)) {
            self.run_timed(
                unit,
                [left, right],
                buffers,
                route,
                parameters.then_some(rows),
            );
            return;
        }
        if let Some(value) = route.and_then(<[f64]>::first) {
            self.follow(*value);
        }
        self.process([left, right], buffers, route, &mut None);
        if let Some(value) = route.and_then(<[f64]>::last) {
            self.follow(*value);
        }
    }

    fn run_timed(
        &mut self,
        unit: usize,
        [left, right]: [&mut [f32]; 2],
        buffers: &mut FxBuffers,
        route: Option<&[f64]>,
        parameters: Option<&DeckPrograms>,
    ) {
        let frames = left.len().min(right.len());
        let mut closed_tail = None;
        let mut start = 0;
        while start < frames {
            if let Some(rows) = parameters {
                self.deliver(rows, unit, start, frames);
            }
            if let Some(values) = route {
                self.follow(values[start]);
            }
            let mut end = start + 1;
            while end < frames
                && route.is_none_or(|values| opens(values[end]) == opens(self.route))
                && parameters.is_none_or(|rows| !self.changes_at(rows, unit, end, frames))
            {
                end += 1;
            }
            self.process(
                [&mut left[start..end], &mut right[start..end]],
                buffers,
                route.map(|values| &values[start..end]),
                &mut closed_tail,
            );
            if let Some(values) = route {
                self.follow(values[end - 1]);
            }
            start = end;
        }
    }

    pub(super) fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.steps = transition_steps(sample_rate);
        self.mix.retune(self.steps);
        self.gate.retune(self.steps);
        self.send.retune(self.steps);
        self.effect.update_sample_rate(sample_rate);
    }
}
