use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use num_traits::AsPrimitive;

use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamUnit, FxPrepareError, FxSlot, FxSlotParam,
    consts,
};

/// A slot definition that puts the processor `inner` prepares behind a switch.
///
/// It declares the parameters of `inner` in their order, then Enabled: a
/// stepped 0 or 1 that starts at 0. Its processor crossfades linearly over
/// 5 ms between input and `inner`. While audible, `inner` receives full input;
/// when on, its output passes whole. Switched off, the input passes bit for bit while
/// `inner` hears silence until its tail is exhausted, and then no calls.
#[derive(Clone, Copy, Debug)]
pub struct Switch<C>(C);

impl<C> Switch<C> {
    /// Puts `inner` behind a switch that starts off.
    #[must_use]
    pub const fn new(inner: C) -> Self {
        Self(inner)
    }
}

impl<S, C: FxSlot<S>> FxSlot<S> for Switch<C> {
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
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        let inner = self.0.prepare(rate, max_rate, pools)?;
        let parameters = inner.parameters().iter().cloned().chain([enabled()]);
        Ok(Box::new(Switched {
            parameters: parameters.collect(),
            inner,
            on: false,
            fade: 0,
            steps: fade_steps(rate),
        }))
    }
}

/// A prepared processor behind its switch.
struct Switched {
    inner: Box<dyn DeckEffect>,
    parameters: Box<[FxParamDescriptor]>,
    /// The position Enabled sets the fade moving toward.
    on: bool,
    /// Frames into the fade, from 0 (the input) to `steps` (the processed output).
    fade: usize,
    steps: usize,
}

impl Switched {
    /// Mixes the processed `output` with `input` while the fade moves, one frame at a time.
    fn crossfade(&mut self, input: [&[f32]; 2], output: [&mut [f32]; 2]) {
        let [in_left, in_right] = input;
        let [out_left, out_right] = output;
        let steps: f32 = self.steps.as_();
        let frames = in_left
            .iter()
            .zip(in_right)
            .zip(out_left.iter_mut().zip(out_right));
        for ((dry_left, dry_right), (left, right)) in frames {
            if self.on && self.fade == self.steps {
                return;
            }
            self.fade = if self.on {
                self.fade + 1
            } else {
                self.fade - 1
            };
            let fade: f32 = self.fade.as_();
            let share = fade / steps;
            *left = (1.0 - share) * dry_left + share * *left;
            *right = (1.0 - share) * dry_right + share * *right;
        }
    }

    /// Feeds `inner` up to `frames` of silence while its tail lasts, discarding what it writes.
    fn drain(&mut self, mut frames: usize) {
        if frames == 0 || self.inner.tail_exhausted() {
            return;
        }
        let silence = [0.0; consts::SWITCH_CHUNK_FRAMES];
        let mut discard = [[0.0; consts::SWITCH_CHUNK_FRAMES]; 2];
        while frames > 0 && !self.inner.tail_exhausted() {
            let count = frames.min(consts::SWITCH_CHUNK_FRAMES);
            let [left, right] = &mut discard;
            self.inner.process(
                [&silence[..count], &silence[..count]],
                [&mut left[..count], &mut right[..count]],
            );
            frames -= count;
        }
    }
}

impl DeckEffect for Switched {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Silences `output` when the planes disagree in length.
    fn process(&mut self, input: [&[f32]; 2], output: [&mut [f32]; 2]) {
        let [in_left, in_right] = input;
        let [out_left, out_right] = output;
        let frames = in_left.len();
        if [in_right.len(), out_left.len(), out_right.len()] != [frames; 3] {
            out_left.fill(0.0);
            out_right.fill(0.0);
            return;
        }
        let heard = if self.on {
            frames
        } else {
            self.fade.saturating_sub(1).min(frames)
        };
        let (heard_left, rest_left) = out_left.split_at_mut(heard);
        let (heard_right, rest_right) = out_right.split_at_mut(heard);
        let (dry_left, other_left) = in_left.split_at(heard);
        let (dry_right, other_right) = in_right.split_at(heard);
        if heard > 0 {
            self.inner
                .process([dry_left, dry_right], [&mut *heard_left, &mut *heard_right]);
            self.crossfade([dry_left, dry_right], [heard_left, heard_right]);
        }
        if heard < frames {
            self.fade = 0;
            rest_left.copy_from_slice(other_left);
            rest_right.copy_from_slice(other_right);
            self.drain(frames - heard);
        }
    }

    fn set(&mut self, change: FxParamChange) {
        let enabled = self.inner.parameters().len();
        if change.index < enabled {
            self.inner.set(change);
        } else if change.index == enabled
            && self
                .parameters
                .get(enabled)
                .is_some_and(|domain| domain.contains(change.value))
        {
            self.on = change.value == 1.0;
        }
    }

    /// Unfinished while the fade moves or `inner` still holds a tail.
    fn tail_exhausted(&self) -> bool {
        let settled = if self.on { self.steps } else { 0 };
        self.fade == settled && self.inner.tail_exhausted()
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.inner.update_sample_rate(sample_rate);
        let steps = fade_steps(sample_rate);
        self.fade = (self.fade * steps + self.steps / 2) / self.steps;
        self.steps = steps;
    }
}

fn enabled() -> FxParamDescriptor {
    FxParamDescriptor::checked(0.0..=1.0, FxParamUnit::Ratio, None)
        .expect("invariant: 0..=1 is an integral ordered range")
}

fn with_enabled(mut parameters: Vec<FxSlotParam>) -> Vec<FxSlotParam> {
    parameters.extend(FxSlotParam::checked(enabled(), 0.0));
    parameters
}

/// Frames the fade takes at `rate`, rounded up.
fn fade_steps(rate: NonZeroU32) -> usize {
    (u64::from(rate.get()) * consts::SWITCH_FADE_MS)
        .div_ceil(1_000)
        .as_()
}
