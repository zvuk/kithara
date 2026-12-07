use std::num::NonZeroU16;

use kithara_config::Config;
use kithara_derive::Patch;
use kithara_dsp::fade::{self, FadeCurve};

use self::CrossfadeLength::Seconds;

/// A crossfade setting out of its range: the field and the value refused.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
#[error("invalid parameter {name}: {value}")]
pub struct InvalidCrossfade {
    pub name: &'static str,
    pub value: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[non_exhaustive]
pub enum CrossfadeCurve {
    /// Controls amplitude directly; unrelated tracks can have a perceived-power dip.
    Linear,
    /// Approximately preserves power for uncorrelated tracks, but correlated material can sum louder.
    #[default]
    EqualPower,
}

/// Authored physical or musical length of a track transition.
#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum CrossfadeLength {
    Seconds(f32),
    Bars(NonZeroU16),
}

impl CrossfadeLength {
    /// Whether this length requests an instantaneous transition.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        matches!(self, Self::Seconds(seconds) if seconds == 0.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize, Config, Patch)]
#[config(builder(existing), fields(value), patch(validate = Self::validate, error = InvalidCrossfade))]
pub struct CrossfadeSettings {
    pub curve: CrossfadeCurve,
    pub depth: f32,
    pub duration: CrossfadeLength,
    pub position: f32,
}

impl Default for CrossfadeSettings {
    fn default() -> Self {
        Self {
            duration: Seconds(1.0),
            curve: CrossfadeCurve::EqualPower,
            depth: 1.0,
            position: 0.5,
        }
    }
}

#[bon::bon]
impl CrossfadeSettings {
    /// Settings for a crossfade of the authored `duration`.
    ///
    /// # Errors
    /// Returns the first parameter out of its range; see [`Self::validate`].
    #[builder(
        builder_type(vis = "pub"),
        start_fn(name = builder, vis = "pub"),
        finish_fn(vis = "pub")
    )]
    pub fn new(
        duration: CrossfadeLength,
        curve: CrossfadeCurve,
        depth: f32,
        position: f32,
    ) -> Result<Self, InvalidCrossfade> {
        let settings = Self {
            curve,
            depth,
            duration,
            position,
        };
        settings.validate()?;
        Ok(settings)
    }

    #[must_use]
    pub fn gains(self, progress: f32) -> (f32, f32) {
        let x = progress.clamp(0.0, 1.0);
        if x == 0.0 {
            return (1.0, 0.0);
        }
        if x == 1.0 {
            return (0.0, 1.0);
        }
        let u = if x <= self.position {
            x / (2.0 * self.position)
        } else {
            0.5 + (x - self.position) / (2.0 * (1.0 - self.position))
        };
        let linear = fade::gains_at(FadeCurve::Linear, u);
        let selected = fade::gains_at(FadeCurve::from(self.curve), u);
        (
            self.depth.mul_add(selected.0 - linear.0, linear.0),
            self.depth.mul_add(selected.1 - linear.1, linear.1),
        )
    }

    /// These settings, when every parameter is in its range.
    ///
    /// # Errors
    /// Returns the first parameter out of its range: a negative or non-finite
    /// duration, a depth outside `0..=1`, a position not strictly between 0 and 1.
    pub fn validate(self) -> Result<Self, InvalidCrossfade> {
        if let Seconds(seconds) = self.duration
            && (!seconds.is_finite() || seconds < 0.0)
        {
            return Err(InvalidCrossfade {
                name: "crossfade.duration",
                value: seconds,
            });
        }
        if !self.depth.is_finite() || !(0.0..=1.0).contains(&self.depth) {
            return Err(InvalidCrossfade {
                name: "crossfade.depth",
                value: self.depth,
            });
        }
        if !self.position.is_finite() || self.position <= 0.0 || self.position >= 1.0 {
            return Err(InvalidCrossfade {
                name: "crossfade.position",
                value: self.position,
            });
        }
        Ok(self)
    }
}

impl From<CrossfadeCurve> for FadeCurve {
    fn from(curve: CrossfadeCurve) -> Self {
        match curve {
            CrossfadeCurve::Linear => Self::Linear,
            CrossfadeCurve::EqualPower => Self::EqualPower3dB,
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn gain_law_keeps_endpoints_and_pivot_continuous() {
        let settings = CrossfadeSettings::new(Seconds(2.0), CrossfadeCurve::EqualPower, 1.0, 0.3)
            .expect("valid settings");
        assert_eq!(settings.gains(0.0), (1.0, 0.0));
        assert_eq!(settings.gains(1.0), (0.0, 1.0));
        let pivot = settings.gains(0.3);
        let expected = 0.5_f32.sqrt();
        assert!((pivot.0 - expected).abs() < 1.0e-6);
        assert!((pivot.1 - expected).abs() < 1.0e-6);
        let left = settings.gains(0.3 - f32::EPSILON);
        let right = settings.gains(0.3 + f32::EPSILON);
        assert!((left.0 - right.0).abs() < 1.0e-5);
        assert!((left.1 - right.1).abs() < 1.0e-5);
    }

    #[kithara::test]
    fn depth_zero_is_linear_and_invalid_values_fail() {
        let settings = CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::EqualPower, 0.0, 0.5)
            .expect("valid settings");
        assert_eq!(settings.gains(0.25), (0.75, 0.25));
        assert!(
            CrossfadeSettings::builder()
                .duration(Seconds(-1.0))
                .curve(CrossfadeCurve::Linear)
                .depth(1.0)
                .position(0.5)
                .build()
                .is_err()
        );
        for invalid in [f32::NAN, f32::INFINITY, -1.0] {
            assert!(
                CrossfadeSettings::new(Seconds(invalid), CrossfadeCurve::Linear, 1.0, 0.5).is_err()
            );
        }
        assert!(CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, 1.1, 0.5).is_err());
        assert!(CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, 1.0, 0.0).is_err());
        assert!(CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, 1.0, 1.0).is_err());
        let bars = CrossfadeLength::Bars(NonZeroU16::new(2).expect("nonzero"));
        assert!(CrossfadeSettings::new(bars, CrossfadeCurve::EqualPower, 1.0, 0.5).is_ok());
        assert!(!bars.is_zero());
        assert!(Seconds(0.0).is_zero());
    }

    #[kithara::test]
    fn gain_law_is_monotonic_symmetric_and_supports_asymmetric_pivots() {
        let centred = CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::EqualPower, 1.0, 0.5)
            .expect("valid settings");
        let mut previous = centred.gains(0.0);
        for step in 1..=100_u8 {
            let gains = centred.gains(f32::from(step) / 100.0);
            assert!(gains.0 <= previous.0);
            assert!(gains.1 >= previous.1);
            previous = gains;
        }
        let quarter = centred.gains(0.25);
        let three_quarters = centred.gains(0.75);
        assert!((quarter.0 - three_quarters.1).abs() < 1.0e-6);
        assert!((quarter.1 - three_quarters.0).abs() < 1.0e-6);

        let early = CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, 1.0, 0.25)
            .expect("valid settings");
        assert_eq!(early.gains(0.25), (0.5, 0.5));
        assert_ne!(early.gains(0.25), centred.gains(0.25));

        let equal_power =
            CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::EqualPower, 1.0, 0.5)
                .expect("valid settings");
        let linear = CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, 1.0, 0.5)
            .expect("valid settings");
        assert_ne!(equal_power.gains(0.25), linear.gains(0.25));
    }

    #[kithara::test]
    fn every_non_finite_or_out_of_range_field_is_rejected() {
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1] {
            assert!(
                CrossfadeSettings::new(Seconds(invalid), CrossfadeCurve::Linear, 1.0, 0.5).is_err()
            );
        }
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.1, 1.1] {
            assert!(
                CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, invalid, 0.5).is_err()
            );
        }
        for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, 1.0] {
            assert!(
                CrossfadeSettings::new(Seconds(1.0), CrossfadeCurve::Linear, 1.0, invalid).is_err()
            );
        }
    }
}
