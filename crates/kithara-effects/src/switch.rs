use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::StatefulSample;
use num_traits::AsPrimitive;

use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamUnit, FxPrepareError, FxSlot, FxSlotParam,
    consts, deck_effect::stereo_frame_count,
};

/// A slot definition that puts the processor `inner` prepares behind a switch.
///
/// It declares the parameters of `inner` in their order, then Enabled: a
/// stepped 0 or 1 that starts at 0. Its processor crossfades linearly over
/// 5 ms between input and `inner`. While audible, `inner` receives full input;
/// when on, its output passes whole. Switched off, the input passes bit for bit
/// and `inner` gets no audio. On its return `inner` starts reset.
#[derive(Clone, Copy, Debug)]
pub struct Switch<C>(C);

impl<C> Switch<C> {
    /// Puts `inner` behind a switch that starts off.
    #[must_use]
    pub const fn new(inner: C) -> Self {
        Self(inner)
    }
}

impl<S, W: WorkingPlane, C: FxSlot<S, W>> FxSlot<S, W> for Switch<C> {
    delegate::delegate! {
        to self.0 {
            #[expr(with_enabled($))]
            fn parameters(&self) -> Vec<FxSlotParam>;
            #[expr(with_enabled($))]
            fn parameters_at(&self, rate: NonZeroU32) -> Vec<FxSlotParam>;
        }
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<W>>, FxPrepareError> {
        let inner = self.0.prepare(rate, max_rate, pools)?;
        let controls = inner.parameters().iter().cloned().enumerate();
        let cells = controls
            .map(|(index, domain)| (Cell::Control { index, choice: 0 }, domain))
            .chain([(Cell::Enabled, enabled())])
            .collect();
        Ok(Box::new(Switched::new([inner].into(), cells, 1, rate)))
    }
}

/// What one parameter of a [`Switched`] controls.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Cell {
    /// The choice that stands behind the switch, counted from 1; 0 is EMPTY.
    Selector,
    Enabled,
    /// Native parameter `index` of the choice at position `choice`.
    Control {
        choice: usize,
        index: usize,
    },
}

/// Prepared processors behind one switch, of which at most one stands there.
///
/// The output sums the input and every choice by shares that move linearly over
/// 5 ms to one source. A choice without a share is absent: it takes edits but no
/// audio, and it starts reset when the fade to it starts.
pub(crate) struct Switched<W> {
    choices: Box<[Box<dyn DeckEffect<W>>]>,
    cells: Box<[Cell]>,
    parameters: Box<[FxParamDescriptor]>,
    selected: usize,
    on: bool,
    /// The source the fade moves to: 0 is the input, then the choices.
    target: usize,
    /// The share of the input and of each choice where the fade started.
    from: Box<[f64]>,
    step: usize,
    steps: usize,
    scratch: [[W; consts::SWITCH_CHUNK_FRAMES]; 2],
}

impl<W: WorkingPlane> Switched<W> {
    /// Puts `choices` behind a switch that starts off, with `selected`
    /// standing there. `cells` declares its parameters in index order.
    pub(crate) fn new(
        choices: Box<[Box<dyn DeckEffect<W>>]>,
        cells: Vec<(Cell, FxParamDescriptor)>,
        selected: usize,
        rate: NonZeroU32,
    ) -> Self {
        let (cells, parameters): (Vec<_>, Vec<_>) = cells.into_iter().unzip();
        let steps = fade_steps(rate);
        Self {
            from: [1.0]
                .into_iter()
                .chain(choices.iter().map(|_| 0.0))
                .collect(),
            choices,
            cells: cells.into(),
            parameters: parameters.into(),
            selected,
            on: false,
            target: 0,
            step: steps,
            steps,
            scratch: [[W::ZERO; consts::SWITCH_CHUNK_FRAMES]; consts::STEREO.get()],
        }
    }

    const fn goal(&self) -> usize {
        if self.on { self.selected } else { 0 }
    }

    fn mix(&mut self, input: [&[W]; 2], [left, right]: [&mut [W]; 2]) {
        let frames = input[0].len();
        for (dry, out) in input.into_iter().zip([&mut *left, &mut *right]) {
            for (frame, (sample, out)) in dry.iter().zip(out).enumerate() {
                *out = sample.start_mix(self.share(0, frame + 1));
            }
        }
        for index in 0..self.choices.len() {
            let source = index + 1;
            if source != self.target && self.from[source] == 0.0 {
                continue;
            }
            let [wet_left, wet_right] = &mut self.scratch;
            let wet = [&mut wet_left[..frames], &mut wet_right[..frames]];
            self.choices[index].process(input, wet);
            for ((dry, wet), out) in input.iter().zip(&self.scratch).zip([&mut *left, &mut *right]) {
                for (frame, ((dry, wet), out)) in dry.iter().zip(wet).zip(out).enumerate() {
                    let share = self.share(source, frame + 1);
                    *out = out.add_wet(*dry, *wet, share);
                }
            }
        }
        self.step += frames;
    }

    /// Starts a fade from the present shares when the goal has moved.
    /// A choice that still has a share runs on; an absent one starts reset.
    fn retarget(&mut self) {
        let goal = self.goal();
        if goal == self.target {
            return;
        }
        for source in 0..self.from.len() {
            self.from[source] = self.share(source, 0);
        }
        self.target = goal;
        self.step = 0;
        if self.from[goal] == 0.0
            && let Some(choice) = self.target_choice()
        {
            choice.reset();
        }
    }

    fn settle(&mut self, input: [&[W]; 2], output: [&mut [W]; 2]) {
        self.step = self.steps;
        if let Some(choice) = self.target_choice() {
            choice.process(input, output);
        } else {
            for (dry, out) in input.into_iter().zip(output) {
                out.copy_from_slice(dry);
            }
        }
    }

    fn share(&self, source: usize, frames: usize) -> f64 {
        let goal = if source == self.target { 1.0 } else { 0.0 };
        let step = self.step + frames;
        if step >= self.steps {
            return goal;
        }
        let (step, steps): (f64, f64) = (step.as_(), self.steps.as_());
        self.from[source] + step / steps * (goal - self.from[source])
    }

    fn target_choice(&mut self) -> Option<&mut Box<dyn DeckEffect<W>>> {
        self.choices.get_mut(self.target.checked_sub(1)?)
    }
}

impl<W: WorkingPlane> DeckEffect<W> for Switched<W> {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[W]; 2], output: [&mut [W]; 2]) {
        let Some(frames) = stereo_frame_count(input, &output) else {
            for out in output {
                out.fill(W::ZERO);
            }
            return;
        };
        if frames == 0 {
            return;
        }
        self.retarget();
        let [left, right] = output;
        let mut start = 0;
        while start < frames {
            let rest = frames - start;
            let fading = self.steps.saturating_sub(self.step + 1);
            let span = if fading == 0 {
                rest
            } else {
                rest.min(fading).min(consts::SWITCH_CHUNK_FRAMES)
            };
            let end = start + span;
            let input = input.map(|plane| &plane[start..end]);
            let output = [&mut left[start..end], &mut right[start..end]];
            if fading == 0 {
                self.settle(input, output);
            } else {
                self.mix(input, output);
            }
            start = end;
        }
    }

    fn reset(&mut self) {
        self.target = self.goal();
        self.step = self.steps;
        if let Some(choice) = self.target_choice() {
            choice.reset();
        }
    }

    /// Keeps the selection or Enabled when `change` lies outside its domain.
    /// The next frame processed starts one fade for all edits before it.
    fn set(&mut self, change: FxParamChange) {
        let FxParamChange { index, value } = change;
        let declared = |domain: &FxParamDescriptor| domain.contains(value);
        if !self.parameters.get(index).is_some_and(declared) {
            return;
        }
        match self.cells[index] {
            Cell::Selector => self.selected = value.as_(),
            Cell::Enabled => self.on = value == 1.0,
            Cell::Control { choice, index } => {
                self.choices[choice].set(FxParamChange { index, value });
            }
        }
    }

    fn set_half_beat(&mut self, seconds: f64) {
        for choice in &mut self.choices {
            choice.set_half_beat(seconds);
        }
    }

    fn tail_exhausted(&self) -> bool {
        let choice = self.target.checked_sub(1).map(|index| &self.choices[index]);
        self.goal() == self.target
            && self.step == self.steps
            && choice.is_none_or(|choice| choice.tail_exhausted())
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        for choice in &mut self.choices {
            choice.update_sample_rate(sample_rate);
        }
        let steps = fade_steps(sample_rate);
        self.step = (self.step * steps + self.steps / 2) / self.steps;
        self.steps = steps;
    }
}

pub(crate) fn enabled() -> FxParamDescriptor {
    FxParamDescriptor::checked(0.0..=1.0, FxParamUnit::Ratio, None)
        .expect("invariant: 0..=1 is an integral ordered range")
}

fn with_enabled(mut parameters: Vec<FxSlotParam>) -> Vec<FxSlotParam> {
    parameters.extend(FxSlotParam::checked(enabled(), 0.0));
    parameters
}

fn fade_steps(rate: NonZeroU32) -> usize {
    (u64::from(rate.get()) * consts::SWITCH_FADE_MS)
        .div_ceil(1_000)
        .as_()
}

pub(crate) trait WorkingPlane: Copy + Send + 'static {
    const ZERO: Self;

    fn start_mix(self, share: f64) -> Self;
    fn add_wet(self, dry: Self, wet: Self, share: f64) -> Self;
}

impl WorkingPlane for f32 {
    const ZERO: Self = 0.0;

    fn start_mix(self, share: f64) -> Self {
        let gain: f32 = share.as_();
        self * gain
    }

    fn add_wet(self, _: Self, wet: Self, share: f64) -> Self {
        self + wet.start_mix(share)
    }
}

impl WorkingPlane for f64 {
    const ZERO: Self = 0.0;

    fn start_mix(self, share: f64) -> Self {
        self * share
    }

    fn add_wet(self, _: Self, wet: Self, share: f64) -> Self {
        self + wet * share
    }
}

impl WorkingPlane for i128 {
    const ZERO: Self = 0;

    fn start_mix(self, _: f64) -> Self {
        self
    }

    fn add_wet(self, dry: Self, wet: Self, share: f64) -> Self {
        let Ok(value) = i64::lerp(dry, wet, share) else {
            return 0;
        };
        self.saturating_add(value.saturating_sub(dry))
    }
}
