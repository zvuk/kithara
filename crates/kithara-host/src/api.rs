use std::{any::Any, num::NonZeroU16};

use kithara_dsp::fade::{self, FadeCurve};
pub use kithara_play::{
    SessionBeat, SessionDuckingMode, SessionTransportSnapshot, SlotId, Tempo, TempoError,
    TransportRevision,
};

use crate::error::PlayError;

/// Beats in one bar of the session: the metronome accents and the accepted
/// tempo map count bars of this many beats from session beat 0.
pub const SESSION_BEATS_PER_BAR: NonZeroU16 = match NonZeroU16::new(4) {
    Some(beats) => beats,
    None => unreachable!(),
};

/// Which side of the DJ crossfader a mix input is assigned to. `Bypass` is unity
/// at any position, for an ordinary fader with no crossfade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CrossfaderBus {
    A,
    B,
    Bypass,
}

/// The owner layer transfers a cycle request without naming its type.
/// Dropping the envelope before the owner takes the request reports a refusal.
#[derive(Debug)]
pub struct CycleEnvelope(Option<Box<dyn Any + Send>>);

impl CycleEnvelope {
    #[must_use]
    pub fn new<T: Any + Send>(request: T) -> Self {
        Self(Some(Box::new(request)))
    }

    /// The wrapped request, or `None` when it is not a `T`.
    pub(crate) fn take<T: Any + Send>(&mut self) -> Option<T> {
        self.0.take()?.downcast::<T>().ok().map(|request| *request)
    }
}

/// A point on the session output a consumer group can attach to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Tap {
    /// The limited mix, before the metronome: broadcast and oracles.
    Master,
    /// What the device hears: the limited mix with the metronome click.
    Output,
}

/// Equal-power crossfader coefficient for `bus` at `position`, which runs `0.0`
/// (fully toward A) to `1.0` (fully toward B). Stateless.
///
/// # Errors
/// Returns [`PlayError::MixPosition`] when `position` is not finite or outside
/// `0.0..=1.0`.
pub fn crossfader_gain(bus: CrossfaderBus, position: f32) -> Result<f32, PlayError> {
    if !position.is_finite() || !(0.0..=1.0).contains(&position) {
        return Err(PlayError::MixPosition { position });
    }
    let (a, b) = fade::gains_at(FadeCurve::EqualPower3dB, position);
    Ok(match bus {
        CrossfaderBus::Bypass => 1.0,
        CrossfaderBus::A => a,
        CrossfaderBus::B => b,
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native)]
    fn a_b_endpoints_are_exact() {
        assert_eq!(crossfader_gain(CrossfaderBus::A, 0.0).unwrap(), 1.0);
        assert_eq!(crossfader_gain(CrossfaderBus::A, 1.0).unwrap(), 0.0);
        assert_eq!(crossfader_gain(CrossfaderBus::B, 0.0).unwrap(), 0.0);
        assert_eq!(crossfader_gain(CrossfaderBus::B, 1.0).unwrap(), 1.0);
    }

    #[kithara::test(native)]
    fn center_is_equal_power() {
        let center = 0.5_f32.sqrt();
        assert!((crossfader_gain(CrossfaderBus::A, 0.5).unwrap() - center).abs() < 1e-6);
        assert!((crossfader_gain(CrossfaderBus::B, 0.5).unwrap() - center).abs() < 1e-6);
    }

    #[kithara::test(native)]
    fn bypass_is_always_unity() {
        for &position in &[0.0, 0.25, 0.5, 0.75, 1.0] {
            assert_eq!(
                crossfader_gain(CrossfaderBus::Bypass, position).unwrap(),
                1.0
            );
        }
    }

    #[kithara::test(native)]
    fn invalid_position_is_rejected() {
        assert!(crossfader_gain(CrossfaderBus::A, -0.1).is_err());
        assert!(crossfader_gain(CrossfaderBus::A, 1.1).is_err());
        assert!(crossfader_gain(CrossfaderBus::B, f32::NAN).is_err());
        assert!(crossfader_gain(CrossfaderBus::Bypass, f32::INFINITY).is_err());
    }
}
