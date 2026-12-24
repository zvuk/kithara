use kithara::play::CrossfadeSettings;

use super::AudioPlayer;
use crate::types::{
    FfiActionAtItemEnd, FfiCrossfadeGains, FfiCrossfadeSettings, FfiError, FfiPlaybackOrder,
    FfiTransition,
};

#[cfg_attr(all(feature = "uniffi", not(target_arch = "wasm32")), uniffi::export)]
impl AudioPlayer {
    /// # Errors
    /// Returns an invalid normalized progress or profile.
    pub fn crossfade_gains(&self, progress: f32) -> Result<FfiCrossfadeGains, FfiError> {
        if !progress.is_finite() || !(0.0..=1.0).contains(&progress) {
            return Err(FfiError::InvalidArgument {
                reason: "crossfade progress must be finite and in 0...1".to_owned(),
            });
        }
        let settings = CrossfadeSettings::try_from(self.inner.crossfade_settings())?;
        let (outgoing, incoming) = settings.gains(progress);
        Ok(FfiCrossfadeGains { outgoing, incoming })
    }

    /// # Errors
    /// Returns an error when queue navigation fails.
    pub fn next(&self, transition: FfiTransition) -> Result<(), FfiError> {
        self.inner.next(transition)
    }

    /// # Errors
    /// Returns an error when queue navigation fails.
    pub fn return_to_previous_item(&self) -> Result<(), FfiError> {
        self.inner.return_to_previous_item()
    }

    /// # Errors
    /// Returns an error for an unknown external enum value.
    pub fn set_action_at_item_end(&self, action: FfiActionAtItemEnd) -> Result<(), FfiError> {
        self.inner.set_action_at_item_end(action)
    }

    /// # Errors
    /// Returns an error when the profile contains an invalid value.
    pub fn set_crossfade_settings(&self, settings: FfiCrossfadeSettings) -> Result<(), FfiError> {
        self.inner.set_crossfade_settings(settings)
    }

    /// # Errors
    /// Returns an error for an unknown external enum value.
    pub fn set_playback_order(&self, order: FfiPlaybackOrder) -> Result<(), FfiError> {
        self.inner.set_playback_order(order)
    }
}
