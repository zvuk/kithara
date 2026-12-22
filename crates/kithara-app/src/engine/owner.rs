use arc_swap::ArcSwap;
use kithara::{
    assets::OfflinePinKey,
    host::{DeckId, HostSettingsControl, api::Tempo},
    platform::{
        sync::Arc,
        time::Duration,
        tokio::{
            sync::{
                mpsc::{self, UnboundedReceiver, error::TryRecvError},
                watch,
            },
            task,
        },
    },
    play::{OfflineDownloadManager, OfflinePinRequest},
    worker::{Worker, WorkerConfig},
};
use kithara_app_library::{Playable, ResolvedStream};
use kithara_config::ConfigOwner;
use tracing::{error, info};
use url::Url;

use super::{
    command::{AppCmd, Command, DeckCmd, Envelope, MixCmd},
    snapshot::{BroadcastPhase, EngineSnapshot, OfflinePinView},
};
use crate::{
    analysis::AnalysisHandle,
    broadcast::Broadcaster,
    config::AppConfig,
    deck::{DeckRecord, DeckSet, EqMode},
    master_outputs::MasterOutputsHandle,
    pools::AppPools,
    recording::{RecordingController, RecordingStopOutcome},
};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct Engine {
    config: AppConfig,
    offline: OfflineDownloadManager<AppPools>,
    output_devices: Vec<kithara::host::OutputDeviceInfo>,
    probe_output_devices: fn() -> Vec<kithara::host::OutputDeviceInfo>,
    analysis: AnalysisHandle,
    snapshots: Arc<ArcSwap<EngineSnapshot>>,
    snapshot_tx: watch::Sender<Arc<EngineSnapshot>>,
    broadcast: Broadcaster,
    master_outputs: MasterOutputsHandle,
    recording: RecordingController,
    session: DeckSet,
    eq_mode: EqMode,
    #[field(get = is_shut_down, vis = "pub(super)", copy)]
    has_shut_down: bool,
    drain: Option<UnboundedReceiver<Option<Duration>>>,
    recording_drain: Option<UnboundedReceiver<RecordingStopOutcome>>,
    applied_seq: u64,
    remote_seq: u64,
    accepted_tempo: Tempo,
}

impl Engine {
    pub(crate) fn new(
        session: DeckSet,
        config: AppConfig,
        broadcast: Broadcaster,
        snapshots: Arc<ArcSwap<EngineSnapshot>>,
        analysis: AnalysisHandle,
        probe_output_devices: fn() -> Vec<kithara::host::OutputDeviceInfo>,
    ) -> Self {
        let accepted_tempo = session.host().tempo();
        let event_bus = config.store.config().event_bus.clone().unwrap_or_default();
        let offline = OfflineDownloadManager::new(
            config.store.clone(),
            config.downloader.clone(),
            event_bus,
            &config.shutdown,
        );
        let eq_mode = EqMode::from(config.eq_bands);
        let (snapshot_tx, _) = watch::channel(snapshots.load_full());
        let recording = RecordingController::new(
            config.worker.pools().clone(),
            config
                .base_worker
                .clone()
                .unwrap_or_else(|| Worker::new(WorkerConfig::new())),
        );
        let engine = Self {
            accepted_tempo,
            output_devices: probe_output_devices(),
            probe_output_devices,
            broadcast,
            master_outputs: MasterOutputsHandle::default(),
            recording,
            analysis,
            config,
            offline,
            session,
            snapshots,
            snapshot_tx,
            eq_mode,
            has_shut_down: false,
            drain: None,
            recording_drain: None,
            applied_seq: 0,
            remote_seq: 0,
        };

        engine.publish();
        engine
    }

    pub(crate) fn apply(&mut self, envelope: Envelope) {
        match envelope.command {
            Command::Deck { deck, cmd } => self.apply_deck(deck, cmd),
            Command::Mix(cmd) => self.apply_mix(cmd),
            Command::LoadOntoDeck {
                deck,
                track,
                resolved,
            } => self.load(deck, &track, resolved),
            Command::App(cmd) => self.apply_app(cmd),
        }
        if envelope.seq > 0 {
            self.applied_seq = envelope.seq;
        } else {
            self.remote_seq = self.remote_seq.wrapping_add(1);
        }
    }

    fn apply_app(&mut self, cmd: AppCmd) {
        match cmd {
            AppCmd::SetOutputDevice(selection) => {
                if let Err(error) = self.session.host().set_output_device(selection) {
                    tracing::warn!(%error, "audio output selection failed");
                }
            }
            AppCmd::RefreshOutputDevices => self.output_devices = (self.probe_output_devices)(),
            AppCmd::SetEqMode(mode) => self.set_eq_mode(mode, true),
            AppCmd::ResetEqMode(mode) => self.set_eq_mode(mode, false),
            AppCmd::SetTempo(tempo) => self.set_tempo(tempo),
            AppCmd::StepTempo(steps) => self.step_tempo(steps),
            AppCmd::BroadcastToggle => self.change_broadcast(None),
            AppCmd::SetBroadcastBindMode(mode) => self.change_broadcast(Some(mode)),
            AppCmd::StartRecording => {
                self.recording
                    .start(self.session.host(), &mut self.master_outputs);
            }
            AppCmd::StopRecording => self.stop_recording(),
            AppCmd::CutRecording => self.recording.cut(),
            AppCmd::SetRecordingGain(gain) => self.recording.set_pre_gain(gain),
            AppCmd::ClearRecordingClip => self.recording.clear_clip(),
            AppCmd::PinOffline { source, variant } => self.pin_offline(source, variant),
            AppCmd::UnpinOffline { key } => self.unpin_offline(&key),
            AppCmd::Shutdown => self.shut_down(),
        }
    }

    fn pin_offline(&self, source: Url, variant: Option<String>) {
        let request = OfflinePinRequest { source, variant };
        if let Err(error) = self.offline.pin(request) {
            error!(%error, "offline pin failed");
        }
    }

    fn unpin_offline(&self, key: &OfflinePinKey) {
        let stopped = self.offline.unpin(key);
        task::spawn(async move {
            if let Err(error) = stopped.await {
                error!(%error, "offline unpin failed");
            }
        });
    }

    fn apply_deck(&mut self, id: DeckId, cmd: DeckCmd) {
        self.session.apply(id, cmd, self.eq_mode, &self.config);
    }

    fn apply_mix(&mut self, cmd: MixCmd) {
        let result = match cmd {
            MixCmd::Crossfader(position) => self.session.set_crossfader(position),
            MixCmd::CrossfadeDuration(length) => self.session.set_crossfade_duration(length),
            MixCmd::Gain(id, gain) => self.session.set_gain(id, gain),
            MixCmd::Fader(id, fader) => self.session.set_fader(id, fader),
            MixCmd::MasterVolume(volume) => self.session.set_master_volume(volume),
        };
        if let Err(error) = result {
            error!(?cmd, %error, "mix edit rejected");
        }
    }

    pub(super) fn cadence(&self) -> Duration {
        const ACTIVE: Duration = Duration::from_millis(16);
        const IDLE: Duration = Duration::from_millis(500);
        let playing = self.snapshots.load().decks.iter().any(|deck| deck.playing);
        if playing || self.broadcast.is_pending() || self.recording.is_active() {
            ACTIVE
        } else {
            IDLE
        }
    }

    fn complete_stop(&mut self, elapsed: Option<Duration>) {
        self.broadcast.complete_stop();
        if let Some(elapsed) = elapsed {
            info!(
                elapsed_ms = elapsed.as_secs_f64() * 1_000.0,
                "broadcast stopped"
            );
        }
    }

    fn finish_drain(&mut self) {
        let Some(drain) = self.drain.as_mut() else {
            return;
        };
        let elapsed = match drain.try_recv() {
            Err(TryRecvError::Empty) => return,
            Ok(elapsed) => elapsed,
            Err(TryRecvError::Disconnected) => None,
        };
        self.drain = None;
        self.complete_stop(elapsed);
    }

    fn finish_recording_drain(&mut self) {
        if let Some(drain) = self.recording_drain.as_mut() {
            match drain.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(outcome) => {
                    self.recording_drain = None;
                    self.recording.complete_stop(outcome);
                }
                Err(TryRecvError::Disconnected) => self.recording_drain = None,
            }
        }
    }

    fn load(&mut self, id: DeckId, track: &Playable, resolved: Option<ResolvedStream>) {
        let Some(record) = self.session.record_mut(id) else {
            return;
        };

        if let Err(e) = record.load(track, resolved, &self.config) {
            error!(deck = %id, error = %e, "load onto deck failed");
        }
    }

    pub(crate) fn publish(&self) {
        let snap = Arc::new(self.snapshot());
        self.snapshots.store(Arc::clone(&snap));
        let _ = self.snapshot_tx.send(snap);
    }

    pub(crate) fn set_snapshot_tx(&mut self, tx: watch::Sender<Arc<EngineSnapshot>>) {
        let _ = tx.send(self.snapshots.load_full());
        self.snapshot_tx = tx;
    }

    /// Applies a mode the session accepts. An ordinary change is recorded as a
    /// preference; the settings window's RESET puts the startup mode back and
    /// records nothing, because it has just cleared the preference.
    fn set_eq_mode(&mut self, mode: EqMode, record: bool) {
        if self.eq_mode != mode && self.session.set_eq_mode(self.eq_mode, mode) {
            self.eq_mode = mode;
            #[cfg(not(target_arch = "wasm32"))]
            if record {
                self.persist_eq_mode(mode);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn persist_eq_mode(&self, mode: EqMode) {
        let bands = mode.bands().len();
        let Some(preferences) = &self.config.preferences else {
            return;
        };
        match preferences.set("app.eq_bands", serde_yaml_ng::Value::from(bands)) {
            Ok(result) => {
                drop(task::spawn(async move {
                    match result.await {
                        Ok(Ok(_)) => {}
                        Ok(Err(error)) => error!(%error, "EQ preference write failed"),
                        Err(error) => error!(%error, "EQ preference writer stopped"),
                    }
                }));
            }
            Err(error) => error!(%error, "EQ preference write refused"),
        }
    }

    pub(super) async fn finish_preferences(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(preferences) = &self.config.preferences {
            preferences.flush().await;
        }
    }

    fn set_tempo(&mut self, tempo: Tempo) {
        match self.session.host().set_tempo(tempo) {
            Ok(()) => self.accepted_tempo = tempo,
            Err(error) => error!(?tempo, %error, "host tempo refused"),
        }
    }

    fn shut_down(&mut self) {
        if let Some(stop) = self.broadcast.shut_down(&mut self.master_outputs) {
            let elapsed = stop.drain();
            self.complete_stop(Some(elapsed));
        }
        if let Some(stop) = self.recording.stop(&mut self.master_outputs) {
            self.recording.complete_stop(stop.drain());
        }
        self.finish_recording_drain();
        self.master_outputs.detach(self.session.host());

        self.session.close();
        #[cfg(not(target_arch = "wasm32"))]
        if let Err(error) = self.config.worker.shutdown_and_join() {
            error!(%error, "playback worker shutdown failed");
        }
        self.has_shut_down = true;
    }

    fn snapshot(&self) -> EngineSnapshot {
        EngineSnapshot {
            output_device: self.session.host().output_device(),
            output_devices: self.output_devices.clone(),
            track_facts: Arc::clone(&self.analysis.track_facts()),
            decks: self
                .session
                .records()
                .iter()
                .map(DeckRecord::snapshot)
                .collect(),
            broadcast: BroadcastPhase::new(&self.broadcast),
            recording: self.recording.snapshot(),
            eq_mode: self.eq_mode,
            mix: *self.session.mix(),
            tempo: self.session.host().tempo(),
            offline: self.offline_projection(),
            applied_seq: self.applied_seq,
            remote_seq: self.remote_seq,
        }
    }

    fn offline_projection(&self) -> Vec<OfflinePinView> {
        self.offline
            .list()
            .into_iter()
            .map(|entry| {
                let status = self.offline.status(&entry.key);
                OfflinePinView { entry, status }
            })
            .collect()
    }

    fn step_tempo(&mut self, steps: f32) {
        const STEP_BPM: f64 = 0.1;

        let bpm = f64::from(steps).mul_add(STEP_BPM, f64::from(self.accepted_tempo));
        if let Ok(tempo) = Tempo::new(bpm) {
            self.set_tempo(tempo);
        }
    }

    fn stop_recording(&mut self) {
        let Some(stop) = self.recording.stop(&mut self.master_outputs) else {
            return;
        };
        let (done, drain) = mpsc::unbounded_channel();
        task::spawn(async move {
            let _ = done.send(stop.run().await);
        });
        self.recording_drain = Some(drain);
    }

    pub(crate) fn tick(&mut self) {
        self.master_outputs.drain_retired();
        self.broadcast
            .poll(self.session.host(), &mut self.master_outputs);
        self.finish_drain();
        self.recording.poll(&mut self.master_outputs);
        self.finish_recording_drain();

        for record in self.session.records() {
            record.refresh();
        }
    }

    fn change_broadcast(&mut self, mode: Option<crate::broadcast::BroadcastBindMode>) {
        let stop = match mode {
            Some(mode) => self.broadcast.set_bind_mode(&mut self.master_outputs, mode),
            None => self.broadcast.toggle(&mut self.master_outputs),
        };
        if let Some(stop) = stop {
            let (done, drain) = mpsc::unbounded_channel();
            task::spawn(async move {
                let _ = done.send(stop.run().await);
            });
            self.drain = Some(drain);
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.finish_recording_drain();
        if let Some(stop) = self.recording.stop(&mut self.master_outputs) {
            self.recording.complete_stop(stop.drain());
        }
        self.broadcast.release(&mut self.master_outputs);
    }
}

#[cfg(all(test, feature = "mock", feature = "gui"))]
pub(crate) mod mock {
    use kithara::{host::HostSettingsControl, output::RenderSink, signal::AudioSpec};

    use crate::gui::rig::Rig;

    pub(crate) fn host(rig: &mut Rig) -> &mut crate::pools::AppHost {
        crate::deck::mock::host(&mut rig.engine.session)
    }

    pub(crate) fn render(rig: &mut Rig, frames: u64) {
        render_into(rig, frames, &mut crate::mock::Discard);
    }

    /// Renders the rig's next `frames` into `sink` once its device is due.
    pub(crate) fn render_into<S: RenderSink>(rig: &mut Rig, frames: u64, sink: &mut S) {
        let host = crate::deck::mock::host(&mut rig.engine.session);
        let start = rig.rendered_frames;
        let end = start.checked_add(frames).expect("fixture frame range");
        if let Some(device) = &mut rig.device {
            device.wait(AudioSpec::stereo(host.sample_rate()), start);
        }
        let report = crate::mock::render_into(host, start..end, &rig.shutdown, sink)
            .expect("the offline app output renders");
        assert_eq!(report.frames, frames);
        rig.rendered_frames = end;
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use ::kithara::{
        assets::StorageBackend,
        platform::{CancelToken, time::Instant},
        play::OfflineDownloadStatus,
        queue::QueueControl,
    };
    use kithara_config::ConfigOwner;
    use kithara_test_utils::{kithara, off_thread::OffThread};
    use url::Url;

    use crate::{
        analysis::fixtures::tone_mp3,
        broadcast::BroadcastBindMode,
        engine::{AppCmd, BroadcastPhase, Command, DeckCmd, EngineSnapshot, Envelope},
        gui::rig::Rig,
        pools::AppStore,
        recording::RecordingPhase,
    };

    fn projects_owner(rig: &Rig) -> bool {
        let snapshot = rig.snapshots.load();
        let listed = rig.engine.offline.list();
        snapshot.offline.len() == listed.len()
            && snapshot
                .offline
                .iter()
                .zip(&listed)
                .all(|(projected, entry)| {
                    projected.entry == *entry
                        && projected.status == rig.engine.offline.status(&entry.key)
                })
    }

    fn close(rig: &mut Rig) {
        rig.close_window();
        let started = Instant::now();
        let applied = rig.pump();
        assert!(
            started.elapsed() < Rig::DEADLINE,
            "the teardown finishes within {:?}",
            Rig::DEADLINE
        );
        assert_eq!(applied.len(), 1, "closing the window queues one shutdown");
        assert!(
            rig.queues.iter().all(QueueControl::is_closed),
            "every deck left the host"
        );
        assert!(
            rig.deck_tokens.iter().all(CancelToken::is_cancelled),
            "the deck tasks are cancelled"
        );
        assert!(
            !rig.shutdown.is_cancelled(),
            "the app root is cancelled by the frontend after the engine reports"
        );
    }

    #[kithara::test(native, tokio)]
    async fn the_shutdown_command_takes_the_decks_off_the_host_and_cancels_their_tasks() {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");
        rig.call(close).await;
        rig.close().await;
    }

    #[cfg(feature = "broadcast")]
    #[kithara::test(native, tokio)]
    async fn closing_the_window_on_air_drains_the_broadcast_and_takes_the_decks_off(
        tone_mp3: String,
    ) {
        use ::kithara::ui::render::ControlAction;

        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::playback()))
            .await
            .expect("rig fixture is infallible");
        rig.call(move |rig| {
            rig.queues[0]
                .append(tone_mp3.as_str())
                .expect("deck A takes the track");
            rig.send("deck-a/play", ControlAction::Activate);
            rig.send("bar/broadcast", ControlAction::Activate);
            let applied = rig.pump();
            assert_eq!(applied.len(), 2, "play and the air toggle");
            assert_eq!(rig.applied_seq(), applied[1]);
            rig.until(
                "the broadcast goes on air",
                Rig::DEADLINE,
                |rig| {
                    rig.engine.tick();
                    rig.engine.publish();
                    rig.frame();
                },
                |rig| rig.flag("broadcast.on_air"),
            );

            close(rig);
            rig.frame();
            assert!(!rig.flag("broadcast.on_air"), "the broadcast is released");
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_seek_lands_on_the_duration_the_queue_knows_before_the_next_tick(tone_mp3: String) {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
            .await
            .expect("rig fixture is infallible");

        rig.call(move |rig| {
            let id = rig.queues[0]
                .append(tone_mp3.as_str())
                .expect("deck A takes the track");
            rig.queues[0]
                .select(id, ::kithara::queue::Transition::None)
                .expect("deck A loads the selected track while paused");

            let queue_tick = |rig: &mut Rig| {
                let _ = rig.queues[0].tick();
                crate::mock::render_rig(rig, 512);
            };

            rig.until(
                "the queue learns the duration",
                Rig::DEADLINE,
                queue_tick,
                |rig| rig.queues[0].duration_seconds().is_some(),
            );

            let duration = rig.queues[0]
                .duration_seconds()
                .expect("the queue knows the duration");

            let deck = rig.deck("a");
            rig.engine.apply(Envelope {
                command: Command::Deck {
                    deck,
                    cmd: DeckCmd::SeekFraction(0.9),
                },
                seq: 1,
            });

            rig.until(
                "the seek lands near the end of the track",
                Rig::DEADLINE,
                queue_tick,
                |rig| {
                    rig.queues[0]
                        .position_seconds()
                        .is_some_and(|position| position >= duration * 0.8)
                },
            );
        })
        .await;

        rig.close().await;
    }

    #[kithara::test(native)]
    fn offline_fixture_uses_deterministic_output_inventory_without_hardware_enumeration() {
        let mut rig = Rig::offline();
        assert!(rig.snapshots.load().output_devices.is_empty());

        rig.engine.apply(Envelope {
            command: Command::App(AppCmd::RefreshOutputDevices),
            seq: 1,
        });
        rig.engine.publish();
        assert!(rig.snapshots.load().output_devices.is_empty());
    }

    #[kithara::test(native)]
    fn a_rung_picked_on_a_deck_without_a_ladder_publishes_the_ladder_mode() {
        let mut rig = Rig::offline();
        let deck = rig.deck("a");

        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck,
                cmd: DeckCmd::SetQuality {
                    track: ::kithara::events::TrackId::allocate(),
                    variant: Some(1),
                    resolved: None,
                },
            },
            seq: 1,
        });
        rig.engine.publish();

        let published = rig.snapshots.load();
        let stream = &published.deck(deck).expect("deck A").stream;
        assert_eq!(
            (stream.selected, stream.is_auto),
            (None, true),
            "a deck with no ladder shows no pinned rung"
        );
    }

    #[kithara::test(native, tokio)]
    async fn pin_offline_projects_the_owner_record_and_unpin_clears_it() {
        let rig = OffThread::spawn("engine", || {
            let directory = tempfile::tempdir().expect("offline pin directory");
            let root = directory.path().to_path_buf();
            let rig = Rig::offline_with(move |config| {
                let pools = config.store.config().pools.clone();
                let cancel = config.shutdown.child();
                config.store = AppStore::builder(pools)
                    .backend(StorageBackend::Disk { root })
                    .cancel(cancel)
                    .build();
            });
            Ok::<_, Infallible>((directory, rig))
        })
        .await
        .expect("rig fixture is infallible");

        rig.call(|held| {
            let _directory = &held.0;
            let rig = &mut held.1;
            let source = Url::parse("https://example.test/offline.mp3").expect("fixture url");
            rig.engine.apply(Envelope {
                command: Command::App(AppCmd::PinOffline {
                    source,
                    variant: Some("hq".to_owned()),
                }),
                seq: 1,
            });
            rig.engine.publish();
            assert!(
                rig.snapshots
                    .load()
                    .offline
                    .iter()
                    .any(|projected| { projected.entry.key.variant.as_deref() == Some("hq") }),
                "pin admission is projected before the next command"
            );

            rig.until(
                "the snapshot projects the pinned record",
                Rig::DEADLINE,
                |_| {},
                |rig| {
                    projects_owner(rig)
                        && rig.snapshots.load().offline.iter().any(|projected| {
                            projected.entry.key.variant.as_deref() == Some("hq")
                                && !matches!(projected.status, OfflineDownloadStatus::NotPinned)
                        })
                },
            );

            let key = rig
                .snapshots
                .load()
                .offline
                .iter()
                .find(|projected| projected.entry.key.variant.as_deref() == Some("hq"))
                .expect("the pinned record is projected")
                .entry
                .key
                .clone();
            rig.engine.apply(Envelope {
                command: Command::App(AppCmd::UnpinOffline { key: key.clone() }),
                seq: 2,
            });
            rig.engine.publish();
            assert!(
                projects_owner(rig),
                "unpin does not clear a snapshot copy ahead of the manager"
            );

            rig.until(
                "unpin drops the record from the snapshot",
                Rig::DEADLINE,
                |_| {},
                |rig| {
                    projects_owner(rig)
                        && rig
                            .engine
                            .offline
                            .list()
                            .iter()
                            .all(|entry| entry.key != key)
                        && matches!(
                            rig.engine.offline.status(&key),
                            OfflineDownloadStatus::NotPinned
                        )
                },
            );
        })
        .await;

        rig.close().await;
    }

    #[kithara::test(native)]
    fn recording_and_broadcast_commands_project_into_engine_snapshot() {
        let unpublished = EngineSnapshot::unpublished();
        assert_eq!(unpublished.recording, RecordingPhase::default());
        assert_eq!(unpublished.broadcast, BroadcastPhase::default());

        let mut rig = Rig::offline();
        assert_eq!(
            rig.snapshots.load().broadcast.bind_mode,
            BroadcastBindMode::Loopback
        );
        for (seq, command) in [
            (1, AppCmd::SetBroadcastBindMode(BroadcastBindMode::Lan)),
            (2, AppCmd::SetRecordingGain(0.5)),
            (3, AppCmd::ClearRecordingClip),
        ] {
            rig.engine.apply(Envelope {
                command: Command::App(command),
                seq,
            });
        }
        rig.engine.publish();
        let snapshot = rig.snapshots.load();
        assert_eq!(snapshot.broadcast.bind_mode, BroadcastBindMode::Lan);
        assert!(snapshot.broadcast.qr_ascii.is_empty());
        assert!((snapshot.recording.pre_gain - 0.5).abs() < f32::EPSILON);
        assert!(!snapshot.recording.clipped && !snapshot.recording.is_recording);
    }
}
