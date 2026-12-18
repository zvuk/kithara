use kithara::{
    host::{CrossfaderBus, PlayError, crossfader_gain},
    play::{CrossfadeLength, CrossfadeSettings, CrossfaderGain, Trim},
    signal::FaderValue,
};
use num_traits::cast::AsPrimitive;

/// The channel gain's travel in decibels: its knob's middle is 0 dB and its
/// ends are `-GAIN_DB` and `+GAIN_DB`.
pub const GAIN_DB: f32 = 12.0;

/// One deck's channel strip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixStrip {
    pub bus: CrossfaderBus,
    pub muted: bool,
    /// The deck's gain, in decibels, at 0 dB unless changed.
    pub gain: f32,
    /// The deck's fader, at unity unless changed.
    pub fader: f32,
}

impl MixStrip {
    /// How close to 0 dB a gain sits for the knob's detent to hold it there.
    const DETENT_DB: f32 = 0.5;

    /// Deck 0 -> A, deck 1 -> B, anything further (or a lone deck) -> `Bypass`.
    #[must_use]
    pub const fn new(index: usize, count: usize) -> Self {
        let bus = match (count >= 2, index) {
            (true, 0) => CrossfaderBus::A,
            (true, 1) => CrossfaderBus::B,
            _ => CrossfaderBus::Bypass,
        };

        Self {
            bus,
            gain: 0.0,
            fader: 1.0,
            muted: false,
        }
    }

    /// This strip's gain where its knob sits: `0.0` at the knob's bottom and
    /// `1.0` at its top, with 0 dB in the middle.
    #[must_use]
    pub fn gain_knob(self) -> f64 {
        f64::from((self.gain + GAIN_DB) / (2.0 * GAIN_DB))
    }

    /// The gain a knob at `knob` asks for, in decibels. A knob inside the
    /// detent around its middle asks for 0 dB.
    #[must_use]
    pub fn gain_at_knob(knob: f64) -> f32 {
        let db = knob.clamp(0.0, 1.0) * 2.0 * f64::from(GAIN_DB) - f64::from(GAIN_DB);
        if db.abs() <= f64::from(Self::DETENT_DB) {
            return 0.0;
        }
        db.as_()
    }
}

/// The global mix values; `DeckSet` owns them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixState {
    /// Authored overlap length sent to both decks.
    pub crossfade_length: CrossfadeLength,
    pub group_master: f32,
    pub position: f32,
}

impl Default for MixState {
    fn default() -> Self {
        Self {
            crossfade_length: CrossfadeSettings::default().duration,
            group_master: 1.0,
            position: 0.5,
        }
    }
}

impl MixState {
    /// One strip's deck trim, its fader, and its crossfader gain
    /// `mute * crossfader_gain(bus, position) * group_master`.
    ///
    /// # Errors
    /// See [`MixState::levels`].
    pub(crate) fn gains(
        self,
        strip: MixStrip,
    ) -> Result<(Trim, FaderValue, CrossfaderGain), PlayError> {
        let gain = crossfader_gain(strip.bus, self.position)?;
        let mute = if strip.muted { 0.0 } else { 1.0 };
        let trim = strip.gain.clamp(-GAIN_DB, GAIN_DB);
        let fader = strip.fader.clamp(0.0, 1.0);
        let crossfader = (mute * gain * self.group_master).clamp(0.0, 1.0);

        Ok((
            Trim::at_db(trim).ok_or(PlayError::MixLevel { level: trim })?,
            FaderValue::checked(fader).ok_or(PlayError::MixLevel { level: fader })?,
            CrossfaderGain::checked(crossfader).ok_or(PlayError::MixLevel { level: crossfader })?,
        ))
    }

    /// The level each strip passes: its gain times its fader squared times its
    /// crossfader gain.
    ///
    /// # Errors
    /// Returns [`PlayError::MixPosition`] for a position outside `0.0..=1.0` and
    /// [`PlayError::MixLevel`] for a gain that is not a number.
    pub fn levels<'a, I>(&self, strips: I) -> Result<Vec<f32>, PlayError>
    where
        I: IntoIterator<Item = &'a MixStrip>,
    {
        strips
            .into_iter()
            .map(|strip| {
                let (trim, fader, crossfader) = self.gains(*strip)?;
                let fader = f32::from(fader);
                Ok(f32::from(trim) * fader * fader * f32::from(crossfader))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn two() -> [MixStrip; 2] {
        [MixStrip::new(0, 2), MixStrip::new(1, 2)]
    }

    #[kithara::test(native)]
    fn two_decks_are_assigned_to_the_a_and_b_buses() {
        let strips = two();
        assert_eq!(strips[0].bus, CrossfaderBus::A);
        assert_eq!(strips[1].bus, CrossfaderBus::B);
    }

    #[kithara::test(native)]
    fn a_single_deck_bypasses_the_crossfader() {
        let strip = MixStrip::new(0, 1);
        assert_eq!(strip.bus, CrossfaderBus::Bypass);
        assert_eq!(MixState::default().levels([&strip]).unwrap(), vec![1.0]);
    }

    #[kithara::test(native)]
    fn crossfader_endpoints_resolve_to_full_and_silent() {
        let strips = two();
        let mut mix = MixState {
            position: 0.0,
            ..MixState::default()
        };

        assert_eq!(mix.levels(&strips).unwrap(), vec![1.0, 0.0]);

        mix.position = 1.0;
        assert_eq!(mix.levels(&strips).unwrap(), vec![0.0, 1.0]);
    }

    #[kithara::test(native)]
    fn gain_fader_mute_and_group_master_fold_into_the_level() {
        let mut strips = two();
        let mix = MixState {
            position: 0.0,
            group_master: 0.5,
            ..MixState::default()
        };

        // Deck 0: -6 dB * fader 1.0 squared * A-gain 1.0 * master 0.5. Deck 1: muted.
        strips[0].gain = -6.0;
        strips[1].muted = true;

        let levels = mix.levels(&strips).unwrap();
        assert!((levels[0] - 0.501_187_2 * 0.5).abs() < 1e-6, "deck 0");
        assert_eq!(levels[1], 0.0, "deck 1");
    }

    #[kithara::test(native)]
    fn a_gain_above_unity_reaches_the_deck_and_leaves_its_fader() {
        let mut strips = two();
        let mix = MixState::default();

        strips[1].gain = 6.0;

        let (trim, fader, _) = mix.gains(strips[1]).unwrap();
        assert!(
            (f32::from(trim) - 1.995_262_3).abs() < 1e-6,
            "the trim is +6 dB"
        );
        assert_eq!(f32::from(fader), 1.0, "the fader has not moved");
    }

    #[kithara::test(native)]
    fn the_gain_knob_runs_from_minus_twelve_to_plus_twelve_around_zero() {
        let strip = MixStrip {
            gain: 0.0,
            ..MixStrip::new(0, 2)
        };
        assert_eq!(strip.gain_knob(), 0.5, "0 dB is the middle of the knob");
        assert_eq!(MixStrip::gain_at_knob(0.5), 0.0);
        assert_eq!(MixStrip::gain_at_knob(0.0), -GAIN_DB);
        assert_eq!(MixStrip::gain_at_knob(1.0), GAIN_DB);
        assert_eq!(
            MixStrip::gain_at_knob(2.0),
            GAIN_DB,
            "the knob stops at its top"
        );
        assert_eq!(
            MixStrip::gain_at_knob(-1.0),
            -GAIN_DB,
            "the knob stops at its bottom"
        );
    }

    #[kithara::test(native)]
    fn the_gain_knob_detent_holds_zero_decibels_while_a_drag_passes_through() {
        // One decibel of knob travel, either side of the middle.
        let tenth = 1.0 / (2.0 * f64::from(GAIN_DB));

        for knob in [0.5, 0.5 + tenth * 0.25, 0.5 - tenth * 0.25] {
            assert_eq!(MixStrip::gain_at_knob(knob), 0.0, "knob {knob} is detented");
        }
        for (knob, db) in [(0.5 + tenth, 1.0), (0.5 - tenth, -1.0)] {
            let gain = MixStrip::gain_at_knob(knob);
            assert!(
                (gain - db).abs() < 1e-6,
                "knob {knob} moves smoothly to {db}"
            );
        }
    }

    #[kithara::test(native)]
    #[case::gain(|_: &mut MixState, strips: &mut [MixStrip; 2]| strips[1].gain = f32::NAN)]
    #[case::fader(|_: &mut MixState, strips: &mut [MixStrip; 2]| strips[1].fader = f32::NAN)]
    #[case::group_master(|mix: &mut MixState, _: &mut [MixStrip; 2]| mix.group_master = f32::NAN)]
    fn a_level_that_is_not_a_number_is_refused_before_any_deck_takes_one(
        #[case] spoil: fn(&mut MixState, &mut [MixStrip; 2]),
    ) {
        let mut strips = two();
        let mut mix = MixState {
            position: 0.0,
            ..MixState::default()
        };

        spoil(&mut mix, &mut strips);

        assert!(matches!(
            mix.levels(&strips),
            Err(PlayError::MixLevel { .. })
        ));
    }

    #[kithara::test(native)]
    fn an_invalid_position_is_rejected_rather_than_clamped() {
        let mix = MixState {
            position: 1.5,
            ..MixState::default()
        };

        assert!(matches!(
            mix.levels(&two()),
            Err(PlayError::MixPosition { .. })
        ));
    }
}
