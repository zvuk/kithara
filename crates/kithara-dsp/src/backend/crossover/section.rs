use std::num::NonZeroUsize;

use crate::{consts, filter::coefficients};

pub(super) struct Section {
    pub(super) state1: Box<[f64]>,
    pub(super) state2: Box<[f64]>,
    pub(super) quiet: Box<[usize]>,
    pub(super) coefficients: [f64; 3],
}

impl Section {
    pub(super) fn new(channels: NonZeroUsize, gain: f64) -> Self {
        let count = channels.get();
        Self {
            state1: std::iter::repeat_n(0.0, count).collect(),
            state2: std::iter::repeat_n(0.0, count).collect(),
            quiet: std::iter::repeat_n(0, count).collect(),
            coefficients: coefficients(gain, consts::CROSSOVER_DAMPING),
        }
    }

    pub(super) fn channel_is_finite(&self, channel: usize) -> bool {
        self.state1
            .get(channel)
            .zip(self.state2.get(channel))
            .is_some_and(|(first, second)| first.is_finite() && second.is_finite())
    }

    pub(super) fn channels_match(&self, first: usize, second: usize) -> bool {
        let same = |values: &[f64]| {
            values
                .get(first)
                .zip(values.get(second))
                .is_some_and(|(a, b)| a.is_finite() && a.to_bits() == b.to_bits())
        };
        same(&self.state1)
            && same(&self.state2)
            && self
                .quiet
                .get(first)
                .zip(self.quiet.get(second))
                .is_some_and(|(a, b)| a == b)
    }

    pub(super) fn copy_channel(&mut self, source: usize, destination: usize) {
        let values = (
            self.state1.get(source).copied(),
            self.state2.get(source).copied(),
            self.quiet.get(source).copied(),
        );
        if let (Some(first), Some(second), Some(quiet)) = values
            && let (Some(s1), Some(s2), Some(q)) = (
                self.state1.get_mut(destination),
                self.state2.get_mut(destination),
                self.quiet.get_mut(destination),
            )
        {
            *s1 = first;
            *s2 = second;
            *q = quiet;
        }
    }

    pub(super) fn reset(&mut self) {
        self.state1.fill(0.0);
        self.state2.fill(0.0);
        self.quiet.fill(0);
    }
}
