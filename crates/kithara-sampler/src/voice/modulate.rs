use std::f64::consts::TAU;

use num_traits::AsPrimitive;

use crate::consts;

/// Per-voice LFO waveform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LfoWave {
    #[default]
    Sine,
    Triangle,
    Saw,
    Square,
}

/// Per-voice low-frequency oscillator settings.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with)]
#[non_exhaustive]
pub struct Lfo {
    #[field(get, copy)]
    wave: LfoWave,
    #[field(get, copy)]
    rate_hz: f64,
    #[field(get, copy, with = with_phase)]
    initial_phase: f64,
}

impl Default for Lfo {
    fn default() -> Self {
        Self::new(LfoWave::Sine, 0.0)
    }
}

impl Lfo {
    #[must_use]
    pub const fn new(wave: LfoWave, rate_hz: f64) -> Self {
        Self {
            wave,
            rate_hz,
            initial_phase: 0.0,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.rate_hz.is_finite()
            && self.rate_hz >= 0.0
            && self.initial_phase.is_finite()
            && (0.0..1.0).contains(&self.initial_phase)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LfoState {
    wave: LfoWave,
    rate_hz: f64,
    anchor: f64,
    step: u64,
}

impl LfoState {
    pub(crate) const fn start(lfo: Lfo) -> Self {
        Self {
            wave: lfo.wave,
            rate_hz: lfo.rate_hz,
            anchor: lfo.initial_phase,
            step: 0,
        }
    }

    pub(crate) fn retarget(&mut self, lfo: Lfo, output_rate: f64) {
        self.anchor = self.phase_at(output_rate);
        self.wave = lfo.wave;
        self.rate_hz = lfo.rate_hz;
        self.step = 0;
    }

    pub(crate) fn next_sample(&mut self, output_rate: f64) -> f64 {
        let phase = self.phase_at(output_rate);
        self.step = self.step.saturating_add(1);
        match self.wave {
            LfoWave::Sine => (TAU * phase).sin(),
            LfoWave::Triangle => 1.0 - consts::TRIANGLE_SLOPE * (phase - consts::HALF_CYCLE).abs(),
            LfoWave::Saw => consts::SAW_SLOPE * phase - 1.0,
            LfoWave::Square if phase < consts::HALF_CYCLE => 1.0,
            LfoWave::Square => -1.0,
        }
    }

    fn phase_at(&self, output_rate: f64) -> f64 {
        if self.rate_hz == 0.0 || output_rate <= 0.0 {
            return self.anchor;
        }
        let step_f: f64 = self.step.as_();
        (self.anchor + step_f * (self.rate_hz / output_rate)).rem_euclid(1.0)
    }
}

/// Modulation signal source within one voice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModSource {
    Lfo,
    Envelope,
}

/// Voice parameter modulated by a [`ModRoute`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModTarget {
    PitchOctaves,
    Gain,
    FilterCutoffOctaves,
    FilterResonance,
}

/// One modulation routing entry connecting a [`ModSource`] to a [`ModTarget`].
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct ModRoute {
    #[field(copy)]
    source: ModSource,
    #[field(copy)]
    target: ModTarget,
    #[field(copy)]
    amount: f64,
}

impl ModRoute {
    #[must_use]
    pub const fn new(source: ModSource, target: ModTarget, amount: f64) -> Self {
        Self {
            source,
            target,
            amount,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.amount.is_finite()
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ModValues {
    pub(crate) pitch_oct: f64,
    pub(crate) gain_scale: f32,
    pub(crate) cutoff_oct: f64,
    pub(crate) q_offset: f64,
}

impl ModValues {
    pub(crate) fn evaluate(routes: &[ModRoute], lfo: f64, env: f32) -> Self {
        let (mut pitch_oct, mut gain_off, mut cutoff_oct, mut q_offset) = (0.0, 0.0, 0.0, 0.0);
        let env_f = f64::from(env);
        for route in routes {
            let sig = match route.source {
                ModSource::Lfo => lfo,
                ModSource::Envelope => env_f,
            } * route.amount;
            match route.target {
                ModTarget::PitchOctaves => pitch_oct += sig,
                ModTarget::Gain => gain_off += sig,
                ModTarget::FilterCutoffOctaves => cutoff_oct += sig,
                ModTarget::FilterResonance => q_offset += sig,
            }
        }
        Self {
            pitch_oct,
            gain_scale: (1.0 + gain_off).max(0.0).as_(),
            cutoff_oct,
            q_offset,
        }
    }
}
