use std::num::NonZeroU32;

use kithara_config::Config;
use kithara_dsp::curve::CurveShape;
use kithara_platform::time::Duration;
use num_traits::AsPrimitive;

/// Per-voice attack, decay, sustain, and release amplitude envelope settings.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(fields(value, get(copy)))]
#[non_exhaustive]
pub struct Adsr {
    #[config(builder(default))]
    attack: Duration,
    #[config(builder(default = CurveShape::LINEAR))]
    attack_curve: CurveShape,
    #[config(builder(default))]
    decay: Duration,
    #[config(builder(default = CurveShape::LINEAR))]
    decay_curve: CurveShape,
    #[config(builder(default = 1.0))]
    sustain: f32,
    #[config(builder(default))]
    release: Duration,
    #[config(builder(default = CurveShape::LINEAR))]
    release_curve: CurveShape,
}

impl Default for Adsr {
    fn default() -> Self {
        Self::builder().build()
    }
}

impl Adsr {
    pub(crate) fn is_valid(&self) -> bool {
        self.sustain.is_finite() && (0.0..=1.0).contains(&self.sustain)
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
    rate_hz: u32,
}

impl EnvelopeState {
    pub(crate) fn start(spec: Adsr, rate: NonZeroU32) -> Self {
        let rate_hz = rate.get();
        let (a, d) = (
            duration_frames(spec.attack, rate_hz),
            duration_frames(spec.decay, rate_hz),
        );
        let (stage, level) = if a > 0 {
            (Stage::Attack(0, a), 0.0)
        } else if d > 0 {
            (Stage::Decay(0, d), 1.0)
        } else {
            (Stage::Sustain, f64::from(spec.sustain))
        };
        Self {
            spec,
            stage,
            level,
            rate_hz,
        }
    }

    pub(crate) fn update(&mut self, spec: Adsr) {
        self.spec = spec;
        if matches!(self.stage, Stage::Sustain) {
            self.level = f64::from(spec.sustain);
        }
    }

    pub(crate) fn release(&mut self, rate: NonZeroU32) {
        self.rate_hz = rate.get();
        if matches!(self.stage, Stage::Done | Stage::Release(..)) {
            return;
        }
        let len = duration_frames(self.spec.release, self.rate_hz);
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
        self.rate_hz = rate.get();
        let (curve, step, len, ends, next) = match self.stage {
            Stage::Attack(s, l) => {
                let d = duration_frames(self.spec.decay, self.rate_hz);
                let end = if d > 0 {
                    Stage::Decay(0, d)
                } else {
                    Stage::Sustain
                };
                let stay = Stage::Attack(s + 1, l);
                (
                    self.spec.attack_curve,
                    s,
                    l,
                    [0.0, 1.0],
                    if s + 1 >= l { end } else { stay },
                )
            }
            Stage::Decay(s, l) => {
                let next = if s + 1 >= l {
                    Stage::Sustain
                } else {
                    Stage::Decay(s + 1, l)
                };
                (
                    self.spec.decay_curve,
                    s,
                    l,
                    [1.0, f64::from(self.spec.sustain)],
                    next,
                )
            }
            Stage::Release(s, l, f) => {
                let next = if s + 1 >= l {
                    Stage::Done
                } else {
                    Stage::Release(s + 1, l, f)
                };
                (self.spec.release_curve, s, l, [f, 0.0], next)
            }
            Stage::Sustain => {
                self.level = f64::from(self.spec.sustain);
                return Some(self.spec.sustain);
            }
            Stage::Done => return None,
        };
        self.level = eval_curve(curve, step, len, ends);
        self.stage = next;
        Some(self.level.as_())
    }
}

fn duration_frames(duration: Duration, rate_hz: u32) -> u64 {
    let scaled = duration.as_secs_f64() * f64::from(rate_hz);
    if scaled <= 0.0 || !scaled.is_finite() {
        0
    } else {
        scaled.round().as_()
    }
}

fn eval_curve(curve: CurveShape, step: u64, len: u64, endpoints: [f64; 2]) -> f64 {
    let step_f: f64 = step.saturating_add(1).as_();
    let len_f: f64 = len.max(1).as_();
    let mut pos = [(step_f / len_f).clamp(0.0, 1.0)];
    curve.process(&mut pos, endpoints);
    pos[0]
}
