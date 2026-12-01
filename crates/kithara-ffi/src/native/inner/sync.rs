use kithara::{
    host::HostSettingsControl,
    link::LinkedHostCommand,
    play::{PitchStep, PlayError, Tempo, TrackSettingsChange, WarpControlsChange},
};
use kithara_config::Configure;

use crate::{
    native::session,
    player::AudioPlayer,
    types::{FfiError, FfiSyncSnapshot},
};

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl AudioPlayer {
    /// Requests alignment on this queue, preserving other queues' policies.
    ///
    /// # Errors
    /// Returns the linked owner's refusal or a retired session.
    pub fn set_sync(&self, enabled: bool) -> Result<(), FfiError> {
        let deck = self
            .inner
            .queue_owner
            .as_ref()
            .ok_or(FfiError::EngineNotRunning)?
            .id();
        session::with_active(|host| host.ask(LinkedHostCommand::Sync { deck, on: enabled }))
            .map_err(Into::into)
    }

    /// Applied per-occurrence states, independently of the enable request.
    pub fn sync_snapshot(&self) -> FfiSyncSnapshot {
        self.inner.sync.borrow().clone()
    }

    /// The Host's confirmed tempo target in BPM.
    ///
    /// # Errors
    /// Returns a retired session.
    pub fn session_tempo(&self) -> Result<f64, FfiError> {
        session::with_active(|host| Ok(f64::from(host.settings().tempo()))).map_err(Into::into)
    }

    /// Changes the shared Host tempo through the existing transport owner.
    ///
    /// # Errors
    /// Refuses an invalid tempo or a rejected Host command.
    pub fn set_session_tempo(&self, beats_per_minute: f64) -> Result<(), FfiError> {
        let tempo = Tempo::new(beats_per_minute).map_err(|error| FfiError::InvalidArgument {
            reason: error.to_string(),
        })?;
        session::with_active(|host| host.set_tempo(tempo)).map_err(Into::into)
    }

    /// Sets pitch holding for current and later tracks through the queue.
    ///
    /// # Errors
    /// Returns unsupported renderer controls or the queue's refusal.
    pub fn set_key_lock(&self, enabled: bool) -> Result<(), FfiError> {
        let controls = self
            .inner
            .queue
            .warp_controls()
            .ok_or(PlayError::NotReady)?;
        let pitch = controls.pitch();
        if pitch.keylock() != enabled {
            self.inner
                .queue
                .configure_track(TrackSettingsChange::Controls(WarpControlsChange::Pitch(
                    pitch.step(PitchStep::ToggleKeylock),
                )))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::{
        platform::{
            sync::Arc,
            time::{Duration, timeout},
        },
        queue::TrackStatus,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        config::FfiPlayerConfig,
        item::AudioPlayerItem,
        types::{FfiBeatGridFormat, FfiBeatGridSource, FfiItemConfig, FfiSyncStatus},
    };

    #[kithara::test]
    fn sync_intent_is_independent_of_applied_track_state_and_sdk_defaults() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("ordinary SDK player");
        assert!(!player.sync_snapshot().requested);
        assert!(player.sync_snapshot().tracks.is_empty());
        player.set_sync(true).expect("opt in");
        assert!(player.sync_snapshot().requested);
        assert!(
            player.sync_snapshot().tracks.is_empty(),
            "an enable request invents no synchronized track"
        );
        player.set_sync(false).expect("opt out");
        assert!(!player.sync_snapshot().requested);
        assert!(
            player.sync_snapshot().key_lock.is_none(),
            "without a track no renderer has applied pitch holding"
        );
        let original = player.session_tempo().expect("Host tempo");
        for invalid in [f64::NAN, f64::INFINITY, 0.0] {
            assert!(player.set_session_tempo(invalid).is_err());
            assert_eq!(
                player.session_tempo().expect("Host remains usable"),
                original
            );
        }
        let first = player.crossfade_gains(0.0).expect("outgoing endpoint");
        let last = player.crossfade_gains(1.0).expect("incoming endpoint");
        assert_eq!((first.outgoing, first.incoming), (1.0, 0.0));
        assert_eq!((last.outgoing, last.incoming), (0.0, 1.0));
        assert!(player.crossfade_gains(f32::NAN).is_err());
    }

    #[kithara::test(tokio)]
    #[case::invalid_json(FfiBeatGridSource::Json { value: "{}".to_owned() })]
    #[case::relative_file(FfiBeatGridSource::File { path: "relative.json".to_owned(), format: FfiBeatGridFormat::BeatGridJson })]
    #[case::invalid_url(FfiBeatGridSource::Url { url: ":invalid".to_owned(), format: FfiBeatGridFormat::BeatGridJson, headers: std::collections::HashMap::new() })]
    #[case::unsupported_scheme(FfiBeatGridSource::Url { url: "file:///grid.json".to_owned(), format: FfiBeatGridFormat::BeatGridJson, headers: std::collections::HashMap::new() })]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2), ctx = String)]
    async fn a_refused_grid_keeps_its_occurrence_and_does_not_fail_the_audio(
        #[case] source: FfiBeatGridSource,
    ) {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("SDK player");
        let file = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096()
            .path()
            .expect("short WAV");
        let item = AudioPlayerItem::new(FfiItemConfig {
            beat_grid: Some(source),
            ..FfiItemConfig::for_test(&file.to_string_lossy())
        });
        let id = item.track_id();
        let mut state = player.inner.sync.clone();
        player.append(Arc::clone(&item)).expect("audio insertion");
        loop {
            hang_tick!(format!("waiting for grid refusal: {:?}", *state.borrow()));
            let refused = state
                .borrow_and_update()
                .tracks
                .iter()
                .any(|track| track.item == id && track.reason.is_some());
            if refused {
                hang_reset!();
                break;
            }
            let mut remaining = Duration::ZERO;
            hang_park!(|budget| remaining = budget);
            timeout(remaining, state.changed())
                .await
                .expect("grid refusal arrives within the watchdog budget")
                .expect("live queue publishes its grid answer");
            hang_reset!();
        }
        assert!(!matches!(
            player
                .inner
                .queue
                .track(id)
                .expect("occurrence retained")
                .status,
            TrackStatus::Failed(_)
        ));
        player
            .set_sync(true)
            .expect("request SYNC with a refused grid");
        let snapshot = player.sync_snapshot();
        assert!(snapshot.requested);
        let track = snapshot
            .tracks
            .iter()
            .find(|track| track.item == id)
            .expect("actual linked track");
        assert_eq!(track.status, FfiSyncStatus::Unsyncable);
        assert!(track.reason.is_some());
        player.remove(&item).expect("remove occurrence");
        assert!(player.items().is_empty());
    }
}
