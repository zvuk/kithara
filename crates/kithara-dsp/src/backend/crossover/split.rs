use std::num::NonZeroUsize;

use super::section::Section;
use crate::{consts, filter::coefficients};

pub(crate) struct Split {
    pub(super) lowpass: [Section; 2],
    pub(super) highpass: [Section; 2],
    pub(super) allpass: Box<[Section]>,
}

impl Split {
    pub(crate) fn new(channels: NonZeroUsize, gain: f64, later: impl Iterator<Item = f64>) -> Self {
        Self {
            lowpass: std::array::from_fn(|_| Section::new(channels, gain)),
            highpass: std::array::from_fn(|_| Section::new(channels, gain)),
            allpass: later
                .map(|later_gain| Section::new(channels, later_gain))
                .collect(),
        }
    }

    pub(super) fn channel_is_finite(&self, channel: usize) -> bool {
        self.lowpass
            .iter()
            .chain(&self.highpass)
            .chain(&self.allpass)
            .all(|section| section.channel_is_finite(channel))
    }

    /// Reuse requires equal finite histories and quiet counters.
    pub(super) fn channels_match(&self, first: usize, second: usize) -> bool {
        self.lowpass
            .iter()
            .chain(&self.highpass)
            .chain(&self.allpass)
            .all(|section| section.channels_match(first, second))
    }

    /// Commits a finite result from equal input and history to its peer.
    pub(super) fn copy_channel(&mut self, source: usize, destination: usize) {
        for section in self
            .lowpass
            .iter_mut()
            .chain(&mut self.highpass)
            .chain(&mut self.allpass)
        {
            section.copy_channel(source, destination);
        }
    }

    pub(crate) fn reset(&mut self) {
        for section in self
            .lowpass
            .iter_mut()
            .chain(&mut self.highpass)
            .chain(&mut self.allpass)
        {
            section.reset();
        }
    }

    pub(crate) fn retune(&mut self, gain: f64, later: impl Iterator<Item = f64>) {
        for section in self.lowpass.iter_mut().chain(&mut self.highpass) {
            section.coefficients = coefficients(gain, consts::CROSSOVER_DAMPING);
        }
        for (section, gain) in self.allpass.iter_mut().zip(later) {
            section.coefficients = coefficients(gain, consts::CROSSOVER_DAMPING);
        }
        self.reset();
    }
}
