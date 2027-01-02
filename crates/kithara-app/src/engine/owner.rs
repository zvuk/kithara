use std::future::Future;

use arc_swap::ArcSwap;
use kithara::{
    host::{DeckId, HostSettingsChange, HostSettingsControl, OutputDeviceInfo, api::Tempo},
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
    play::{DeckMixSettingsChange, OfflineDownloadManager, OfflinePinRequest},
    worker::{Worker, WorkerConfig},
};
use kithara_command::{Seq, When};
use kithara_config::{ConfigOwner, Configure};
use remote::RemoteSeq;
use tracing::{error, info};

use super::{
    command::{AppCmd, Command, Envelope, MixCmd},
    snapshot::{BroadcastPhase, EngineSnapshot, OfflinePinView},
};
use crate::{
    analysis::AnalysisHandle,
    broadcast::Broadcaster,
    config::AppConfig,
    deck::{DeckRecord, DeckSet, EqMode},
    master_outputs::MasterOutputsHandle,
    pools::{AppPools, AppQueueSnapshot},
    recording::{RecordingController, RecordingStopOutcome},
    signal::SignalOutputContext,
};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct Engine {
    config: AppConfig,
    offline: OfflineDownloadManager<AppPools>,
    output_devices: Vec<OutputDeviceInfo>,
    probe_output_devices: fn() -> Vec<OutputDeviceInfo>,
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
    remote_seq: RemoteSeq,
    accepted_tempo: Tempo,
    /// The deepest limiter reduction of the last tick, in positive decibels.
    limiter_reduction: f32,
    unsettled: Vec<(u64, Option<DeckId>, Seq)>,
}

impl Engine {
    pub(crate) fn new(
        session: DeckSet,
        config: AppConfig,
        broadcast: Broadcaster,
        snapshots: Arc<ArcSwap<EngineSnapshot>>,
        analysis: AnalysisHandle,
        probe_output_devices: fn() -> Vec<OutputDeviceInfo>,
    ) -> Self {
        let accepted_tempo = session.host().tempo();
        let worker = config
            .base_worker
            .clone()
            .unwrap_or_else(|| Worker::new(WorkerConfig::new()));
        let mut engine = Self {
            accepted_tempo,
            limiter_reduction: 0.0,
            unsettled: Vec::new(),
            output_devices: probe_output_devices(),
            probe_output_devices,
            broadcast,
            master_outputs: MasterOutputsHandle::default(),
            recording: RecordingController::new(
                config.worker.pools().clone(),
                worker,
                config.recording_split_frames,
            ),
            analysis,
            offline: OfflineDownloadManager::new(
                config.store.clone(),
                config.downloader.clone(),
                config.store.config().event_bus.clone().unwrap_or_default(),
                &config.shutdown,
            ),
            eq_mode: EqMode::from(config.eq_bands),
            config,
            session,
            snapshot_tx: watch::channel(snapshots.load_full()).0,
            snapshots,
            has_shut_down: false,
            drain: None,
            recording_drain: None,
            applied_seq: 0,
            remote_seq: RemoteSeq::default(),
        };

        engine.publish();
        engine
    }

    pub(crate) fn apply(&mut self, envelope: Envelope) {
        match envelope.command {
            Command::Deck { deck, cmd } => {
                self.session.apply(deck, cmd, self.eq_mode, &self.config);
            }
            Command::Mix(cmd) => self.apply_mix(cmd, envelope.seq),
            Command::LoadOntoDeck {
                deck,
                track,
                resolved,
            } => {
                if let Some(record) = self.session.record_mut(deck)
                    && let Err(e) = record.load(&track, resolved, &self.config)
                {
                    error!(deck = %deck, error = %e, "load onto deck failed");
                }
            }
            Command::App(cmd) => self.apply_app(cmd, envelope.seq),
        }
        remote::record_seq(&mut self.applied_seq, &mut self.remote_seq, envelope.seq);
    }

    fn apply_app(&mut self, cmd: AppCmd, seq: u64) {
        match cmd {
            AppCmd::SetOutputDevice(s) => {
                if let Err(error) = self.session.host().set_output_device(s) {
                    tracing::warn!(%error, "audio output selection failed");
                }
            }
            AppCmd::RefreshOutputDevices => self.output_devices = (self.probe_output_devices)(),
            AppCmd::SetEqMode(mode) => self.set_eq_mode(mode, true),
            AppCmd::ResetEqMode(mode) => self.set_eq_mode(mode, false),
            AppCmd::Configure(change) => self.configure(change, seq),
            AppCmd::Fx(changes) => match self.session.host().fx(When::Next, changes.clone()) {
                Ok(admitted) => self
                    .unsettled
                    .extend(admitted.map(|edit| (seq, None, edit))),
                Err(error) => error!(?changes, %error, "FX slot edit refused"),
            },
            AppCmd::StepTempo(steps) => {
                const STEP_BPM: f64 = 0.1;
                let bpm = f64::from(steps).mul_add(STEP_BPM, f64::from(self.accepted_tempo));
                if let Ok(tempo) = Tempo::new(bpm) {
                    self.configure(HostSettingsChange::Tempo(tempo), seq);
                }
            }
            AppCmd::BroadcastToggle => self.change_broadcast(None),
            AppCmd::SetBroadcastBindMode(mode) => self.change_broadcast(Some(mode)),
            AppCmd::StartRecording => {
                _ = self
                    .recording
                    .start(self.session.host(), &mut self.master_outputs);
            }
            AppCmd::StopRecording => {
                if let Some(stop) = self.recording.stop(&mut self.master_outputs) {
                    self.recording_drain = Some(spawn_stop(stop.run()));
                }
            }
            AppCmd::CutRecording => self.recording.cut(),
            AppCmd::SetRecordingGain(gain) => self.recording.set_pre_gain(gain),
            AppCmd::ClearRecordingClip => self.recording.clear_clip(),
            AppCmd::PinOffline { source, variant } => {
                if let Err(error) = self.offline.pin(OfflinePinRequest { source, variant }) {
                    error!(%error, "offline pin failed");
                }
            }
            AppCmd::UnpinOffline { key } => {
                let stopped = self.offline.unpin(&key);
                task::spawn(async move {
                    if let Err(error) = stopped.await {
                        error!(%error, "offline unpin failed");
                    }
                });
            }
            AppCmd::Shutdown => self.shut_down(),
        }
    }

    fn apply_mix(&mut self, cmd: MixCmd, seq: u64) {
        if let Err(error) = match cmd {
            MixCmd::Crossfader(position) => self.session.set_crossfader(position),
            MixCmd::CrossfadeDuration(length) => self.session.set_crossfade_duration(length),
            MixCmd::Gain(id, gain) => self.session.set_gain(id, gain),
            MixCmd::Fader(id, fader) => self.session.set_fader(id, fader),
            MixCmd::Route {
                deck,
                unit,
                amount,
                zero_position,
            } => {
                let Some(record) = self.session.record_mut(deck) else {
                    return;
                };
                record.route(unit, amount, zero_position).map(|admitted| {
                    self.unsettled
                        .extend(admitted.map(|edit| (seq, Some(deck), edit)));
                })
            }
            MixCmd::Filter(deck, knob) => {
                let Some(record) = self.session.record_mut(deck) else {
                    return;
                };
                record
                    .queue()
                    .mix(When::Next, DeckMixSettingsChange::Filter(knob))
                    .map(|admitted| {
                        self.unsettled
                            .extend(admitted.map(|edit| (seq, Some(deck), edit)));
                    })
            }
            MixCmd::MasterVolume(volume) => {
                self.configure(HostSettingsChange::MasterVolume(volume), seq);
                Ok(())
            }
        } {
            error!(?cmd, %error, "mix edit rejected");
        }
    }

    pub(super) fn cadence(&self) -> Duration {
        const ACTIVE: Duration = Duration::from_millis(16);
        const IDLE: Duration = Duration::from_millis(500);
        let active = self.snapshots.load().decks.iter().any(|d| d.playing)
            || self.broadcast.is_pending()
            || self.recording.is_active();
        if active { ACTIVE } else { IDLE }
    }

    fn change_broadcast(&mut self, mode: Option<crate::broadcast::BroadcastBindMode>) {
        let stop = match mode {
            Some(m) => self.broadcast.set_bind_mode(&mut self.master_outputs, m),
            None => self.broadcast.toggle(&mut self.master_outputs),
        };
        if let Some(stop) = stop {
            self.drain = Some(spawn_stop(stop.run()));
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

    fn configure(&mut self, change: HostSettingsChange, seq: u64) {
        match self.session.host().configure(change, When::Next) {
            Ok(admitted) => self
                .unsettled
                .extend(admitted.map(|edit| (seq, None, edit))),
            Err(error) => {
                error!(?change, %error, "host setting refused");
                return;
            }
        }
        if let HostSettingsChange::Tempo(tempo) = change {
            self.accepted_tempo = tempo;
        }
    }

    pub(super) async fn finish_preferences(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(preferences) = &self.config.preferences {
            preferences.flush().await;
        }
    }

    fn finish_recording_drain(&mut self) {
        if let Some(Some(outcome)) = poll_drain(&mut self.recording_drain) {
            self.recording.complete_stop(outcome);
        }
    }

    pub(crate) fn publish(&mut self) {
        let snap = Arc::new(self.snapshot());
        self.snapshots.store(Arc::clone(&snap));
        let _ = self.snapshot_tx.send(snap);
    }

    /// Applies `mode` if accepted, persisting ordinary changes.
    fn set_eq_mode(&mut self, mode: EqMode, record: bool) {
        if self.eq_mode != mode && self.session.set_eq_mode(self.eq_mode, mode) {
            self.eq_mode = mode;
            if record {
                remote::persist_eq_mode(&self.config, mode);
            }
        }
    }

    fn shut_down(&mut self) {
        if let Some(stop) = self.broadcast.shut_down(&mut self.master_outputs) {
            self.complete_stop(Some(stop.drain()));
        }
        self.stop_recording_sync();
        self.master_outputs.detach(self.session.host());
        self.session.close();
        #[cfg(not(target_arch = "wasm32"))]
        if let Err(error) = self.config.worker.shutdown_and_join() {
            error!(%error, "playback worker shutdown failed");
        }
        self.has_shut_down = true;
    }

    /// Reads the engine; a limiter switched off drops the sample taken before.
    fn snapshot(&mut self) -> EngineSnapshot {
        let deck_views: Vec<_> = self
            .session
            .records()
            .iter()
            .map(|record| (record.id(), record.queue().snapshot()))
            .collect();
        self.snapshot_from(&deck_views)
    }

    pub(crate) fn snapshot_from(
        &mut self,
        deck_views: &[(DeckId, Arc<AppQueueSnapshot>)],
    ) -> EngineSnapshot {
        let wb = self.config.warp.backend();
        let (unsettled, host_settings, output_device, rate, fx) = {
            let h = self.session.host();
            (
                h.unsettled(),
                h.settings(),
                h.output_device(),
                h.output_sample_rate(),
                h.fx_snapshot(),
            )
        };
        self.unsettled.retain(|(_, deck, edit)| {
            deck.map_or_else(
                || unsettled.contains(edit),
                |id| {
                    deck_views
                        .iter()
                        .find(|(deck_id, _)| *deck_id == id)
                        .is_some_and(|(_, view)| view.edit_pending(*edit))
                },
            )
        });
        if !host_settings.limiter_enabled() {
            self.limiter_reduction = 0.0;
        }
        let mut sig_out = SignalOutputContext::new(&output_device, rate, wb);
        sig_out.limiter_active = self.limiter_reduction > 0.0;
        let decks = self.session.snapshots(deck_views, &sig_out);
        EngineSnapshot {
            output_device,
            host_settings,
            fx,
            decks,
            output_devices: self.output_devices.clone(),
            track_facts: Arc::clone(&self.analysis.track_facts()),
            broadcast: BroadcastPhase::new(&self.broadcast),
            recording: self.recording.snapshot(),
            eq_mode: self.eq_mode,
            mix: *self.session.mix(),
            output_rate: rate.output(),
            limiter_reduction: self.limiter_reduction,
            offline: self
                .offline
                .list()
                .into_iter()
                .map(|entry| OfflinePinView {
                    status: self.offline.status(&entry.key),
                    entry,
                })
                .collect(),
            applied_seq: self.applied_seq,
            unsettled: self.unsettled.iter().map(|(seq, _, _)| *seq).collect(),
            #[cfg(not(target_arch = "wasm32"))]
            remote_seq: self.remote_seq,
        }
    }

    fn stop_recording_sync(&mut self) {
        if let Some(stop) = self.recording.stop(&mut self.master_outputs) {
            self.recording.complete_stop(stop.drain());
        }
        self.finish_recording_drain();
    }

    pub(crate) fn tick(&mut self) {
        self.master_outputs.drain_retired();
        self.broadcast
            .poll(self.session.host(), &mut self.master_outputs);
        if let Some(elapsed) = poll_drain(&mut self.drain) {
            self.complete_stop(elapsed.flatten());
        }
        self.recording.poll(&mut self.master_outputs);
        self.finish_recording_drain();
        self.session.records().iter().for_each(DeckRecord::refresh);
        self.limiter_reduction = self.session.host().take_limiter_reduction();
    }
}

fn poll_drain<T>(slot: &mut Option<UnboundedReceiver<T>>) -> Option<Option<T>> {
    match slot.as_mut()?.try_recv() {
        Err(TryRecvError::Empty) => None,
        res => {
            *slot = None;
            Some(res.ok())
        }
    }
}

fn spawn_stop<T: Send + 'static>(
    fut: impl Future<Output = T> + Send + 'static,
) -> UnboundedReceiver<T> {
    let (done, drain) = mpsc::unbounded_channel();
    task::spawn(async move {
        let _ = done.send(fut.await);
    });
    drain
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_recording_sync();
        self.broadcast.release(&mut self.master_outputs);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Engine {
    pub(crate) fn set_snapshot_tx(&mut self, tx: watch::Sender<Arc<EngineSnapshot>>) {
        let _ = tx.send(self.snapshots.load_full());
        self.snapshot_tx = tx;
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod remote {
    use super::{AppConfig, EqMode, error, task};

    pub(super) type RemoteSeq = u64;

    pub(super) fn persist_eq_mode(config: &AppConfig, mode: EqMode) {
        let Some(preferences) = &config.preferences else {
            return;
        };
        let val = serde_yaml_ng::Value::from(mode.bands().len());
        match preferences.set("app.eq_bands", val) {
            Ok(result) => drop(task::spawn(async move {
                match result.await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => error!(%error, "EQ preference write failed"),
                    Err(error) => error!(%error, "EQ preference writer stopped"),
                }
            })),
            Err(error) => error!(%error, "EQ preference write refused"),
        }
    }

    pub(super) fn record_seq(applied: &mut u64, remote: &mut RemoteSeq, seq: u64) {
        match seq {
            0 => *remote = remote.wrapping_add(1),
            seq => *applied = seq,
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod remote {
    use super::{AppConfig, EqMode};

    pub(super) type RemoteSeq = ();

    pub(super) fn persist_eq_mode(_: &AppConfig, _: EqMode) {}

    pub(super) fn record_seq(applied: &mut u64, _: &mut RemoteSeq, seq: u64) {
        *applied = seq;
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
        effects::Ceiling,
        host::{HostSettingsChange, HostSettingsControl},
        platform::{CancelToken, time::Instant},
        play::{
            CrossfadeLength::Seconds, CrossfadeSettings, OfflineDownloadStatus,
            SignalPathStage::DynamicsAndMix,
        },
        queue::{QueueControl, Transition},
    };
    use kithara_config::ConfigOwner;
    use kithara_test_utils::{kithara, off_thread::OffThread};
    use url::Url;

    use crate::{
        analysis::fixtures::{constant_fifth_wav, long_wav, tone_mp3},
        broadcast::BroadcastBindMode,
        engine::{AppCmd, BroadcastPhase, Command, DeckCmd, EngineSnapshot, Envelope},
        gui::rig::Rig,
        pools::AppStore,
        recording::RecordingPhase,
        signal::{StageStatus, VerdictKind},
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

    #[kithara::test(native, tokio, cfg(feature = "broadcast"))]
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
            rig.send("bar/menu/cast", ControlAction::Activate);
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
                .select(id, Transition::None)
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
            let ::kithara::queue::QueueCommand::SeekTrack {
                item,
                signal_origin,
                segment,
                to,
            } = rig.queues[0]
                .snapshot()
                .seek_command(duration * 0.9)
                .expect("bound seek on loaded track")
            else {
                panic!("expected SeekTrack on loaded track");
            };

            let deck = rig.deck("a");
            rig.engine.apply(Envelope {
                command: Command::Deck {
                    deck,
                    cmd: DeckCmd::SeekTrack {
                        item,
                        signal_origin,
                        segment,
                        to,
                    },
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
        assert_eq!(snapshot.recording.peaks, [0.0; 2]);
    }

    #[kithara::test(native, tokio)]
    async fn both_decks_report_the_same_limiter_interval(constant_fifth_wav: String) {
        let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::playback()))
            .await
            .expect("rig fixture is infallible");
        rig.call(move |rig| {
            rig.engine.tick();
            assert_eq!(rig.engine.limiter_reduction, 0.0);
            rig.engine
                .session
                .host()
                .set_limiter_ceiling(Ceiling::MIN)
                .expect("ceiling");
            for queue in &rig.queues {
                let id = queue.append(constant_fifth_wav.as_str()).expect("append");
                queue.select(id, Transition::None).expect("select");
                queue.play();
            }
            let flags = |r: &Rig| {
                let snapshot = r.snapshots.load();
                [0, 1].map(|i| {
                    let path = snapshot.decks[i].signal_path.as_ref()?;
                    path.stages.iter().find_map(|stage| match stage {
                        DynamicsAndMix { limiter_active, .. } => Some(*limiter_active),
                        _ => None,
                    })
                })
            };
            rig.until(
                "both decks report reduction",
                Rig::DEADLINE,
                |_| {},
                |r| flags(r) == [Some(true), Some(true)],
            );
            let published = |r: &mut Rig| {
                r.engine.publish();
                (r.engine.limiter_reduction, flags(r))
            };
            let active = [Some(true), Some(true)];
            let idle = (0.0, [Some(false), Some(false)]);
            let peak = rig.engine.limiter_reduction;
            assert!(peak > 0.0);
            assert_eq!(
                published(rig),
                (peak, active),
                "a command publication between ticks keeps the sample"
            );

            let switch = |rig: &mut Rig, enabled, seq| {
                rig.engine.apply(Envelope {
                    command: Command::App(AppCmd::Configure(HostSettingsChange::LimiterEnabled(
                        enabled,
                    ))),
                    seq,
                });
                crate::mock::render_rig(rig, 4 * u64::from(Rig::DEVICE_BLOCK_FRAMES.get()));
                assert_eq!(rig.engine.session.host().limiter_enabled(), enabled);
            };
            switch(rig, false, 1);
            assert_eq!(published(rig), idle, "bypass drops the sample");
            switch(rig, true, 2);
            assert_eq!(published(rig), idle, "the old peak does not return");

            rig.engine.tick();
            assert_eq!(published(rig).1, active, "the interval after bypass");
            rig.engine.tick();
            assert_eq!(published(rig), idle, "no new audio rendered");
            close(rig);
        })
        .await;
        rig.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn signal_path_tracks_open_and_crossfade(tone_mp3: String, long_wav: String) {
        const DYN: usize = 4;
        const EQ_DB: f32 = 3.0;
        const SECS: f32 = 0.25;
        let mk = || Ok::<_, Infallible>(Rig::playback());
        let rig = OffThread::spawn("engine", mk).await.expect("rig");
        rig.call(move |rig| {
            let id1 = rig.queues[0].append(long_wav.as_str()).expect("append");
            let step = |r: &mut Rig| drop(r.queues[0].tick());
            let idx0 = |r: &mut Rig| r.snapshots.load().decks[0].current_track_index == Some(0);
            rig.until("preview", Rig::DEADLINE, step, idx0);
            assert!(rig.snapshots.load().decks[0].signal_path.is_none());
            let xf = CrossfadeSettings {
                duration: Seconds(SECS),
                ..CrossfadeSettings::default()
            };
            rig.queues[0].set_crossfade_settings(xf).expect("cfg");
            rig.queues[0]
                .step_pitch(::kithara::play::PitchStep::ToggleKeylock)
                .expect("unlock");
            let sel = |r: &Rig, id, t| r.queues[0].select(id, t).expect("sel");
            sel(rig, id1, Transition::None);
            rig.queues[0].play();
            let verd = |r: &Rig| r.snapshots.load().decks[0].signal_path_view.verdict;
            rig.until("play", Rig::DEADLINE, step, |r| {
                verd(r) == VerdictKind::Shared
            });
            let (deck, mut seq) = (rig.deck("a"), 0);
            let mut set_eq = |r: &mut Rig, db| {
                seq += 1;
                let cmd = DeckCmd::SetEqGain {
                    layout: r.engine.eq_mode,
                    band: 0,
                    gain: ::kithara::effects::GainDb::from(db),
                };
                let command = Command::Deck { deck, cmd };
                r.engine.apply(Envelope { command, seq });
            };
            set_eq(rig, EQ_DB);
            rig.engine.publish();
            assert_eq!(verd(rig), VerdictKind::Shared);
            rig.until("eq_on", Rig::DEADLINE, step, |r| {
                verd(r) == VerdictKind::Altered
            });
            set_eq(rig, 0.0);
            rig.until("eq_off", Rig::DEADLINE, step, |r| {
                verd(r) == VerdictKind::Shared
            });
            let id2 = rig.queues[0].append(tone_mp3.as_str()).expect("append2");
            sel(rig, id2, Transition::Crossfade);
            let ds = |r: &Rig| r.snapshots.load().decks[0].signal_path_view.stages[DYN].clone();
            rig.until("xfade_on", Rig::DEADLINE, step, |r| {
                ds(r).status == StageStatus::Active
            });
            assert_eq!(ds(rig).detail, "Crossfade active");
            rig.until("xfade_off", Rig::DEADLINE, step, |r| {
                ds(r).status == StageStatus::Unverified
            });
            sel(rig, id1, Transition::Crossfade);
            rig.until("xf2_on", Rig::DEADLINE, step, |r| {
                ds(r).status == StageStatus::Active
            });
            sel(rig, id2, Transition::None);
            rig.until("xf2_cut", Rig::DEADLINE, step, |r| {
                ds(r).status == StageStatus::Unverified
            });
            close(rig);
        })
        .await;
        rig.close().await;
    }
}
