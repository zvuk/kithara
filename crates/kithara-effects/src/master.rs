use std::{num::NonZeroU32, ops::Range};

use kithara_bufpool::PoolRegion;
use num_traits::{AsPrimitive, ToPrimitive};

use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamUnit, FxPrepareError, FxSlot, FxSlotParam,
    switch::{Cell, Switched, enabled},
};

/// A built-in processor that can stand in an assignable master slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MasterFx {
    Sub,
    /// Three gentle bands. The menu shows it as EQ.
    Tone,
    Glue,
    Drive,
}

/// The cells of an assignable slot: a selector, Enabled and one range of
/// native parameters per choice.
///
/// The selector holds the position of the chosen processor in the list,
/// counted from 1, or 0 for EMPTY. Each choice keeps its own range, so its
/// values stay in place while another processor stands in the slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FxChoices(Box<[(MasterFx, Range<usize>)]>);

impl FxChoices {
    pub const ENABLED: usize = 1;
    pub const SELECTOR: usize = 0;

    fn new(choices: impl Iterator<Item = (MasterFx, usize)>) -> Self {
        let mut start = Self::ENABLED + 1;
        let ranges = choices.map(|(choice, controls)| {
            let range = start..start + controls;
            start = range.end;
            (choice, range)
        });
        Self(ranges.collect())
    }

    /// The value cell `change.index` takes while the selector holds
    /// `selector`. An empty slot stays off, so the next choice starts off.
    #[must_use]
    pub fn admit(selector: f64, change: FxParamChange) -> f64 {
        if change.index == Self::ENABLED && selector == 0.0 {
            0.0
        } else {
            change.value
        }
    }

    /// The choice the selector value `selector` stands for, if any.
    #[must_use]
    pub fn at(&self, selector: f64) -> Option<MasterFx> {
        let position = selector.to_usize()?.checked_sub(1)?;
        self.0.get(position).map(|(choice, _)| *choice)
    }

    /// The cells of the native parameters of `choice`, if the slot offers it.
    #[must_use]
    pub fn controls(&self, choice: MasterFx) -> Option<Range<usize>> {
        let mut choices = self.0.iter();
        choices.find_map(|(offered, range)| (*offered == choice).then(|| range.clone()))
    }

    /// The processors the slot offers, in menu order.
    pub fn iter(&self) -> impl Iterator<Item = MasterFx> {
        self.0.iter().map(|(choice, _)| *choice)
    }

    /// The selector value of `choice`, or of EMPTY for `None`, if the slot
    /// offers it.
    #[must_use]
    pub fn selector(&self, choice: Option<MasterFx>) -> Option<f64> {
        let Some(choice) = choice else {
            return Some(0.0);
        };
        let position = self.iter().position(|offered| offered == choice)?;
        Some((position + 1).as_())
    }
}

/// A slot definition in which one of several processors can stand.
///
/// It prepares every choice, so a selection prepares nothing. A change of the
/// selection or of Enabled crossfades linearly over 5 ms from the full signal
/// heard before to the full signal of the choice, or to the input when the
/// slot is off or empty. An absent choice takes edits but no audio.
pub struct MasterSlot<S> {
    choices: Vec<Choice<S>>,
    initial: MasterFx,
}

struct Choice<S> {
    fx: MasterFx,
    slot: Box<dyn FxSlot<S>>,
}

impl<S> Choice<S> {
    /// Prepares the processor. It must have the parameters its definition
    /// declares, also at `rate`: the slot lays out its cells from these.
    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        let effect = self.slot.prepare(rate, max_rate, pools)?;
        let schemas = [self.slot.parameters(), self.slot.parameters_at(rate)];
        let matches = schemas.iter().all(|schema| {
            let declared = schema.iter().map(FxSlotParam::descriptor);
            declared.eq(effect.parameters())
        });
        if matches {
            Ok(effect)
        } else {
            Err(FxPrepareError::ChoiceMismatch { choice: self.fx })
        }
    }
}

impl<S> MasterSlot<S> {
    /// A slot that starts off, with `initial` in it. It starts empty while
    /// it does not offer `initial`. A slot that offers nothing stays empty.
    #[must_use]
    pub const fn new(initial: MasterFx) -> Self {
        Self {
            initial,
            choices: Vec::new(),
        }
    }

    /// Adds `fx`, prepared from `slot`, at the end of the menu. A processor
    /// already on the menu keeps its place and takes the new definition.
    #[must_use]
    pub fn offer<C: FxSlot<S> + 'static>(mut self, fx: MasterFx, slot: C) -> Self {
        let slot = Box::new(slot);
        let choice = Choice { fx, slot };
        let mut choices = self.choices.iter_mut();
        match choices.find(|offered| offered.fx == fx) {
            Some(offered) => *offered = choice,
            None => self.choices.push(choice),
        }
        self
    }

    fn declare(&self, parameters: impl Fn(&dyn FxSlot<S>) -> Vec<FxSlotParam>) -> Vec<FxSlotParam> {
        let slot = [
            FxSlotParam::checked(self.selector(), self.position().as_()),
            FxSlotParam::checked(enabled(), 0.0),
        ];
        let choices = self.choices.iter();
        slot.into_iter()
            .flatten()
            .chain(choices.flat_map(|choice| parameters(&*choice.slot)))
            .collect()
    }

    fn position(&self) -> usize {
        let mut choices = self.choices.iter();
        choices
            .position(|choice| choice.fx == self.initial)
            .map_or(0, |index| index + 1)
    }

    fn selector(&self) -> FxParamDescriptor {
        FxParamDescriptor::checked(0.0..=self.choices.len().as_(), FxParamUnit::Ratio, None)
            .expect("invariant: a list length is an integral upper bound")
    }
}

impl<S> FxSlot<S> for MasterSlot<S> {
    fn choices(&self) -> Option<FxChoices> {
        let choices = self.choices.iter();
        Some(FxChoices::new(
            choices.map(|choice| (choice.fx, choice.slot.parameters().len())),
        ))
    }

    fn parameters(&self) -> Vec<FxSlotParam> {
        self.declare(|slot| slot.parameters())
    }

    fn parameters_at(&self, rate: NonZeroU32) -> Vec<FxSlotParam> {
        self.declare(|slot| slot.parameters_at(rate))
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        let choices = self.choices.iter();
        let choices: Box<[_]> = choices
            .map(|choice| choice.prepare(rate, max_rate, pools))
            .collect::<Result<_, _>>()?;
        let mut cells = vec![
            (Cell::Selector, self.selector()),
            (Cell::Enabled, enabled()),
        ];
        for (choice, effect) in choices.iter().enumerate() {
            let controls = effect.parameters().iter().cloned().enumerate();
            cells.extend(controls.map(|(index, domain)| (Cell::Control { choice, index }, domain)));
        }
        Ok(Box::new(Switched::new(
            choices,
            cells,
            self.position(),
            rate,
        )))
    }
}
