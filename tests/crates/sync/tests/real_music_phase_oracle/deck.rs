use std::f32::consts::TAU;

use kithara_integration_tests::cochlea::phase::{
    Attack, Deck, Percussion, PhaseReport, measure_phase, measure_with_twin,
};
use num_traits::AsPrimitive;

pub(super) struct ControlDeck {
    pub(super) profile: Percussion,
    pub(super) attacks: Vec<Attack>,
    pub(super) beats: Vec<i64>,
    pub(super) pcm: Vec<[f32; 2]>,
    pub(super) rate: u32,
}

impl ControlDeck {
    pub(super) fn new(rate: u32, profile: Percussion, beat_count: usize) -> Self {
        let period = i64::from(rate) / 2;
        let beats: Vec<i64> = (0..=beat_count)
            .map(|beat| i64::try_from(beat).expect("beat index fits i64") * period)
            .collect();
        let attacks = beats[..beat_count]
            .iter()
            .skip(1)
            .step_by(2)
            .map(|&host| Attack {
                source: u64::try_from(host).expect("host beat is nonnegative"),
                consumed: Some(host),
                host,
            })
            .collect();
        let total_frames = beat_count * usize::try_from(period).expect("beat period fits usize");
        Self {
            profile,
            attacks,
            beats,
            pcm: vec![[0.0; 2]; total_frames],
            rate,
        }
    }

    pub(super) fn check(&self, other: &Self) -> PhaseReport {
        measure_phase(
            self.rate,
            0..i64::try_from(self.pcm.len()).expect("PCM length fits i64"),
            &self.beats,
            &[self, other].map(|deck| Deck {
                profile: deck.profile,
                pcm: &deck.pcm,
                attacks: &deck.attacks,
            }),
        )
    }

    pub(super) fn check_with_twin(&self, other: &Self) -> [PhaseReport; 2] {
        measure_with_twin(
            self.rate,
            0..i64::try_from(self.pcm.len()).expect("PCM length fits i64"),
            &self.beats,
            [self, other].map(|deck| Deck {
                profile: deck.profile,
                pcm: &deck.pcm,
                attacks: &deck.attacks,
            }),
        )
    }

    pub(super) fn hats(&mut self) {
        let half_beat = usize::try_from(self.rate).expect("sample rate fits usize") / 4;
        let starts: Vec<usize> = self.beats[..self.beats.len().saturating_sub(1)]
            .iter()
            .map(|&beat| usize::try_from(beat).expect("beat frame is nonnegative") + half_beat)
            .collect();
        for start in starts {
            self.strike(start, 16_000.0, 0.9);
        }
    }

    pub(super) fn percussion(&mut self, at: usize) {
        match self.profile {
            Percussion::Kick => self.strike(at, 75.0, 0.3),
            Percussion::Backbeat => {
                for frequency in [780.0, 1510.0, 2190.0, 3010.0] {
                    self.strike(at, frequency, 0.12);
                }
            }
        }
    }

    pub(super) fn render(&mut self, delay: usize) {
        let positions: Vec<usize> = self
            .attacks
            .iter()
            .filter_map(|attack| attack.consumed)
            .map(|pos| usize::try_from(pos).expect("consumed position is nonnegative") + delay)
            .collect();
        for at in positions {
            self.percussion(at);
        }
    }

    fn strike(&mut self, start: usize, frequency: f32, gain: f32) {
        let rate_frames = usize::try_from(self.rate).expect("sample rate fits usize");
        let width = rate_frames / 25;
        let rate: f32 = self.rate.as_();
        for (offset, frame) in self.pcm.iter_mut().skip(start).take(width).enumerate() {
            let offset_f32: f32 = offset.as_();
            let time = offset_f32 / rate;
            let sample = gain * (time * frequency * TAU).cos() * (-90.0 * time).exp();
            for channel in frame {
                *channel += sample;
            }
        }
    }
}
