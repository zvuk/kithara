use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_command::Seq;
use kithara_config::LiveConfig;
use kithara_dsp::param::{SmoothedParam, SmootherConfig};
use kithara_effects::{
    GainDb,
    eq::{EqConfig, EqError, EqLayout, GainShapeError, StereoEq, generate_log_spaced_bands},
    filter::{FilterEffect, FilterKnob},
};
use kithara_signal::FaderValue;
use num_traits::cast::AsPrimitive;

use super::fx::{FxBuffers, FxUnit};
use crate::{
    bridge::{CrossfaderGain, DeckMixSettings, DeckMixSettingsChange, DeckParameter},
    consts::GAIN_SPAN,
    rt::{DeckMixerConfig, command::DeckPrograms, processor::StreamShape},
};

#[derive(Clone, Copy)]
enum OutputFactor {
    /// Retain the single-control gain if the other control leaves the combined ramp.
    Combined(f32),
    Program(Seq),
    Takeover(SmoothedParam),
    /// Keep a settled manual factor outside a moving output ramp.
    Fixed,
}

impl OutputFactor {
    fn separate(&self) -> bool {
        !matches!(self, Self::Combined(_))
    }

    fn manual_factor(&self) -> bool {
        matches!(self, Self::Takeover(_) | Self::Fixed)
    }
}

/// A deck's chain in Traktor's Insert order: trim, equaliser, FX units in
/// series, the filter knob, then fader and crossfader.
pub(crate) struct RenderPass {
    trim_value: f32,
    trim_takeover: bool,
    mix: DeckMixSettings,
    trim: SmoothedParam,
    control_buffers: [SampleBuffer; DeckParameter::CHANNELS],
    eq: StereoEq,
    pub(super) units: Box<[FxUnit]>,
    filter: FilterEffect,
    pub(super) fx: FxBuffers,
    /// The units that wrote their send pair in this block, one bit each.
    pub(super) sent: u64,
    /// Fader times crossfader after the units, cutting their tails; programmed factors stay outside its target.
    output: SmoothedParam,
    output_current: f32,
    output_factors: [OutputFactor; DeckParameter::CHANNELS],
    priming: bool,
}

impl RenderPass {
    pub(crate) fn new<S>(
        pools: &PoolRegion<S>,
        shape: StreamShape,
        config: DeckMixerConfig,
    ) -> Result<Self, EqError>
    where
        S: HasPool<f32>,
    {
        let eq_config = EqConfig::builder(pools.clone()).build();
        let eq = if config.eq_bands() > 0 {
            let layout = EqLayout::new(
                &eq_config,
                &generate_log_spaced_bands(config.eq_bands()),
                config.sample_rate(),
            )?;
            StereoEq::with_layout(&eq_config, shape.sample_rate, Box::new(layout))
        } else {
            StereoEq::new(&eq_config, shape.sample_rate)
        };
        let capacity = usize::try_from(shape.max_block_frames.get()).unwrap_or(usize::MAX);
        let mix = config.mix();
        let mut filter = FilterEffect::new(shape.sample_rate, config.filter());
        filter.configure(mix.filter());
        filter.reset();
        Ok(Self {
            trim_value: f32::from(mix.trim()),
            trim_takeover: false,
            mix,
            trim: smoothed(f32::from(mix.trim()), shape.sample_rate),
            output: smoothed(mix.output_gain(), shape.sample_rate),
            output_current: mix.output_gain(),
            output_factors: [
                OutputFactor::Combined(1.0),
                OutputFactor::Combined(manual_amplitude(mix, DeckParameter::VOLUME)),
                OutputFactor::Combined(manual_amplitude(mix, DeckParameter::CROSSFADER)),
            ],
            eq,
            units: Box::default(),
            fx: FxBuffers {
                input: [
                    pools.get_with_len::<f32>(capacity)?,
                    pools.get_with_len::<f32>(capacity)?,
                ],
                wet: [
                    pools.get_with_len::<f32>(capacity)?,
                    pools.get_with_len::<f32>(capacity)?,
                ],
            },
            filter,
            sent: 0,
            control_buffers: [
                pools.get_with_len::<f32>(capacity)?,
                pools.get_with_len::<f32>(capacity)?,
                pools.get_with_len::<f32>(capacity)?,
            ],
            priming: true,
        })
    }

    pub(in crate::rt) fn advance(
        &mut self,
        frames: usize,
        programs: &DeckPrograms,
    ) -> Result<(), GainShapeError> {
        self.prepare_output(Some(programs));
        for parameter in [
            DeckParameter::Trim,
            DeckParameter::Volume,
            DeckParameter::Crossfader,
        ] {
            if let Some(value) = parameter
                .fixed()
                .and_then(|index| programs.values(index, frames))
                .and_then(<[f64]>::last)
            {
                self.seed_channel(parameter, *value);
            }
        }
        self.eq.advance_gains(programs.eq_values(), frames)?;
        for (index, unit) in self.units.iter_mut().enumerate() {
            unit.advance(programs, index, frames);
        }
        let knobs = programs.values(DeckParameter::FILTER, frames);
        if let Some(value) = knobs.and_then(<[f64]>::last) {
            if let Some(knob) = FilterKnob::checked(*value) {
                self.filter.configure(knob);
                self.filter.reset();
            }
        } else {
            self.filter.advance(frames);
        }
        Ok(())
    }

    #[must_use]
    pub(crate) fn control_values(&self) -> [f64; DeckParameter::CHANNELS] {
        [
            f64::from(self.trim_value),
            f64::from(f32::from(self.mix.volume())),
            f64::from(f32::from(self.mix.crossfader())),
        ]
    }

    pub(in crate::rt) fn has_tail(&self) -> bool {
        !self.filter.tail_exhausted() || self.units.iter().any(FxUnit::has_tail)
    }

    pub(crate) fn idle(&mut self) {
        self.trim_takeover = false;
        self.trim.reset_to_target();
        self.trim_value = self.trim.target_value();
        for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
            if matches!(self.output_factors[index], OutputFactor::Program(_)) {
                continue;
            }
            self.output_factors[index] = OutputFactor::Combined(manual_amplitude(self.mix, index));
        }
        self.snap_output(output_target(self.mix, &self.output_factors));
    }

    fn prepare_output(&mut self, programs: Option<&DeckPrograms>) {
        let mut entering = false;
        for (index, parameter) in [
            (DeckParameter::VOLUME, DeckParameter::Volume),
            (DeckParameter::CROSSFADER, DeckParameter::Crossfader),
        ] {
            let factor = self.output_factors[index];
            if let Some(seq) = programs.and_then(|rows| rows.owner(parameter)) {
                entering |= !matches!(factor, OutputFactor::Program(old) if old == seq);
                self.output_factors[index] = OutputFactor::Program(seq);
            } else if matches!(factor, OutputFactor::Program(_)) {
                self.release_output(index);
            }
        }
        let target = output_target(self.mix, &self.output_factors);
        if entering {
            for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
                let OutputFactor::Combined(current) = &mut self.output_factors[index] else {
                    continue;
                };
                *current = manual_amplitude(self.mix, index);
            }
            self.snap_output(target);
        } else {
            self.output.set_value(target);
        }
    }

    fn release_output(&mut self, index: usize) {
        self.output_factors[index] = OutputFactor::Combined(manual_amplitude(self.mix, index));
        let (volume, cross) = if index == DeckParameter::VOLUME {
            (f32::from(self.mix.volume()), 1.0)
        } else {
            (1.0, f32::from(self.mix.crossfader()))
        };
        let mut current = [self.output_current];
        kithara_dsp::multiply_squared_in_place(&mut current, &[volume], &[cross]);
        self.snap_output(current[0]);
    }

    fn finish_takeovers(&mut self) {
        for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
            let factor = &mut self.output_factors[index];
            if let OutputFactor::Takeover(glide) = factor
                && glide.has_settled()
            {
                *factor = OutputFactor::Fixed;
            }
            if matches!(factor, OutputFactor::Fixed) && self.output.has_settled() {
                self.release_output(index);
            }
        }
    }

    fn write_output_factors(&mut self, programs: Option<&DeckPrograms>, frames: usize) {
        for (index, value) in [
            (DeckParameter::VOLUME, f32::from(self.mix.volume())),
            (DeckParameter::CROSSFADER, f32::from(self.mix.crossfader())),
        ] {
            let output = &mut self.control_buffers[index][..frames];
            match &mut self.output_factors[index] {
                OutputFactor::Combined(_) => output.fill(1.0),
                OutputFactor::Fixed => output.fill(value),
                OutputFactor::Takeover(glide) => write_takeover(glide, output),
                OutputFactor::Program(_) => {
                    let Some(values) = programs.and_then(|rows| rows.values(index, frames)) else {
                        output.fill(value);
                        continue;
                    };
                    kithara_dsp::narrow_f64(values, output);
                    if let Some(&value) = output.last() {
                        let parameter = if index == DeckParameter::VOLUME {
                            DeckParameter::Volume
                        } else {
                            DeckParameter::Crossfader
                        };
                        self.seed_channel(parameter, f64::from(value));
                    }
                }
            }
        }
    }

    pub(in crate::rt) fn run(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        programs: Option<&DeckPrograms>,
    ) -> Result<(), GainShapeError> {
        let frames = left.len().min(right.len());
        self.prepare_output(programs);
        let trim_values = programs.and_then(|rows| rows.values(DeckParameter::TRIM, frames));
        let trim_state = trim_values.is_none().then_some(self.trim);
        let trim = &mut self.control_buffers[DeckParameter::TRIM][..frames];
        let last = if self.trim_takeover && trim_values.is_none() {
            write_takeover(&mut self.trim, trim);
            self.trim_takeover = self.trim.is_smoothing();
            trim.last().copied()
        } else {
            self.trim_takeover = false;
            native_values(&mut self.trim, trim_values, trim, false)
        };
        if let Some(value) = last {
            self.trim_value = value;
        }
        apply_gain(trim_state, left, right, trim);
        let gains = programs.map_or(&[][..], DeckPrograms::eq_values);
        self.eq.process_with_gains(left, right, gains)?;
        self.run_fx(left, right, programs);
        let planes = &mut [&mut left[..frames], &mut right[..frames]];
        let knobs = programs.and_then(|rows| rows.values(DeckParameter::FILTER, frames));
        if let Some(knobs) = knobs {
            self.filter
                .process_program(planes, 0..frames, knobs)
                .expect("prepared stereo knob program");
        } else {
            self.filter
                .process(planes, 0..frames)
                .expect("stereo planes");
        }
        self.advance_combined(frames);
        let separate = self.output_factors.iter().any(OutputFactor::separate);
        let manual = separate && self.output_factors.iter().any(OutputFactor::manual_factor);
        if separate {
            self.write_output_factors(programs, frames);
        }
        let state = (!separate).then_some(self.output);
        let [output, volume, crossfader] = &mut self.control_buffers;
        let output = &mut output[..frames];
        let value = if manual && self.output.is_smoothing() {
            write_takeover(&mut self.output, output);
            output.last().copied()
        } else {
            native_values(&mut self.output, None, output, separate)
        };
        if self.output.has_settled() {
            self.output_current = self.output.target_value();
        } else if let Some(value) = value {
            self.output_current = value;
        }
        if separate {
            if matches!(
                self.output_factors[DeckParameter::VOLUME],
                OutputFactor::Takeover(_)
            ) {
                kithara_dsp::multiply_in_place(output, &volume[..frames]);
                kithara_dsp::multiply_in_place(output, &crossfader[..frames]);
            } else {
                kithara_dsp::multiply_squared_in_place(
                    output,
                    &volume[..frames],
                    &crossfader[..frames],
                );
            }
        }
        apply_gain(state, left, right, output);
        if manual {
            self.finish_takeovers();
        }
        Ok(())
    }

    pub(in crate::rt) fn seed_eq(&mut self, rows: &[Vec<f64>]) {
        self.eq
            .advance_gains(rows, 1)
            .expect("invariant: one addressed EQ frame");
    }

    fn seed_channel(&mut self, parameter: DeckParameter, value: f64) {
        let value: f32 = value.as_();
        match parameter {
            DeckParameter::Trim => {
                self.trim_value = value;
                self.trim.set_value(value);
                self.trim.reset_to_target();
            }
            DeckParameter::Volume => self
                .mix
                .apply_change(DeckMixSettingsChange::Volume(value.into())),
            DeckParameter::Crossfader => {
                if let Some(value) = CrossfaderGain::checked(value) {
                    self.mix
                        .apply_change(DeckMixSettingsChange::Crossfader(value));
                }
            }
            _ => unreachable!("only channel controls have a gain seed"),
        }
    }

    pub(in crate::rt) fn take_channel(&mut self, parameter: DeckParameter, value: f64) {
        self.seed_channel(parameter, value);
        let (index, other) = match parameter {
            DeckParameter::Trim => {
                self.trim_takeover = true;
                return;
            }
            DeckParameter::Volume => (DeckParameter::VOLUME, DeckParameter::CROSSFADER),
            DeckParameter::Crossfader => (DeckParameter::CROSSFADER, DeckParameter::VOLUME),
            _ => return,
        };
        let entering = !self.output_factors[index].separate();
        self.start_output_glide(index);
        if entering {
            let current = match self.output_factors[other] {
                OutputFactor::Combined(gain) => gain,
                _ => output_target(self.mix, &self.output_factors),
            };
            self.snap_output(current);
        }
    }

    fn advance_combined(&mut self, frames: usize) {
        for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
            let OutputFactor::Combined(current) = &mut self.output_factors[index] else {
                continue;
            };
            let target = manual_amplitude(self.mix, index);
            if *current == target {
                continue;
            }
            let mut glide = self.output;
            glide.set_value(*current);
            glide.reset_to_target();
            glide.set_value(target);
            for _ in 0..frames {
                *current = glide.next_smoothed();
                if glide.settle() {
                    *current = target;
                    break;
                }
            }
        }
    }

    fn start_output_glide(&mut self, index: usize) {
        let mut glide = self.output;
        glide.set_value(output_amplitude(self.mix, index));
        glide.reset_to_target();
        self.output_factors[index] = OutputFactor::Takeover(glide);
    }

    fn snap_output(&mut self, value: f32) {
        self.output.set_value(value);
        self.output.reset_to_target();
        self.output_current = value;
    }

    pub(crate) fn set_mix(&mut self, change: DeckMixSettingsChange) {
        let index = match change {
            DeckMixSettingsChange::Volume(_) => Some(DeckParameter::VOLUME),
            DeckMixSettingsChange::Crossfader(_) => Some(DeckParameter::CROSSFADER),
            _ => None,
        };
        if let Some(index) = index {
            match self.output_factors[index] {
                OutputFactor::Program(_) => self.release_output(index),
                OutputFactor::Fixed => self.start_output_glide(index),
                OutputFactor::Combined(_) | OutputFactor::Takeover(_) => {}
            }
        }
        self.mix.apply_change(change);
        if let Some(index) = index
            && let OutputFactor::Takeover(glide) = &mut self.output_factors[index]
        {
            glide.set_value(output_amplitude(self.mix, index));
        }
        match change {
            DeckMixSettingsChange::Trim(value) => self.trim.set_value(f32::from(value)),
            DeckMixSettingsChange::Filter(value) => self.set_filter_knob(value),
            _ => {}
        }
        self.output
            .set_value(output_target(self.mix, &self.output_factors));
    }

    pub(crate) fn take_priming(&mut self) -> bool {
        let priming = std::mem::take(&mut self.priming);
        if priming {
            self.idle();
        }
        priming
    }

    pub(crate) fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        retune(&mut self.trim, sample_rate);
        retune(&mut self.output, sample_rate);
        for factor in &mut self.output_factors {
            let OutputFactor::Takeover(glide) = factor else {
                continue;
            };
            retune(glide, sample_rate);
        }
        for unit in &mut self.units {
            unit.update_sample_rate(sample_rate);
        }
        self.eq.update_sample_rate(sample_rate);
        self.filter.update_sample_rate(sample_rate);
    }

    delegate::delegate! {
        to self.eq {
            #[call(target_gain)]
            pub(crate) fn eq_target_gain(&self, band: usize) -> Option<GainDb>;
            #[call(killed)]
            pub(crate) fn eq_killed(&self, band: usize) -> Option<bool>;
            #[call(band_count)]
            pub(crate) fn eq_bands(&self) -> usize;
            #[call(set_gain)]
            pub(crate) fn set_eq_gain(&mut self, band: usize, gain: GainDb);
            #[call(set_kill)]
            pub(crate) fn set_eq_kill(&mut self, band: usize, on: bool);
            #[call(reset_gains)]
            pub(crate) fn reset_eq(&mut self);
            #[call(accepts_gain_program)]
            pub(crate) fn accepts_eq_program(&self, band: usize) -> bool;
            #[call(take_layout)]
            pub(crate) fn take_eq_layout(&mut self, layout: Box<EqLayout>) -> Option<Box<EqLayout>>;
        }
        to self.filter {
            #[call(configure)]
            pub(crate) fn set_filter_knob(&mut self, knob: FilterKnob);
            #[call(knob)]
            pub(crate) fn filter_knob(&self) -> f64;
        }
    }
}

fn manual_amplitude(mix: DeckMixSettings, index: usize) -> f32 {
    if mix.muted() {
        0.0
    } else {
        output_amplitude(mix, index)
    }
}

fn output_amplitude(mix: DeckMixSettings, index: usize) -> f32 {
    if index == DeckParameter::VOLUME {
        let volume = f32::from(mix.volume());
        volume * volume
    } else {
        f32::from(mix.crossfader())
    }
}

fn output_target(mix: DeckMixSettings, factors: &[OutputFactor; DeckParameter::CHANNELS]) -> f32 {
    let mut remainder = mix;
    if factors[DeckParameter::VOLUME].separate() {
        remainder.apply_change(DeckMixSettingsChange::Volume(FaderValue::DEFAULT));
    }
    if factors[DeckParameter::CROSSFADER].separate() {
        remainder.apply_change(DeckMixSettingsChange::Crossfader(CrossfaderGain::DEFAULT));
    }
    remainder.output_gain()
}

fn apply_gain(state: Option<SmoothedParam>, left: &mut [f32], right: &mut [f32], gains: &[f32]) {
    if state.is_some_and(|gain| gain.has_settled_at(1.0)) {
        return;
    }
    let frames = left.len().min(right.len()).min(gains.len());
    if let Some(gain) = state.filter(SmoothedParam::has_settled) {
        kithara_dsp::scale_in_place(&mut left[..frames], gain.target_value());
        kithara_dsp::scale_in_place(&mut right[..frames], gain.target_value());
    } else {
        kithara_dsp::multiply_in_place(left, gains);
        kithara_dsp::multiply_in_place(right, gains);
    }
}

fn smoothed(value: f32, sample_rate: NonZeroU32) -> SmoothedParam {
    SmoothedParam::new(value, GAIN_SPAN, SmootherConfig::default(), sample_rate)
}

/// Retune `param` to `sample_rate`.
/// The smoother scales its target by the coefficient of the original rate.
/// Re-applying it at the new rate keeps active ramps on target until they settle.
fn retune(param: &mut SmoothedParam, sample_rate: NonZeroU32) {
    param.update_sample_rate(sample_rate);
    param.set_value(param.target_value());
}

fn write_takeover(control: &mut SmoothedParam, output: &mut [f32]) {
    for value in output {
        *value = if control.has_settled() {
            control.target_value()
        } else {
            let sample = control.next_smoothed();
            control.settle();
            sample
        };
    }
}

fn native_values(
    control: &mut SmoothedParam,
    explicit: Option<&[f64]>,
    output: &mut [f32],
    buffer_required: bool,
) -> Option<f32> {
    if let Some(values) = explicit {
        kithara_dsp::narrow_f64(values, output);
        if let Some(value) = values.last() {
            control.set_value(value.as_());
            control.reset_to_target();
        }
    } else if buffer_required || control.is_smoothing() {
        control.process_into_buffer(output);
    } else {
        return (!output.is_empty()).then_some(control.target_value());
    }
    output.last().copied()
}

#[cfg(test)]
mod tests {
    use kithara_dsp::param::DEFAULT_SMOOTH_SECONDS;
    use kithara_effects::{DeckEffect, FxParamChange, FxParamDescriptor};
    use kithara_platform::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use kithara_signal::SessionFrame;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        bridge::{
            CrossfaderGain, DeckFxChange, DeckMixSettings, DeckProtocol, ParameterCurve,
            ParameterKnot, RouteKnob, Trim,
        },
        consts::FADE_CHUNK,
        rt::DeckMixerConfig,
        test_pools::pools,
    };

    fn apply_gain(gain: &mut SmoothedParam, left: &mut [f32], right: &mut [f32]) {
        let frames = left.len().min(right.len());
        let mut values = vec![0.0; frames];
        let state = *gain;
        let _ = native_values(gain, None, &mut values, false);
        super::apply_gain(Some(state), left, right, &values);
    }

    #[kithara::test]
    fn gain_matches_scalar_pcm_and_terminal_state() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        for (target, settled) in [
            (1.0, false),
            (0.0, false),
            (0.5, false),
            (0.999_99, false),
            (0.5, true),
            (0.0, true),
        ] {
            for length in [0, 1, 255, 256, 257, 513] {
                for (left_extra, right_extra) in [(0, 0), (3, 0), (0, 3)] {
                    let mut gain = smoothed(1.0, rate);
                    gain.set_value(target);
                    if settled {
                        gain.reset_to_target();
                        assert!(gain.has_settled());
                    }
                    let mut expected_gain = gain;
                    if target == 0.999_99 && length > FADE_CHUNK {
                        let mut premature = expected_gain;
                        premature.process_into_buffer(&mut [0.0; FADE_CHUNK]);
                        assert!(
                            premature.has_settled(),
                            "the first scratch chunk could settle early"
                        );
                    }
                    let mut left: Vec<_> = [0.25, -0.75, 0.0, -0.0]
                        .into_iter()
                        .cycle()
                        .take(length + left_extra)
                        .collect();
                    let mut right = vec![-0.5; length + right_extra];
                    let (mut expected_left, mut expected_right) = (left.clone(), right.clone());
                    let moving = !expected_gain.has_settled();
                    for (l, r) in expected_left.iter_mut().zip(&mut expected_right) {
                        let gain = if moving {
                            expected_gain.next_smoothed()
                        } else {
                            target
                        };
                        *l *= gain;
                        *r *= gain;
                    }
                    if moving {
                        expected_gain.settle();
                    }
                    apply_gain(&mut gain, &mut left, &mut right);
                    assert_eq!(
                        left.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                        expected_left
                            .iter()
                            .map(|x| x.to_bits())
                            .collect::<Vec<_>>()
                    );
                    assert_eq!(
                        right.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                        expected_right
                            .iter()
                            .map(|x| x.to_bits())
                            .collect::<Vec<_>>()
                    );
                    assert_eq!(gain, expected_gain, "target {target}, length {length}");
                }
            }
        }
    }

    struct Tuned(Arc<Mutex<Vec<u32>>>, f32);

    impl DeckEffect for Tuned {
        fn parameters(&self) -> &[FxParamDescriptor] {
            &[]
        }

        fn process(&mut self, _: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            for wet in wet {
                wet.fill(self.1);
            }
        }

        fn reset(&mut self) {}

        fn set(&mut self, _: FxParamChange) {}

        fn tail_exhausted(&self) -> bool {
            true
        }

        fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
            self.0.lock().push(sample_rate.get());
        }
    }

    struct Heard(Arc<Mutex<Vec<f32>>>, f32);

    impl DeckEffect for Heard {
        fn parameters(&self) -> &[FxParamDescriptor] {
            &[]
        }

        fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            if let Some(first) = input[0].first() {
                self.0.lock().push(*first);
            }
            for wet in wet {
                wet.fill(self.1);
            }
        }

        fn reset(&mut self) {}

        fn set(&mut self, _: FxParamChange) {}

        fn tail_exhausted(&self) -> bool {
            true
        }

        fn update_sample_rate(&mut self, _: NonZeroU32) {}
    }

    fn chain(trim: Trim) -> RenderPass {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let mix = DeckMixSettings::builder().trim(trim).build();
        RenderPass::new(
            &pools(),
            StreamShape::new(NonZeroU32::new(16).expect("block"), rate),
            DeckMixerConfig::builder().eq_bands(0).mix(mix).build(),
        )
        .expect("deck chain")
    }

    #[kithara::test]
    fn a_trim_above_unity_scales_the_summed_slot_output() {
        let amplitude = f32::from(Trim::at_db(6.0).expect("+6 dB"));
        let mut render = chain(Trim::at_db(6.0).expect("+6 dB"));
        let mut left = [0.25_f32; 16];
        let mut right = [0.5_f32; 16];

        render.run(&mut left, &mut right, None).expect("a block");

        assert_eq!(left, [0.25 * amplitude; 16], "left");
        assert_eq!(right, [0.5 * amplitude; 16], "right");
    }

    #[kithara::test]
    fn a_trim_above_unity_reaches_the_effects_behind_the_equaliser() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let amplitude = f32::from(Trim::at_db(6.0).expect("+6 dB"));
        let heard = |trim: Trim| {
            let mix = DeckMixSettings::builder().trim(trim).build();
            let mut render = RenderPass::new(
                &pools(),
                StreamShape::new(NonZeroU32::new(16).expect("block"), rate),
                DeckMixerConfig::builder().eq_bands(1).mix(mix).build(),
            )
            .expect("deck chain");
            let samples = Arc::new(Mutex::new(Vec::new()));
            render.hold_fx(vec![Box::new(Heard(Arc::clone(&samples), 0.0))], rate);
            render.change_fx(&DeckFxChange::Route {
                unit: 0,
                value: RouteKnob::MAX,
            });

            let mut left = [0.25_f32; 16];
            let mut right = [0.5_f32; 16];
            for _ in 0..=240_usize.div_ceil(16) {
                render.run(&mut left, &mut right, None).expect("a block");
                left = [0.25_f32; 16];
                right = [0.5_f32; 16];
            }

            let heard = samples.lock();
            heard.last().copied().expect("the effect heard its deck")
        };

        let unity = heard(Trim::DEFAULT);
        let louder = heard(Trim::at_db(6.0).expect("+6 dB"));
        assert!(
            (louder / unity - amplitude).abs() < 1e-4,
            "+6 dB scales what the effect hears by {amplitude}: {unity} -> {louder}"
        );
    }

    #[kithara::test]
    fn a_neutral_chain_leaves_the_slot_sum_bit_identical() {
        let mut render = chain(Trim::DEFAULT);
        let mut left = [0.25_f32; 16];
        let mut right = [0.5_f32; 16];

        render.run(&mut left, &mut right, None).expect("a block");

        assert_eq!(left, [0.25_f32; 16], "left");
        assert_eq!(right, [0.5_f32; 16], "right");
    }

    #[kithara::test]
    fn a_held_effect_runs_at_the_deck_sample_rate() {
        let rate = |hz| NonZeroU32::new(hz).expect("rate");
        let mut render = RenderPass::new(
            &pools(),
            StreamShape::new(rate(512), rate(48_000)),
            DeckMixerConfig::builder().build(),
        )
        .expect("deck chain");
        let tuned = Arc::new(Mutex::new(Vec::new()));
        render.hold_fx(vec![Box::new(Tuned(Arc::clone(&tuned), 0.0))], rate(48_000));
        render.update_sample_rate(rate(96_000));
        assert_eq!(*tuned.lock(), [48_000, 96_000]);
    }

    #[kithara::test]
    fn eq_program_pcm_keeps_fx_after_eq_and_fader_after_fx() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let mix = DeckMixSettings::builder()
            .crossfader(CrossfaderGain::checked(0.5).expect("half output"))
            .build();
        let mut render = RenderPass::new(
            &pools(),
            StreamShape::new(NonZeroU32::new(4).expect("four frames"), rate),
            DeckMixerConfig::builder().eq_bands(1).mix(mix).build(),
        )
        .expect("one-band deck");
        render.hold_fx(
            vec![Box::new(Tuned(Arc::new(Mutex::new(Vec::new())), 0.25))],
            rate,
        );
        render.change_fx(&DeckFxChange::Route {
            unit: 0,
            value: RouteKnob::MAX,
        });
        for _ in 0..240_usize.div_ceil(4) {
            render
                .run(&mut [0.0; 4], &mut [0.0; 4], None)
                .expect("the route opens over 5 ms");
        }
        let start = SessionFrame::new(32);
        let program = ParameterCurve::new(vec![
            ParameterKnot::new(start, 6.0, kithara_dsp::curve::CurveShape::HOLD)
                .expect("held gain"),
        ])
        .expect("gain programme");
        let (mut sender, _) = kithara_command::scoped_channel::<DeckProtocol, DeckProtocol>(
            kithara_command::ScopedConfig::builder()
                .scope(kithara_command::ChannelConfig::builder().targets(1).build())
                .build(),
        );
        let scope = sender.open(1).expect("scope");
        let mut programs = DeckPrograms::new(scope, 1, std::iter::empty(), 4);
        programs.write_curve(DeckParameter::eq_index(0), &program, start, 4);
        let (mut left, mut right) = ([0.125; 4], [-0.5; 4]);
        render
            .run(&mut left, &mut right, Some(&programs))
            .expect("valid gain rows");
        assert_eq!(left.map(f32::to_bits), [0.125_f32.to_bits(); 4]);
        assert_eq!(right.map(f32::to_bits), [0.125_f32.to_bits(); 4]);
        assert_eq!(render.eq_bands(), 1);
        assert_eq!(render.eq_target_gain(0), Some(GainDb::MAX));
    }

    #[kithara::test]
    fn manual_output_keeps_the_main_combined_amplitude_ramp() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let mut render = RenderPass::new(
            &pools(),
            StreamShape::new(NonZeroU32::new(16).expect("block"), rate),
            DeckMixerConfig::builder().eq_bands(0).build(),
        )
        .expect("chain");
        let volume = FaderValue::checked(0.5).expect("volume");
        let crossfader = CrossfaderGain::checked(0.5).expect("crossfader");
        let mix = DeckMixSettings::builder()
            .volume(volume)
            .crossfader(crossfader)
            .build();
        let mut reference = smoothed(1.0, rate);
        reference.set_value(mix.output_gain());
        let expected: [f32; 16] = std::array::from_fn(|_| 0.5 * reference.next_smoothed());
        render.set_mix(DeckMixSettingsChange::Volume(volume));
        render.set_mix(DeckMixSettingsChange::Crossfader(crossfader));
        let (mut left, mut right) = ([0.5; 16], [0.5; 16]);
        render.run(&mut left, &mut right, None).expect("manual PCM");
        assert_eq!(left.map(f32::to_bits), expected.map(f32::to_bits));
        assert_eq!(right.map(f32::to_bits), expected.map(f32::to_bits));
    }

    #[kithara::test]
    fn quiet_eq_program_keeps_each_gain_application_without_advancing_filter_history() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let config = DeckMixerConfig::builder().eq_bands(2).build();
        let shape = StreamShape::new(NonZeroU32::new(3).expect("three frames"), rate);
        let mut actual = RenderPass::new(&pools(), shape, config).expect("actual chain");
        let mut reference = RenderPass::new(&pools(), shape, config).expect("reference chain");
        for render in [&mut actual, &mut reference] {
            render.set_eq_gain(1, GainDb::from(-6.0));
        }
        let (mut sender, _inbox) = kithara_command::scoped_channel::<DeckProtocol, DeckProtocol>(
            kithara_command::ScopedConfig::builder()
                .scope(kithara_command::ChannelConfig::builder().targets(1).build())
                .build(),
        );
        let scope = sender.open(1).expect("scope");
        let start = SessionFrame::new(0);
        let curve = ParameterCurve::new(
            [0.0, -6.0, 0.0]
                .into_iter()
                .enumerate()
                .map(|(frame, value)| {
                    ParameterKnot::new(
                        SessionFrame::new(i64::try_from(frame).expect("frame")),
                        value,
                        kithara_dsp::curve::CurveShape::HOLD,
                    )
                    .expect("gain knot")
                })
                .collect(),
        )
        .expect("prepared gain program");
        let mut programs = DeckPrograms::new(scope, 2, std::iter::empty(), 3);
        programs.write_curve(DeckParameter::eq_index(0), &curve, start, 3);
        actual.advance(3, &programs).expect("quiet gain rows");
        actual.idle();
        for value in [0.0, -6.0, 0.0] {
            reference
                .eq
                .advance_gains(&[[value]], 1)
                .expect("one explicit gain frame");
        }
        reference.idle();
        let (mut actual_left, mut actual_right) = ([0.5; 3], [-0.25; 3]);
        let (mut reference_left, mut reference_right) = (actual_left, actual_right);
        actual
            .run(&mut actual_left, &mut actual_right, None)
            .expect("actual PCM");
        reference
            .run(&mut reference_left, &mut reference_right, None)
            .expect("reference PCM");
        assert_eq!(
            actual_left.map(f32::to_bits),
            reference_left.map(f32::to_bits)
        );
        assert_eq!(
            actual_right.map(f32::to_bits),
            reference_right.map(f32::to_bits)
        );
    }

    #[kithara::test]
    fn eq_sample_rate_retune_matches_a_fresh_low_rate_render() {
        let rate = |hz| NonZeroU32::new(hz).expect("rate");
        let shape = |sample_rate| StreamShape::new(rate(4), sample_rate);
        let config = || DeckMixerConfig::builder().eq_bands(3).build();
        let mut actual =
            RenderPass::new(&pools(), shape(rate(48_000)), config()).expect("initial render chain");
        let (mut left, mut right) = ([0.25; 4], [-0.5; 4]);
        actual.run(&mut left, &mut right, None).expect("warm PCM");
        actual.update_sample_rate(rate(2_000));
        actual.set_eq_gain(1, GainDb::checked(-6.0).expect("middle gain"));
        actual.set_eq_gain(2, GainDb::MAX);

        let mut fresh =
            RenderPass::new(&pools(), shape(rate(2_000)), config()).expect("low-rate render chain");
        fresh.idle();
        fresh.set_eq_gain(1, GainDb::checked(-6.0).expect("middle gain"));
        fresh.set_eq_gain(2, GainDb::MAX);
        let (mut actual_left, mut actual_right) = ([0.25, -0.5, 0.75, -1.0], [0.5; 4]);
        let (mut fresh_left, mut fresh_right) = (actual_left, actual_right);
        actual
            .run(&mut actual_left, &mut actual_right, None)
            .expect("retuned PCM");
        fresh
            .run(&mut fresh_left, &mut fresh_right, None)
            .expect("fresh PCM");
        assert_eq!(actual_left.map(f32::to_bits), fresh_left.map(f32::to_bits));
        assert_eq!(
            actual_right.map(f32::to_bits),
            fresh_right.map(f32::to_bits)
        );
        assert_ne!(actual_left, [0.25, -0.5, 0.75, -1.0]);
    }

    #[kithara::test]
    fn a_ramp_caught_by_a_sample_rate_change_settles_on_its_target() {
        const BLOCK: usize = 512;
        const INPUT: f32 = 0.5;
        let rate = |hz| NonZeroU32::new(hz).expect("rate");
        let levels = |level| {
            [
                DeckMixSettingsChange::Trim(Trim::checked(level).expect("a trim")),
                DeckMixSettingsChange::Crossfader(
                    CrossfaderGain::checked(level).expect("a crossfader share"),
                ),
            ]
        };
        let route = |value| DeckFxChange::Route {
            unit: 0,
            value: RouteKnob::checked(value).expect("a route"),
        };
        let block = |render: &mut RenderPass| {
            let (mut left, mut right) = ([INPUT; BLOCK], [INPUT; BLOCK]);
            render
                .run(&mut left, &mut right, None)
                .expect("manual gain rows");
            [left, right]
        };
        for (from, to, [level_from, level_to], [mix_from, mix_to]) in [
            (48_000, 44_100, [0.5, 1.0], [0.0, 0.5]),
            (44_100, 48_000, [1.0, 0.5], [1.0, 0.5]),
        ] {
            let mut render = RenderPass::new(
                &pools(),
                StreamShape::new(
                    rate(u32::try_from(BLOCK).expect("a block fits u32")),
                    rate(from),
                ),
                DeckMixerConfig::builder().eq_bands(0).build(),
            )
            .expect("deck chain");
            render.hold_fx(
                vec![Box::new(Tuned(Arc::new(Mutex::new(Vec::new())), 0.0))],
                rate(from),
            );
            render.change_fx(&route(mix_from));
            for change in levels(level_from) {
                render.set_mix(change);
            }
            render.idle();
            for change in levels(level_to) {
                render.set_mix(change);
            }
            render.change_fx(&route(mix_to));
            block(&mut render);
            render.update_sample_rate(rate(to));
            let ramp = Duration::from_secs_f32(DEFAULT_SMOOTH_SECONDS).as_nanos() * u128::from(to);
            let ramp = usize::try_from(ramp.div_ceil(1_000_000_000)).expect("a ramp fits usize");
            for _ in 0..ramp.div_ceil(BLOCK) {
                block(&mut render);
            }
            let settled = INPUT * level_to * (1.0 - mix_to) * level_to;
            assert!(
                block(&mut render)
                    .iter()
                    .flatten()
                    .all(|&sample| sample == settled),
                "{from} Hz to {to} Hz: the chain sounds {settled} once settled"
            );
            assert!(
                !render.has_tail() && !render.route_transition(None, BLOCK),
                "{from} Hz to {to} Hz: a settled unit with its tail spent no longer rings"
            );
        }
    }
}
