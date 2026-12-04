use kithara::play::{TrackSettings, TrackSettingsChange};
use kithara_config::LiveConfig;

use crate::types::FfiError;

pub(crate) fn prepare_change(rate: f32) -> Result<TrackSettingsChange, FfiError> {
    TrackSettings::check(TrackSettingsChange::Speed(rate)).map_err(FfiError::from)
}

#[cfg(test)]
mod tests {
    use ::kithara::play::{MIN_SPEED, PlayError, TrackSettingsChange};
    use kithara_test_utils::kithara;

    use super::prepare_change;
    use crate::types::FfiError;

    #[kithara::test]
    fn prepare_change_accepts_finite_and_clamps_via_owner_rule() {
        assert!(matches!(
            prepare_change(1.5),
            Ok(TrackSettingsChange::Speed(speed)) if (speed - 1.5).abs() < f32::EPSILON
        ));
        assert!(matches!(
            prepare_change(0.0),
            Ok(TrackSettingsChange::Speed(speed)) if (speed - MIN_SPEED).abs() < f32::EPSILON
        ));
        assert!(matches!(
            prepare_change(-1.0),
            Ok(TrackSettingsChange::Speed(speed)) if (speed - MIN_SPEED).abs() < f32::EPSILON
        ));
    }

    #[kithara::test]
    fn prepare_change_rejects_nonfinite_with_owner_error() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let expected = PlayError::InvalidParameter {
                name: "speed".to_owned(),
                value: bad,
            }
            .to_string();
            assert!(matches!(
                prepare_change(bad),
                Err(FfiError::InvalidArgument { reason }) if reason == expected
            ));
        }
    }
}
