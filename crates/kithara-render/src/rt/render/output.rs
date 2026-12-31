use kithara_command::Seq;
use kithara_config::LiveConfig;
use kithara_dsp::param::SmoothedParam;
use kithara_signal::FaderValue;

use super::RenderPass;
use crate::{
    bridge::{CrossfaderGain, DeckMixSettings, DeckMixSettingsChange, DeckParameter},
    rt::command::DeckPrograms,
};

#[derive(Clone, Copy)]
pub(super) enum OutputFactor {
    Combined {
        gain: f32,
        /// The unmuted amplitude, or none while the fader itself moves.
        stable: Option<f32>,
    },
    Program(Seq),
    Takeover {
        glide: SmoothedParam,
        applied: f32,
    },
    /// Keep a settled manual factor outside a moving output ramp.
    Fixed,
}

impl OutputFactor {
    pub(super) fn combined(level: f32, mute_gain: f32) -> Self {
        Self::Combined {
            gain: mute_gain * level,
            stable: Some(level),
        }
    }

    pub(super) fn separate(&self) -> bool {
        !matches!(self, Self::Combined { .. })
    }

    pub(super) fn manual_factor(&self) -> bool {
        matches!(self, Self::Takeover { .. } | Self::Fixed)
    }
}

impl RenderPass {
    pub(super) fn prepare_output(&mut self, programs: Option<&DeckPrograms>) {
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
            self.reset_combined();
            self.snap_output(target);
        } else {
            self.output.set_value(target);
        }
    }

    pub(super) fn release_output(&mut self, index: usize) {
        let level = output_amplitude(self.mix, index);
        self.output_factors[index] = OutputFactor::combined(level, self.mute_gain);
        self.snap_output(self.output_current * level);
    }

    pub(super) fn finish_takeovers(&mut self) {
        for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
            let factor = &mut self.output_factors[index];
            if let OutputFactor::Takeover { glide, applied } = factor
                && glide.has_settled_at(*applied)
            {
                *factor = OutputFactor::Fixed;
            }
            if matches!(factor, OutputFactor::Fixed) && self.output.has_settled() {
                self.release_output(index);
            }
        }
    }

    fn reset_combined(&mut self) {
        self.mute_gain = mute_amplitude(self.mix);
        for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
            let factor = &mut self.output_factors[index];
            if factor.separate() {
                continue;
            }
            *factor = OutputFactor::combined(output_amplitude(self.mix, index), self.mute_gain);
        }
    }

    pub(super) fn advance_combined(&mut self, frames: usize) {
        let mute_target = mute_amplitude(self.mix);
        let mute_settled = self.mute_gain != mute_target && self.output.has_settled();
        let advance = |current: &mut f32, target: f32| {
            if *current == target {
                return;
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
        };
        if mute_settled {
            self.mute_gain = mute_target;
        } else {
            advance(&mut self.mute_gain, mute_target);
        }
        for index in [DeckParameter::VOLUME, DeckParameter::CROSSFADER] {
            let OutputFactor::Combined { gain, stable } = &mut self.output_factors[index] else {
                continue;
            };
            let level = output_amplitude(self.mix, index);
            let target = if self.mix.muted() { 0.0 } else { level };
            let unchanged = *stable == Some(level);
            if mute_settled && (self.mix.muted() || unchanged) {
                *gain = target;
            } else {
                advance(gain, target);
            }
            if !unchanged {
                *stable = (*gain == target).then_some(level);
            }
        }
    }

    pub(super) fn start_output_glide(&mut self, index: usize) {
        let mut glide = self.output;
        glide.set_value(output_amplitude(self.mix, index));
        glide.reset_to_target();
        self.output_factors[index] = OutputFactor::Takeover {
            applied: glide.target_value(),
            glide,
        };
    }

    pub(super) fn output_value(&self, index: usize) -> f32 {
        let amplitude = match self.output_factors[index] {
            OutputFactor::Takeover { applied, .. } => applied,
            OutputFactor::Combined { gain, stable: None } if self.mute_gain == 1.0 => gain,
            _ if index == DeckParameter::VOLUME => return f32::from(self.mix.volume()),
            _ => return f32::from(self.mix.crossfader()),
        };
        if index == DeckParameter::VOLUME {
            amplitude.sqrt()
        } else {
            amplitude
        }
    }

    pub(super) fn snap_output(&mut self, value: f32) {
        self.output.set_value(value);
        self.output.reset_to_target();
        self.output_current = value;
    }
}

pub(super) fn mute_amplitude(mix: DeckMixSettings) -> f32 {
    if mix.muted() { 0.0 } else { 1.0 }
}

pub(super) fn output_amplitude(mix: DeckMixSettings, index: usize) -> f32 {
    if index == DeckParameter::VOLUME {
        let volume = f32::from(mix.volume());
        volume * volume
    } else {
        f32::from(mix.crossfader())
    }
}

pub(super) fn output_target(
    mix: DeckMixSettings,
    factors: &[OutputFactor; DeckParameter::CHANNELS],
) -> f32 {
    let mut remainder = mix;
    if factors[DeckParameter::VOLUME].separate() {
        remainder.apply_change(DeckMixSettingsChange::Volume(FaderValue::DEFAULT));
    }
    if factors[DeckParameter::CROSSFADER].separate() {
        remainder.apply_change(DeckMixSettingsChange::Crossfader(CrossfaderGain::DEFAULT));
    }
    remainder.output_gain()
}
