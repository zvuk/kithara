use std::num::NonZeroU32;

use kithara_dsp::param::SmoothedParam64;

use crate::consts;

/// An EQ gain that glides to its target through two equal one-poles in series.
///
/// The second pole follows the first. A glide thus starts with no slope, and
/// the output gets no corner.
pub(crate) struct Glide {
    lead: SmoothedParam64,
    gain: SmoothedParam64,
}

impl Glide {
    /// Rests at `gain`. A glide ends within a fixed share of `span`.
    pub(crate) fn new(gain: f64, span: f64, rate: NonZeroU32) -> Self {
        let pole = SmoothedParam64::new(gain, span, consts::EQ_GAIN_SMOOTHING, rate);
        Self {
            lead: pole,
            gain: pole,
        }
    }

    pub(crate) fn current_value(&self) -> f64 {
        self.gain.current_value()
    }

    pub(crate) fn has_settled(&self) -> bool {
        self.lead.has_settled() && self.gain.has_settled()
    }

    pub(crate) fn next_smoothed(&mut self) -> f64 {
        self.lead.next_smoothed();
        let arrived = self.lead.settle();
        self.gain.set_value(self.lead.current_value());
        self.gain.next_smoothed();
        if arrived {
            self.gain.settle();
        }
        self.gain.current_value()
    }

    pub(crate) fn reset_to_target(&mut self) {
        self.lead.reset_to_target();
        self.gain.set_value(self.lead.current_value());
        self.gain.reset_to_target();
    }

    pub(crate) fn set_value(&mut self, value: f64) {
        self.lead.set_value(value);
    }

    pub(crate) fn update_sample_rate(&mut self, rate: NonZeroU32) {
        self.lead.update_sample_rate(rate);
        self.gain.update_sample_rate(rate);
    }
}
