use kithara_config::Config;
use kithara_derive::{Patch, Ranged};
use kithara_effects::filter::FilterKnob;
use kithara_signal::FaderValue;
use num_traits::ToPrimitive;

/// The linear amplitude a deck's slot sum enters its chain at, before its
/// equaliser and FX units.
#[derive(Clone, Copy, Debug, PartialEq, Ranged)]
#[ranged(min = 0.0, max = 3.981_071_7, default = 1.0)]
pub struct Trim(f32);

impl Trim {
    /// The trim a gain in decibels asks for: `0.0` dB is unity and +12 dB is
    /// [`Trim::MAX`]. `None` above the top or for a gain that is not a number.
    #[must_use]
    pub fn at_db(db: f32) -> Option<Self> {
        let amplitude = 10.0_f64.powf(f64::from(db) / 20.0).to_f32()?;
        Self::checked(amplitude)
    }
}

/// The crossfader's share of a deck's output, a linear amplitude after its
/// FX units.
#[derive(Clone, Copy, Debug, PartialEq, Ranged)]
#[ranged(min = 0.0, max = 1.0, default = 1.0)]
pub struct CrossfaderGain(f32);

/// How loud a deck sounds, changed while it plays.
///
/// A change of one field goes to the deck as one [`DeckPart::Mix`](super::DeckPart::Mix); the
/// deck applies it on its frame and ramps its trim to [`DeckMixSettings::trim`], its filter
/// knob to [`DeckMixSettings::filter`] and its output to [`DeckMixSettings::output_gain`].
#[derive(Clone, Copy, Debug, PartialEq, Config, Patch)]
#[config(default, fields(value, get(copy)))]
pub struct DeckMixSettings {
    /// The deck's fader, at unity unless changed.
    #[config(live, builder(default = FaderValue::DEFAULT))]
    volume: FaderValue,
    /// Whether the deck is silent whatever its volume, unmuted unless changed.
    #[config(live, builder(default))]
    muted: bool,
    /// The deck's trim, at unity unless changed.
    #[config(live, builder(default = Trim::DEFAULT))]
    trim: Trim,
    /// The crossfader's share of the deck, at unity unless changed.
    #[config(live, builder(default = CrossfaderGain::DEFAULT))]
    crossfader: CrossfaderGain,
    /// The deck filter knob after the FX units, at its transparent center unless changed.
    #[config(live, builder(default = FilterKnob::DEFAULT))]
    filter: FilterKnob,
}

impl DeckMixSettings {
    /// The amplitude the deck's output sounds at after its FX units: silence
    /// when muted, else the square of the fader times the crossfader's share.
    #[must_use]
    pub fn output_gain(self) -> f32 {
        if self.muted {
            0.0
        } else {
            let volume = f32::from(self.volume);
            volume * volume * f32::from(self.crossfader)
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{CrossfaderGain, Trim};
    use crate::bridge::RouteKnob;

    #[kithara::test]
    fn deck_controls_hold_only_finite_amplitudes_inside_their_range() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 4.0, -0.1] {
            assert_eq!(Trim::checked(bad), None, "trim {bad}");
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.5, -0.1] {
            assert_eq!(CrossfaderGain::checked(bad), None, "crossfader {bad}");
        }
        for edge in [0.0, 1.0] {
            assert_eq!(Trim::checked(edge).map(f32::from), Some(edge));
            assert_eq!(CrossfaderGain::checked(edge).map(f32::from), Some(edge));
        }
    }

    #[kithara::test]
    fn a_trim_is_built_from_decibels_up_to_twelve() {
        assert_eq!(Trim::at_db(0.0), Some(Trim::DEFAULT));
        assert_eq!(Trim::at_db(12.0), Some(Trim::MAX));
        let six = Trim::at_db(6.0).expect("+6 dB");
        assert!(
            (f32::from(six) - 1.995_262_3).abs() < 1e-6,
            "+6 dB amplitude"
        );
        let minus_six = Trim::at_db(-6.0).expect("-6 dB");
        assert!(
            (f32::from(minus_six) - 0.501_187_2).abs() < 1e-6,
            "-6 dB amplitude"
        );
        for bad in [f32::NAN, f32::INFINITY, 12.1] {
            assert_eq!(Trim::at_db(bad), None, "gain {bad}");
        }
    }

    #[kithara::test]
    fn a_route_knob_holds_only_finite_values_from_send_to_insert() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.25, -1.25] {
            assert_eq!(RouteKnob::checked(bad), None, "route {bad}");
        }
        for edge in [-1.0, 0.0, 1.0] {
            assert_eq!(RouteKnob::checked(edge).map(f32::from), Some(edge));
        }
        assert_eq!(f32::from(RouteKnob::default()), 0.0, "a slot starts closed");
    }
}
