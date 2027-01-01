use kithara::{
    host::HostSettingsControl,
    link::LinkedHostCommand,
    play::{PitchStep, Tempo},
};
use kithara_config::Configure;

use crate::{
    native::session,
    player::AudioPlayer,
    types::{FfiError, FfiSyncSnapshot},
};

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl AudioPlayer {
    /// The Host's confirmed tempo target in BPM.
    /// # Errors
    /// Returns a retired session.
    pub fn session_tempo(&self) -> Result<f64, FfiError> {
        session::with_active(|host| Ok(f64::from(host.settings().tempo()))).map_err(Into::into)
    }

    /// Sets pitch holding for current and later tracks through the queue.
    /// # Errors
    /// Returns unsupported renderer controls or the queue's refusal.
    pub fn set_key_lock(&self, enabled: bool) -> Result<(), FfiError> {
        self.inner.queue.step_pitch(PitchStep::Keylock(enabled))?;
        Ok(())
    }

    /// Changes the shared Host tempo through the existing transport owner.
    /// # Errors
    /// Refuses an invalid tempo or a rejected Host command.
    pub fn set_session_tempo(&self, beats_per_minute: f64) -> Result<(), FfiError> {
        let tempo = Tempo::new(beats_per_minute).map_err(|error| FfiError::InvalidArgument {
            reason: error.to_string(),
        })?;
        session::with_active(|host| host.set_tempo(tempo).map(drop)).map_err(Into::into)
    }

    /// Requests alignment on this queue, preserving other queues' policies.
    /// # Errors
    /// Returns the linked owner's refusal or a retired session.
    pub fn set_sync(&self, enabled: bool) -> Result<(), FfiError> {
        let deck = self
            .inner
            .queue_owner
            .as_ref()
            .ok_or(FfiError::EngineNotRunning)?
            .id();
        session::with_active(|host| {
            host.ask(LinkedHostCommand::Sync { deck, on: enabled })
                .map(drop)
        })
        .map_err(Into::into)
    }

    /// Applied per-occurrence states, independently of the enable request.
    pub fn sync_snapshot(&self) -> FfiSyncSnapshot {
        self.inner.sync.borrow().clone()
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::{
        events::TrackId,
        platform::{CancelScope, CancelToken, sync::Arc, time::Duration},
        queue::TrackStatus,
    };
    use axum::{Router, extract::State, http::StatusCode, routing::get};
    use kithara_platform::{sync::Mutex, tokio::sync::oneshot};
    use kithara_test_utils::{TestHttpServer, kithara, wait_until_blocking};

    use super::*;
    use crate::{
        config::FfiPlayerConfig,
        item::AudioPlayerItem,
        types::{
            FfiBeatGridFormat, FfiBeatGridSource, FfiCrossfadeCurve, FfiCrossfadeLength,
            FfiCrossfadeSettings, FfiItemConfig, FfiSyncStatus, FfiTransition,
        },
    };

    const VALID_GRID_JSON: &str = r#"{"v":1,"state":"final","model":"gated","rev":1,"bpm":120.0,"dur":10.0,"meter":[4,0],"beats":[[0,0.0,0.5,21]]}"#;
    const RENDER_BLOCK: u64 = 512;
    const TEN_SECOND_WAIT_CAP: u64 = 220_500;

    #[kithara::test(
        timeout(Long),
        cfg(any(all(feature = "apple", target_vendor = "apple"), feature = "android"))
    )]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2), ctx = String)]
    fn mobile_key_lock_is_applied_and_can_be_changed() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("mobile player");
        let file = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_441000()
            .path()
            .expect("WAV fixture");
        player
            .append(AudioPlayerItem::new(FfiItemConfig::for_test(
                &file.to_string_lossy(),
            )))
            .expect("append");
        player.play();
        let scope = ::kithara::platform::CancelScope::new(None);
        let mut cursor = 0;
        for enabled in [true, false, true] {
            player.set_key_lock(enabled).expect("mobile pitch controls");
            hang_tick!(format!("waiting for key lock {enabled}"));
            hang_park!(|budget| {
                wait_until_blocking(budget, "applied mobile key lock", || {
                    crate::mock::render(cursor..cursor + 512, &scope.token())
                        .expect("offline mobile render");
                    cursor += 512;
                    player.sync_snapshot().key_lock == Some(enabled)
                })
                .expect("renderer confirms key lock");
            });
            hang_reset!();
            assert!(!player.sync_snapshot().requested);
        }
    }

    #[kithara::test]
    fn refused_queue_mutations_keep_the_registered_occurrence() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("SDK player");
        let config = FfiItemConfig::for_test("https://example.test/retained.wav");
        let item = AudioPlayerItem::new(config.clone());
        player.append(Arc::clone(&item)).expect("original");
        player.inner.queue.close().expect("close owner");
        let replacement = AudioPlayerItem::new(config);
        assert!(player.replace_item(0, Arc::clone(&replacement)).is_err());
        player.remove_all_items();
        assert_eq!(player.item_count(), 1);
        assert!(Arc::ptr_eq(&player.items()[0], &item));
        assert!(item.state.lock().inserted);
        assert!(!replacement.state.lock().inserted);
    }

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
            assert_eq!(player.session_tempo().ok(), Some(original));
        }
        let first = player.crossfade_gains(0.0).expect("outgoing endpoint");
        let last = player.crossfade_gains(1.0).expect("incoming endpoint");
        assert_eq!((first.outgoing, first.incoming), (1.0, 0.0));
        assert_eq!((last.outgoing, last.incoming), (0.0, 1.0));
        assert!(player.crossfade_gains(f32::NAN).is_err());
    }

    #[kithara::test]
    #[case::invalid_json(FfiBeatGridSource::Json { value: "{}".to_owned() }, false)]
    #[case::relative_file(FfiBeatGridSource::File { path: "relative.json".to_owned(), format: FfiBeatGridFormat::BeatGridJson }, false)]
    #[case::invalid_url(FfiBeatGridSource::Url { url: ":invalid".to_owned(), format: FfiBeatGridFormat::BeatGridJson, headers: std::collections::HashMap::new() }, false)]
    #[case::unsupported_scheme(FfiBeatGridSource::Url { url: "file:///grid.json".to_owned(), format: FfiBeatGridFormat::BeatGridJson, headers: std::collections::HashMap::new() }, false)]
    #[case::replacement(FfiBeatGridSource::File { path: "relative.json".to_owned(), format: FfiBeatGridFormat::BeatGridJson }, true)]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2), ctx = String)]
    fn a_refused_grid_keeps_its_occurrence_and_does_not_fail_the_audio(
        #[case] source: FfiBeatGridSource,
        #[case] replacing: bool,
    ) {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("SDK player");
        let file = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096()
            .path()
            .expect("short WAV");
        let config = FfiItemConfig::for_test(&file.to_string_lossy());
        let item = AudioPlayerItem::new(FfiItemConfig {
            beat_grid: Some(source),
            ..config.clone()
        });
        let id = item.track_id();
        player.set_sync(true).expect("SYNC");
        if replacing {
            player
                .append(AudioPlayerItem::new(config))
                .expect("initial item");
            player
                .replace_item(0, Arc::clone(&item))
                .expect("replacement");
        } else {
            player.append(Arc::clone(&item)).expect("audio insertion");
        }
        hang_tick!(format!("waiting for grid refusal: {id:?}"));
        hang_park!(|budget| {
            wait_until_blocking(budget, "prepared-grid refusal", || {
                player
                    .sync_snapshot()
                    .tracks
                    .iter()
                    .any(|track| track.item == id && track.reason.is_some())
            })
            .expect("grid refusal arrives within the watchdog budget");
        });
        hang_reset!();
        assert!(!matches!(
            player
                .inner
                .queue
                .track(id)
                .expect("occurrence retained")
                .status,
            TrackStatus::Failed(_)
        ));
        let snapshot = player.sync_snapshot();
        assert!(snapshot.requested);
        let track = snapshot
            .tracks
            .iter()
            .find(|track| track.item == id)
            .expect("actual linked track");
        assert_eq!(track.status, FfiSyncStatus::Unsyncable);
        assert!(track.reason.is_some());
        if let Err(refusal) = item.beat_grid() {
            assert_eq!(track.reason.as_deref(), Some(refusal.to_string().as_str()));
        }
        player.remove(&item).expect("remove occurrence");
        assert!(player.items().is_empty());
    }

    #[kithara::test]
    fn crossfade_gains_sample_the_active_curve_between_endpoints() {
        crate::mock::offline();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("SDK player");
        player
            .set_crossfade_settings(FfiCrossfadeSettings {
                duration: FfiCrossfadeLength::Bars(2),
                curve: FfiCrossfadeCurve::Linear,
                depth: 1.0,
                position: 0.5,
            })
            .expect("linear profile");
        let start = player.crossfade_gains(0.0).expect("outgoing endpoint");
        let mid = player.crossfade_gains(0.5).expect("linear midpoint");
        let end = player.crossfade_gains(1.0).expect("incoming endpoint");
        assert_eq!((start.outgoing, start.incoming), (1.0, 0.0));
        assert!((mid.outgoing - 0.5).abs() < 1e-5 && (mid.incoming - 0.5).abs() < 1e-5);
        assert_eq!((end.outgoing, end.incoming), (0.0, 1.0));
        player
            .set_crossfade_settings(FfiCrossfadeSettings {
                duration: FfiCrossfadeLength::Bars(2),
                curve: FfiCrossfadeCurve::EqualPower,
                depth: 1.0,
                position: 0.5,
            })
            .expect("equal-power profile");
        let equal = player.crossfade_gains(0.5).expect("equal-power midpoint");
        let expected = std::f32::consts::FRAC_1_SQRT_2;
        assert!((equal.outgoing - expected).abs() < 1e-3);
        assert!((equal.incoming - expected).abs() < 1e-3);
        assert!(
            (equal
                .outgoing
                .mul_add(equal.outgoing, equal.incoming * equal.incoming)
                - 1.0)
                .abs()
                < 1e-3
        );
        for progress in [-0.01_f32, 1.01, f32::NAN, f32::INFINITY] {
            assert!(player.crossfade_gains(progress).is_err());
        }
    }

    type GridGate = Arc<Mutex<Option<oneshot::Receiver<()>>>>;

    fn render_sync_poll(cursor: &mut u64, cancel: &CancelToken) {
        let end = *cursor + 8 * RENDER_BLOCK;
        session::mock::render(*cursor..end, cancel).expect("render grid occurrences");
        *cursor = end;
    }

    async fn gated_grid(State(gate): State<GridGate>) -> String {
        let release = gate.lock().take();
        if let Some(release) = release {
            let _ = release.await;
        }
        VALID_GRID_JSON.to_owned()
    }

    #[kithara::test]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    fn waiting_refused_and_synchronized_states_identify_their_occurrences() {
        crate::mock::offline();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = Arc::new(Mutex::new(Some(release_rx)));
        let app = Router::new()
            .route("/gated.json", get(gated_grid))
            .route("/missing.json", get(|| async { StatusCode::NOT_FOUND }))
            .with_state(gate);
        let server = crate::FFI_RUNTIME.block_on(TestHttpServer::new(app));
        let file = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_441000()
            .path()
            .expect("ten-second WAV");
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("SDK player");
        player.set_sync(true).expect("SYNC");
        let gated_item = AudioPlayerItem::new(FfiItemConfig {
            beat_grid: Some(FfiBeatGridSource::Url {
                url: server.url("/gated.json").to_string(),
                format: FfiBeatGridFormat::BeatGridJson,
                headers: std::collections::HashMap::new(),
            }),
            ..FfiItemConfig::for_test(&file.to_string_lossy())
        });
        let refused_item = AudioPlayerItem::new(FfiItemConfig {
            beat_grid: Some(FfiBeatGridSource::Url {
                url: server.url("/missing.json").to_string(),
                format: FfiBeatGridFormat::BeatGridJson,
                headers: std::collections::HashMap::new(),
            }),
            ..FfiItemConfig::for_test(&file.to_string_lossy())
        });
        let gated_id = gated_item.track_id();
        let refused_id = refused_item.track_id();
        player
            .append(Arc::clone(&gated_item))
            .expect("gated insert");
        player
            .append(Arc::clone(&refused_item))
            .expect("refused insert");
        player
            .select(&gated_item, FfiTransition::Cut)
            .expect("select gated");
        player.play();
        let scope = CancelScope::new(None);
        let cancel = scope.token();
        let mut cursor = 0_u64;
        hang_tick!(format!(
            "waiting/refused: gated={gated_id:?} refused={refused_id:?}"
        ));
        hang_park!(|budget| {
            wait_until_blocking(budget, "waiting and refused occurrences", || {
                if cursor < TEN_SECOND_WAIT_CAP {
                    let end = (cursor + RENDER_BLOCK).min(TEN_SECOND_WAIT_CAP);
                    session::mock::render(cursor..end, &cancel).expect("render pending grid");
                    cursor = end;
                }
                let snapshot = player.sync_snapshot();
                let waiting = snapshot.tracks.iter().any(|track| {
                    track.item == gated_id
                        && track.status == FfiSyncStatus::WaitingForGrid
                        && track.reason.is_none()
                });
                let refused = snapshot.tracks.iter().any(|track| {
                    track.item == refused_id
                        && track.status == FfiSyncStatus::Unsyncable
                        && track.reason.is_some()
                });
                waiting && refused
            })
            .expect("waiting and refused states arrive within the watchdog budget");
        });
        hang_reset!();
        let _ = release_tx.send(());
        hang_tick!(format!("synchronized: gated={gated_id:?}"));
        hang_park!(|budget| {
            wait_until_blocking(budget, "gated occurrence synchronizes", || {
                render_sync_poll(&mut cursor, &cancel);
                let snapshot = player.sync_snapshot();
                let synchronized = snapshot.tracks.iter().any(|track| {
                    track.item == gated_id
                        && matches!(track.status, FfiSyncStatus::On | FfiSyncStatus::Correcting)
                        && track.reason.is_none()
                });
                let refused = snapshot.tracks.iter().any(|track| {
                    track.item == refused_id && track.status == FfiSyncStatus::Unsyncable
                });
                synchronized && refused
            })
            .expect("gated synchronizes while refused stays unsyncable");
        });
        hang_reset!();
    }

    #[kithara::test]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    fn two_occurrences_of_one_recording_keep_independent_grid_answers() {
        crate::mock::offline();
        let file = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_441000()
            .path()
            .expect("ten-second WAV");
        let url = file.to_string_lossy().into_owned();
        let first = AudioPlayerItem::new(FfiItemConfig {
            audio_id: Some(TrackId(42)),
            beat_grid: Some(FfiBeatGridSource::Json {
                value: VALID_GRID_JSON.to_owned(),
            }),
            ..FfiItemConfig::for_test(&url)
        });
        let second = AudioPlayerItem::new(FfiItemConfig {
            audio_id: Some(TrackId(42)),
            beat_grid: Some(FfiBeatGridSource::Json {
                value: "{}".to_owned(),
            }),
            ..FfiItemConfig::for_test(&url)
        });
        assert_ne!(first.track_id(), second.track_id());
        let first_id = first.track_id();
        let second_id = second.track_id();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("SDK player");
        player.set_sync(true).expect("SYNC");
        player.append(Arc::clone(&first)).expect("valid occurrence");
        player
            .append(Arc::clone(&second))
            .expect("invalid occurrence");
        player
            .select(&first, FfiTransition::Cut)
            .expect("select valid");
        player.play();
        let scope = CancelScope::new(None);
        let cancel = scope.token();
        let mut cursor = 0_u64;
        hang_tick!(format!(
            "independent grids: first={first_id:?} second={second_id:?}"
        ));
        hang_park!(|budget| {
            wait_until_blocking(budget, "independent occurrence grid answers", || {
                render_sync_poll(&mut cursor, &cancel);
                let snapshot = player.sync_snapshot();
                let synchronized = snapshot.tracks.iter().any(|track| {
                    track.item == first_id
                        && matches!(track.status, FfiSyncStatus::On | FfiSyncStatus::Correcting)
                        && track.reason.is_none()
                });
                let refused = snapshot.tracks.iter().any(|track| {
                    track.item == second_id
                        && track.status == FfiSyncStatus::Unsyncable
                        && track.reason.is_some()
                });
                synchronized && refused
            })
            .expect("each occurrence keeps its own grid answer");
        });
        hang_reset!();
    }
}
