use super::NativeInner;
use crate::{
    core::inner::{apply_abr_mode, apply_peak_bitrate, checked_u32_count, parse_repeat_mode},
    types::{
        FfiAbrMode, FfiActionAtItemEnd, FfiCrossfadeSettings, FfiError, FfiPlaybackOrder,
        FfiRepeatMode,
    },
};

impl NativeInner {
    pub(crate) fn eq_band_count(&self) -> u32 {
        checked_u32_count(self.queue.eq_band_count(), "EQ band count")
    }

    pub(crate) fn eq_gain(&self, band: u32) -> f32 {
        self.queue.eq_gain(band as usize).unwrap_or(0.0)
    }

    pub(crate) fn set_abr_mode(&self, mode: FfiAbrMode) {
        apply_abr_mode(self.queue.current_abr_handle(), mode);
    }

    pub(crate) fn set_action_at_item_end(
        &self,
        action: FfiActionAtItemEnd,
    ) -> Result<(), FfiError> {
        self.queue.set_action_at_item_end(action.try_into()?);
        Ok(())
    }

    pub(crate) fn set_crossfade_settings(
        &self,
        settings: FfiCrossfadeSettings,
    ) -> Result<(), FfiError> {
        self.queue
            .set_crossfade_settings(settings.try_into()?)
            .map_err(FfiError::from)
    }

    pub(crate) fn set_eq_gain(&self, band: u32, gain_db: f32) -> Result<(), FfiError> {
        self.queue
            .set_eq_gain(band as usize, gain_db)
            .map_err(FfiError::from)
    }

    pub(crate) fn set_playback_order(&self, order: FfiPlaybackOrder) -> Result<(), FfiError> {
        self.queue.set_playback_order(order.try_into()?);
        Ok(())
    }

    pub(crate) fn set_repeat_mode(&self, mode: FfiRepeatMode) -> Result<(), FfiError> {
        self.queue.set_repeat(parse_repeat_mode(mode)?);
        Ok(())
    }

    pub(crate) fn update_peak_bitrate(&self, wifi_bps: f64, cellular_bps: f64) {
        apply_peak_bitrate(self.queue.current_abr_handle(), wifi_bps, cellular_bps);
    }
}
