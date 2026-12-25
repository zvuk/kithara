use std::num::NonZeroU32;

use kithara_config::Config;
use kithara_dsp::curve::CurveShape;
use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;
use num_traits::AsPrimitive;

/// Per-voice attack, decay, sustain, and release amplitude envelope settings.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(fields(value, get(copy)))]
#[non_exhaustive]
pub struct Adsr {
    #[config(builder(default = CurveShape::LINEAR))]
    attack_curve: CurveShape,
    #[config(builder(default = CurveShape::LINEAR))]
    decay_curve: CurveShape,
    #[config(builder(default = CurveShape::LINEAR))]
    release_curve: CurveShape,
    #[config(builder(default))]
    attack: Duration,
    #[config(builder(default))]
    decay: Duration,
    #[config(builder(default))]
    release: Duration,
    #[config(builder(default = 1.0))]
    sustain: f32,
}

impl Default for Adsr {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl Adsr {
    pub(crate) fn is_valid(&self) -> bool {
        (0.0..=1.0).contains(&self.sustain)
            && [self.attack, self.decay, self.release]
                .into_iter()
                .all(|d| AudioSpec::mono(NonZeroU32::MAX).frame_at(d).is_ok())
    }
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Attack(u64, u64),
    Decay(u64, u64),
    Sustain,
    Release(u64, u64, f64),
    Done,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct EnvelopeState {
    spec: Adsr,
    stage: Stage,
    level: f64,
}

impl EnvelopeState {
    pub(crate) fn start(spec: Adsr, rate: NonZeroU32) -> Self {
        let a = duration_frames(spec.attack, rate);
        let d = duration_frames(spec.decay, rate);
        let (stage, level) = if a > 0 {
            (Stage::Attack(0, a), 0.0)
        } else if d > 0 {
            (Stage::Decay(0, d), 1.0)
        } else {
            (Stage::Sustain, f64::from(spec.sustain))
        };
        Self { spec, stage, level }
    }

    pub(crate) fn update(&mut self, spec: Adsr) {
        self.spec = spec;
        if matches!(self.stage, Stage::Sustain) {
            self.level = f64::from(spec.sustain);
        }
    }

    pub(crate) fn release(&mut self, rate: NonZeroU32) {
        if matches!(self.stage, Stage::Done | Stage::Release(..)) {
            return;
        }
        let len = duration_frames(self.spec.release, rate);
        self.stage = if len == 0 || self.level <= 0.0 {
            self.level = 0.0;
            Stage::Done
        } else {
            Stage::Release(0, len, self.level)
        };
    }

    pub(crate) const fn is_done(&self) -> bool {
        matches!(self.stage, Stage::Done)
    }

    pub(crate) fn next_gain(&mut self, rate: NonZeroU32) -> Option<f32> {
        let sustain = f64::from(self.spec.sustain);
        let (curve, step, len, ends) = match self.stage {
            Stage::Attack(s, l) => (self.spec.attack_curve, s, l, [0.0, 1.0]),
            Stage::Decay(s, l) => (self.spec.decay_curve, s, l, [1.0, sustain]),
            Stage::Release(s, l, f) => (self.spec.release_curve, s, l, [f, 0.0]),
            Stage::Sustain => {
                self.level = f64::from(self.spec.sustain);
                return Some(self.spec.sustain);
            }
            Stage::Done => return None,
        };
        self.level = eval_curve(curve, step, len, ends);
        let last = step + 1 == len;
        self.stage = match self.stage {
            Stage::Attack(..) if last => match duration_frames(self.spec.decay, rate) {
                0 => Stage::Sustain,
                frames => Stage::Decay(0, frames),
            },
            Stage::Attack(..) => Stage::Attack(step + 1, len),
            Stage::Decay(..) if last => Stage::Sustain,
            Stage::Decay(..) => Stage::Decay(step + 1, len),
            Stage::Release(..) if last => Stage::Done,
            Stage::Release(_, _, f) => Stage::Release(step + 1, len, f),
            stage => stage,
        };
        Some(self.level.as_())
    }
}

fn duration_frames(duration: Duration, rate: NonZeroU32) -> u64 {
    AudioSpec::mono(rate)
        .frame_at(duration)
        .expect("invariant: admitted duration fits at every output rate")
}

fn eval_curve(curve: CurveShape, step: u64, len: u64, endpoints: [f64; 2]) -> f64 {
    let step_f: f64 = step.saturating_add(1).as_();
    let len_f: f64 = len.max(1).as_();
    let mut pos = [(step_f / len_f).clamp(0.0, 1.0)];
    curve.process(&mut pos, endpoints);
    pos[0]
}
