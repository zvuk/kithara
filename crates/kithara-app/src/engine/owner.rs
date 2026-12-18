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
        let recording = RecordingController::new(
            config.worker.pools().clone(),
            config
                .base_worker
                .clone()
                .unwrap_or_else(|| Worker::new(WorkerConfig::new())),
        );
        let (snapshot_tx, _) = watch::channel(snapshots.load_full());
