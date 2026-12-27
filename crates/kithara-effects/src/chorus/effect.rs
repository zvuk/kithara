use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_dsp::{
    StatefulSample,
    delay::{DelayError, DelayLine},
    filter::StatefulError,
    last_loud,
};
use num_traits::{AsPrimitive, ToPrimitive};

use super::{BaseDelay, ChorusConfig, Depth, Rate, StereoPhase, math, parameters::ChorusParam};
use crate::{DeckEffect, FxParamChange, FxParamDescriptor, consts, delay::delay_ramp_frames};

#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ChorusError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Delay(#[from] DelayError),
    #[error("chorus geometry is not representable at {0} Hz")]
    Geometry(NonZeroU32),
    #[error("chorus input and wet output must have the same stereo frame count")]
    Shape,
    #[error("chorus parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error("chorus parameter bounds do not form valid native domains")]
    ParameterDomain,
}

#[derive(Clone, Copy, Debug)]
struct Cross {
    from: math::TapVoice,
    done: usize,
}

#[derive(Debug)]
pub struct Chorus(Prepared<DelayLine>);

#[derive(Debug)]
struct Prepared<L> {
    line: L,
    sample_rate: NonZeroU32,
    max_rate: NonZeroU32,
    lfo_rate: Rate,
    voice: math::TapVoice,
    cross: Option<Cross>,
    pending: Option<math::TapConfig>,
    cross_frames: NonZeroUsize,
    phase: f64,
    phase_step: f64,
    parameters: [FxParamDescriptor; 4],
    tail_age: u64,
}

impl ChorusConfig {
    fn declarations(&self) -> Vec<crate::FxSlotParam> {
        let domains = math::parameter_domains().expect("chorus parameter domains");
        let vals = [
            f64::from(self.base_delay()),
            f64::from(self.rate()),
            f64::from(self.depth()),
            f64::from(self.stereo_phase()),
        ];
        crate::FxSlotParam::from_domains(domains, vals)
    }
}

impl<S: HasPool<f32>> crate::FxSlot<S> for ChorusConfig {
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        self.declarations()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, crate::FxPrepareError> {
        Ok(Box::new(Chorus::new(rate, max_rate, *self, pools)?))
    }
}

impl Chorus {
    /// Prepares stereo chorus delay storage for every rate up to `max_rate` off
    /// the audio thread.
    ///
    /// # Errors
    /// Refuses a maximum rate below `rate`, unavailable pool storage,
    /// unrepresentable geometry, or invalid parameter domains.
    pub fn new<S: HasPool<f32>>(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: ChorusConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, ChorusError> {
        if max_rate < rate {
            return Err(ChorusError::Geometry(max_rate));
        }
        let line = DelayLine::new(consts::STEREO, math::capacity_frames(max_rate)?, pools)?;
        Prepared::new(rate, max_rate, config, line).map(Self)
    }

    delegate::delegate! {
        to self.0 {
            pub fn parameters(&self) -> &[FxParamDescriptor];
            /// Writes the wet signal for equal stereo planes.
            /// # Errors
            /// Refuses mismatched planes before processing.
            pub fn process(
                &mut self,
                input: [&[f32]; 2],
                wet: [&mut [f32]; 2],
            ) -> Result<(), ChorusError>;
            pub fn reset(&mut self);
            /// Retunes without replacing the delay history.
            /// # Errors
            /// Refuses rates above the prepared maximum.
            pub fn retune(&mut self, rate: NonZeroU32) -> Result<(), ChorusError>;
            /// Starts a tap transition or changes the LFO rate.
            /// # Errors
            /// Refuses unknown parameters and values outside the declared range.
            pub fn set(&mut self, change: FxParamChange) -> Result<(), ChorusError>;
            pub fn tail_exhausted(&self) -> bool;
        }
    }
}

pub(super) trait History {
    fn reset(&mut self);
}

impl History for DelayLine {
    fn reset(&mut self) {
        Self::reset(self);
    }
}

impl<T: StatefulSample> History for crate::dsp::Ring<T> {
    fn reset(&mut self) {
        Self::reset(self);
    }
}

impl<L: History> Prepared<L> {
    fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: ChorusConfig,
        line: L,
    ) -> Result<Self, ChorusError> {
        let parameters = math::parameter_domains()?;
        let lfo_rate = config.rate();
        let cfg = math::TapConfig {
            base_delay: config.base_delay(),
            depth: config.depth(),
            stereo_phase: config.stereo_phase(),
        };
        let voice = math::TapVoice::try_new(rate, cfg)?;
        let (sample_rate, cross, pending) = (rate, None, None);
        let cross_frames = delay_ramp_frames(rate);
        let (phase, phase_step) = (0.0, math::phase_increment(rate, lfo_rate));
        let tail_age = voice.geom.tail_bound;
        Ok(Self {
            line,
            sample_rate,
            max_rate,
            lfo_rate,
            voice,
            cross,
            pending,
            cross_frames,
            phase,
            phase_step,
            parameters,
            tail_age,
        })
    }

    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }
}

impl Prepared<DelayLine> {
    /// Writes the stereo wet chorus signal across arbitrary block partitions.
    ///
    /// # Errors
    /// [`ChorusError::Shape`] when frame counts differ; no signal or state is
    /// modified on refusal.
    pub fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) -> Result<(), ChorusError> {
        let frames =
            crate::deck_effect::stereo_frame_count(input, &wet).ok_or(ChorusError::Shape)?;
        let [first, second] = input;
        let [left, right] = wet;
        let mut cursor = 0;
        while cursor < frames {
            let span = active_span(self.voice, self.cross, self.cross_frames);
            let bound = active_tail_bound(self.voice, self.cross);
            let count = span_len(span, frames.wrapping_sub(cursor), bound, self.tail_age)?;
            let end = cursor.wrapping_add(count);
            let (in_span, out_span) = slice_stereo([first, second], [left, right], cursor..end)?;
            self.process_span(in_span, out_span)?;
            cursor = end;
        }
        Ok(())
    }

    fn process_span(
        &mut self,
        input: [&[f32]; 2],
        wet: [&mut [f32]; 2],
    ) -> Result<(), ChorusError> {
        let [in_left, in_right] = input;
        let [out_left, out_right] = wet;
        let count = in_left.len();
        let last = input.iter().filter_map(|plane| last_loud(plane, 0.0)).max();
        let was_exhausted = self.tail_exhausted();
        if was_exhausted && last.is_none() {
            math::advance_phase(&mut self.phase, self.phase_step, count);
            out_left.fill(0.0);
            out_right.fill(0.0);
            return Ok(());
        }
        let cross = self.cross.map(|c| (c.from, c.done, self.cross_frames));
        math::read_wet_pair(
            &self.line,
            (&mut self.phase, self.phase_step),
            &self.voice,
            cross,
            [out_left, out_right],
        )?;
        self.line.write(&[in_left, in_right], 0..count)?;
        let bound = active_tail_bound(self.voice, self.cross);
        math::record_tail(&mut self.line, last, count, (bound, &mut self.tail_age))?;
        advance_cross(self, count);
        if self.tail_exhausted() {
            finish_silent_cross(self, was_exhausted);
        }
        Ok(())
    }
}

impl<L: History> Prepared<L> {
    pub fn reset(&mut self) {
        finish_silent_cross(self, false);
        self.phase = 0.0;
    }

    /// Moves the running chorus to `sample_rate` inside prepared storage.
    ///
    /// # Errors
    /// [`ChorusError::Geometry`] when `sample_rate` exceeds `max_rate`, leaving
    /// the running state unchanged.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), ChorusError> {
        if sample_rate > self.max_rate {
            return Err(ChorusError::Geometry(sample_rate));
        }
        if sample_rate == self.sample_rate {
            return Ok(());
        }
        let was_exhausted = self.tail_exhausted();
        let voice = math::TapVoice::try_new(sample_rate, self.voice.cfg)?;
        let next_cross = delay_ramp_frames(sample_rate);
        let from = match self.cross {
            Some(c) => {
                let done = math::scale_cross_done(c.done, self.cross_frames, next_cross);
                Some((math::TapVoice::try_new(sample_rate, c.from.cfg)?, done))
            }
            None => None,
        };
        if let Some(pending) = self.pending {
            let _ = math::TapVoice::try_new(sample_rate, pending)?;
        }
        self.sample_rate = sample_rate;
        self.phase_step = math::phase_increment(sample_rate, self.lfo_rate);
        self.voice = voice;
        self.cross = from.map(|(from, done)| Cross { from, done });
        self.cross_frames = next_cross;
        advance_cross(self, 0);
        let bound = active_tail_bound(self.voice, self.cross);
        math::apply_tail_bound(&mut self.line, bound, &mut self.tail_age, was_exhausted);
        if self.tail_exhausted() {
            finish_silent_cross(self, was_exhausted);
        }
        Ok(())
    }

    /// Applies a native parameter from the next frame while keeping delay history.
    /// Tap geometry and stereo phase changes crossfade linearly over 20 ms.
    ///
    /// # Errors
    /// Refuses undeclared indices or values outside their ranged domains without
    /// altering the running configuration.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), ChorusError> {
        let invalid = || ChorusError::Parameter {
            index: change.index,
            value: change.value,
        };
        let mut cfg = self.pending.unwrap_or(self.voice.cfg);
        let param = ChorusParam::try_from(change.index).map_err(|()| invalid())?;
        match param {
            ChorusParam::BaseDelay => {
                cfg.base_delay = BaseDelay::checked(change.value).ok_or_else(invalid)?;
            }
            ChorusParam::Rate => {
                let lfo_rate = Rate::checked(change.value).ok_or_else(invalid)?;
                self.lfo_rate = lfo_rate;
                self.phase_step = math::phase_increment(self.sample_rate, lfo_rate);
                return Ok(());
            }
            ChorusParam::Depth => cfg.depth = Depth::checked(change.value).ok_or_else(invalid)?,
            ChorusParam::StereoPhase => {
                cfg.stereo_phase = StereoPhase::checked(change.value).ok_or_else(invalid)?;
            }
        }
        retarget_voice(self, cfg)
    }

    #[must_use]
    pub fn tail_exhausted(&self) -> bool {
        self.tail_age >= active_tail_bound(self.voice, self.cross)
    }
}

crate::deck_effect::impl_deck_effect!(Chorus);

fn active_span(voice: math::TapVoice, cross: Option<Cross>, cross_frames: NonZeroUsize) -> usize {
    let base = voice.geom.span.get();
    cross.map_or(base, |c| {
        base.min(c.from.geom.span.get())
            .min(cross_frames.get().saturating_sub(c.done))
    })
}

fn active_tail_bound(voice: math::TapVoice, cross: Option<Cross>) -> u64 {
    cross.map_or(voice.geom.tail_bound, |c| {
        voice.geom.tail_bound.max(c.from.geom.tail_bound)
    })
}

fn retarget_voice(
    chorus: &mut Prepared<impl History>,
    cfg: math::TapConfig,
) -> Result<(), ChorusError> {
    let next = math::TapVoice::try_new(chorus.sample_rate, cfg)?;
    if chorus.tail_exhausted() {
        chorus.voice = next;
        chorus.cross = None;
        chorus.pending = None;
        chorus.tail_age = next.geom.tail_bound;
        return Ok(());
    }
    match chorus.cross {
        Some(cross) if cross.done == 0 => {
            chorus.pending = None;
            chorus.voice = next;
            if next.cfg == cross.from.cfg {
                chorus.cross = None;
            }
        }
        Some(_) => {
            chorus.pending = (cfg != chorus.voice.cfg).then_some(cfg);
        }
        None if cfg != chorus.voice.cfg => {
            let (from, done) = (chorus.voice, 0);
            chorus.cross = Some(Cross { from, done });
            chorus.voice = next;
        }
        None => {}
    }
    if chorus.tail_exhausted() {
        finish_silent_cross(chorus, false);
    }
    Ok(())
}

fn advance_cross(chorus: &mut Prepared<impl History>, frames: usize) {
    let Some(cross) = &mut chorus.cross else {
        return;
    };
    cross.done = cross.done.saturating_add(frames);
    if cross.done < chorus.cross_frames.get() {
        return;
    }
    chorus.cross = None;
    if let Some(cfg) = chorus.pending.take().filter(|&cfg| cfg != chorus.voice.cfg)
        && let Ok(next) = math::TapVoice::try_new(chorus.sample_rate, cfg)
    {
        if chorus.tail_age < chorus.voice.geom.tail_bound.max(next.geom.tail_bound) {
            let (from, done) = (chorus.voice, 0);
            chorus.cross = Some(Cross { from, done });
        }
        chorus.voice = next;
    }
    if chorus.cross.is_none() && chorus.tail_age >= chorus.voice.geom.tail_bound {
        chorus.tail_age = chorus.voice.geom.tail_bound;
        chorus.line.reset();
    }
}

fn finish_silent_cross(chorus: &mut Prepared<impl History>, was_exhausted: bool) {
    let had_transition = chorus.cross.take().is_some() || chorus.pending.is_some();
    if let Some(cfg) = chorus.pending.take()
        && let Ok(next) = math::TapVoice::try_new(chorus.sample_rate, cfg)
    {
        chorus.voice = next;
    }
    chorus.tail_age = chorus.voice.geom.tail_bound;
    if !was_exhausted || had_transition {
        chorus.line.reset();
    }
}

fn span_len(span: usize, rem: usize, bound: u64, age: u64) -> Result<usize, ChorusError> {
    let count = span.min(rem);
    if age >= bound {
        return Ok(count);
    }
    let left = bound.wrapping_sub(age);
    left.min(count.to_u64().ok_or(ChorusError::Shape)?)
        .to_usize()
        .ok_or(ChorusError::Shape)
}

type StereoSpan<'buf> = ([&'buf [f32]; 2], [&'buf mut [f32]; 2]);

fn slice_stereo<'buf>(
    [in_l, in_r]: [&'buf [f32]; 2],
    [out_l, out_r]: [&'buf mut [f32]; 2],
    range: std::ops::Range<usize>,
) -> Result<StereoSpan<'buf>, ChorusError> {
    let ins = in_l.get(range.clone()).zip(in_r.get(range.clone()));
    let outs = out_l.get_mut(range.clone()).zip(out_r.get_mut(range));
    let ((il, ir), (ol, or)) = ins.zip(outs).ok_or(ChorusError::Shape)?;
    Ok(([il, ir], [ol, or]))
}

impl<S, T> crate::FxSlot<S, T::History> for crate::TypedSlot<T, ChorusConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq,
{
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        self.config.declarations()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<T::History>>, crate::FxPrepareError> {
        if max_rate < rate {
            return Err(ChorusError::Geometry(max_rate).into());
        }
        let line = crate::dsp::Ring::<T>::new(math::capacity_frames(max_rate)?.get())?;
        Ok(Box::new(Prepared::new(rate, max_rate, self.config, line)?))
    }
}

impl<T: StatefulSample> Prepared<crate::dsp::Ring<T>> {
    fn read_voice(&self, voice: math::TapVoice) -> Result<[T::History; 2], StatefulError> {
        let mut pair = [T::ZERO; 2];
        let geometry = (voice.geom.base_frames, voice.geom.depth_frames);
        for (channel, offset) in [0.0, f64::from(voice.cfg.stereo_phase)].into_iter().enumerate() {
            let mut delay = [0.0];
            math::fill_channel_delays(&[self.phase], offset, geometry, &mut [0.0], &mut delay);
            pair[channel] = self.line.read(delay[0])?[channel];
        }
        Ok(pair)
    }

    fn read_frame(&self) -> Result<[T::History; 2], StatefulError> {
        let mut pair = self.read_voice(self.voice)?;
        if let Some(cross) = self.cross {
            let old = self.read_voice(cross.from)?;
            let done: f64 = (cross.done + 1).as_();
            let frames: f64 = self.cross_frames.get().as_();
            for (wet, dry) in pair.iter_mut().zip(old) {
                *wet = T::lerp(dry, *wet, done / frames)?;
            }
        }
        Ok(pair)
    }
}

impl<T> DeckEffect<T::History> for Prepared<crate::dsp::Ring<T>>
where
    T: StatefulSample,
    T::History: Send + PartialEq,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        let Some(frames) = crate::deck_effect::stereo_frame_count(input, &wet) else {
            for plane in wet {
                plane.fill(T::ZERO);
            }
            return;
        };
        let [left, right] = wet;
        for i in 0..frames {
            let dry = input.map(|plane| plane[i]);
            let silent = dry == [T::ZERO; 2];
            if silent && self.tail_exhausted() {
                left[i] = T::ZERO;
                right[i] = T::ZERO;
            } else {
                let Ok([l, r]) = self.read_frame() else {
                    self.reset();
                    left.fill(T::ZERO);
                    right.fill(T::ZERO);
                    return;
                };
                left[i] = l;
                right[i] = r;
                self.line.write(dry);
                self.tail_age = if silent { self.tail_age.saturating_add(1) } else { 0 };
                advance_cross(self, 1);
                if self.tail_exhausted() {
                    finish_silent_cross(self, false);
                }
            }
            self.phase = math::wrap_phase(self.phase + self.phase_step);
        }
    }

    fn reset(&mut self) {
        Self::reset(self);
    }

    fn set(&mut self, change: FxParamChange) {
        let _ = Self::set(self, change);
    }

    fn tail_exhausted(&self) -> bool {
        Self::tail_exhausted(self)
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        let _ = self.retune(rate);
    }
}
