use kithara::{
    platform::sync::Arc,
    play::{DeckMixSettingsChange, InterruptionKind, TrackSettingsChange},
    queue::Transition,
};
use kithara_command::When;

use super::NativeInner;
use crate::{
    meter::FfiOutputMeter,
    observer::SeekCallback,
    types::{
        FfiActionAtItemEnd, FfiCrossfadeSettings, FfiError, FfiPlaybackOrder, FfiPlayerSnapshot,
        FfiPlayerStatus, FfiRepeatMode,
    },
};

impl NativeInner {
    pub(crate) fn configure_track(&self, change: TrackSettingsChange) -> Result<(), FfiError> {
        self.queue.configure_track(change).map_err(Into::into)
    }

    pub(crate) fn next(&self, transition: crate::types::FfiTransition) -> Result<(), FfiError> {
        self.queue
            .next(transition.try_into()?)
            .map(|_| ())
            .map_err(|error| FfiError::Internal {
                description: error.to_string(),
            })
    }

    pub(crate) fn notify_interruption(&self, kind: InterruptionKind) {
        if let Err(error) = self.queue.notify_interruption(kind) {
            tracing::warn!(%error, "platform interruption was not accepted");
        }
    }

    pub(crate) fn return_to_previous_item(&self) -> Result<(), FfiError> {
        self.queue
            .previous(Transition::None)
            .map(|_| ())
            .map_err(|error| FfiError::Internal {
                description: error.to_string(),
            })
    }

    pub(crate) fn seek(
        &self,
        to_seconds: f64,
        tolerance: Option<f64>,
        callback: &Arc<dyn SeekCallback>,
    ) {
        let _ = tolerance;
        match self.queue.seek(to_seconds) {
            Ok(_outcome) => callback.on_complete(true),
            Err(error) => {
                tracing::warn!(%error, to_seconds, "seek was not accepted");
                callback.on_complete(false);
            }
        }
    }

    pub(crate) fn set_muted(&self, muted: bool) -> Result<(), FfiError> {
        self.queue
            .mix(When::Next, DeckMixSettingsChange::Muted(muted))
            .map(drop)
            .map_err(Into::into)
    }

    pub(crate) fn set_volume(&self, volume: f32) -> Result<(), FfiError> {
        self.queue
            .mix(When::Next, DeckMixSettingsChange::Volume(volume.into()))
            .map(drop)
            .map_err(Into::into)
    }

    pub(crate) fn snapshot(&self) -> FfiPlayerSnapshot {
        let view = self.queue.playback_view();
        FfiPlayerSnapshot {
            status: FfiPlayerStatus::from(self.queue.status()),
            current_time: view.position,
            duration: view.duration,
            rate: self.queue.rate(),
            playing_rate: self.queue.projected_rate(),
            volume: f32::from(self.queue.mix_settings().volume()),
            is_muted: self.queue.mix_settings().muted(),
        }
    }

    pub(crate) fn stop(&self) {
        self.queue.pause();
        let _ = self.queue.seek(0.0);
    }

    delegate::delegate! {
        to self.queue {
            #[expr($.into())]
            pub(crate) fn crossfade_settings(&self) -> FfiCrossfadeSettings;
            #[expr($.into())]
            pub(crate) fn playback_order(&self) -> FfiPlaybackOrder;
            #[expr($.into())]
            pub(crate) fn action_at_item_end(&self) -> FfiActionAtItemEnd;
            #[expr($.unwrap_or(0.0))]
            #[call(position_seconds)]
            pub(crate) fn current_time(&self) -> f64;
            pub(crate) fn pause(&self);
            pub(crate) fn play(&self);
            #[call(projected_rate)]
            pub(crate) fn playing_rate(&self) -> f32;
            pub(crate) fn rate(&self) -> f32;
            #[expr($.into())]
            pub(crate) fn repeat_mode(&self) -> FfiRepeatMode;
            #[expr($.map_err(FfiError::from))]
            pub(crate) fn reset_eq(&self) -> Result<(), FfiError>;
            #[expr($.map(FfiOutputMeter::new).map_err(FfiError::from))]
            pub(crate) fn open_output_meter(&self) -> Result<FfiOutputMeter, FfiError>;
        }
        to self.queue.mix_settings() {
            #[call(muted)]
            pub(crate) fn is_muted(&self) -> bool;
            #[expr(f32::from($))]
            pub(crate) fn volume(&self) -> f32;
        }
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::play::PlayError;
    use kithara_test_utils::kithara;

    use crate::{config::FfiPlayerConfig, player::AudioPlayer, types::FfiError};

    #[kithara::test]
    fn closed_engine_refuses_playing_rate_synchronously_and_preserves_snapshot() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
        player
            .set_playing_rate(0.75)
            .expect("apply finite rate before close");
        assert!((player.playing_rate() - 0.75).abs() < f32::EPSILON);
        assert!((player.snapshot().playing_rate - 0.75).abs() < f32::EPSILON);

        player.inner.queue.close().expect("close queue owner");
        let refused = player.set_playing_rate(1.5);
        let expected = PlayError::Closed.to_string();
        assert!(
            matches!(&refused, Err(FfiError::Internal { description }) if description == &expected),
            "closed owner refusal must surface synchronously, not {refused:?}"
        );
        assert!((player.playing_rate() - 0.75).abs() < f32::EPSILON);
        assert!((player.snapshot().playing_rate - 0.75).abs() < f32::EPSILON);
    }
}
