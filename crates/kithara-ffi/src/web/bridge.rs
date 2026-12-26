use std::cell::RefCell;

use kithara::{
    host::{
        DEFAULT_MAX_SAMPLE_RATE, Host, HostConfig, HostSettings, production_fx_rack,
        production_master_fx, wasm,
    },
    platform::{
        sync::{Arc, Mutex, OnceLock},
        thread,
        tokio::sync::mpsc::{UnboundedSender, unbounded_channel},
    },
    play::{PlayError, ResourcePrep, wasm as play_wasm},
    queue::{Queue, QueueCommand, QueueConfig, QueueError, TrackId},
};
use kithara_command::Ticket;
use wasm_bindgen::JsValue;

use crate::{
    item::AudioPlayerItem,
    pools::{FfiPools, FfiQueueControl, FfiTrackSource, Pools, build as build_pools},
    types::{FfiError, FfiKeyRule},
    web::{analysis::AnalysisRequest, resources::ResourceBuilder},
};

pub(crate) type WebHost = Host<FfiPools>;
pub(in crate::web) type WebQueue = Queue<FfiPools>;

struct HostChannel {
    host: WebHost,
    receiver: wasm::HostReceiver<FfiPools>,
    sender: wasm::HostSender<FfiPools>,
    pools: Pools,
}

thread_local! {
    static CHANNEL: RefCell<Option<HostChannel>> = const { RefCell::new(None) };
}

fn ensure_host_channel() -> Result<(wasm::HostSender<FfiPools>, Pools), JsValue> {
    if let Some(channel) = CHANNEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|channel| (channel.sender.clone(), channel.pools.clone()))
    }) {
        return Ok(channel);
    }

    let pools = build_pools()
        .map_err(|error| JsValue::from_str(&format!("pool construction failed: {error}")))?;
    let rate = HostSettings::default().sample_rate();
    let host_cfg = HostConfig::builder(pools.clone())
        .fx_rack(production_fx_rack(rate, DEFAULT_MAX_SAMPLE_RATE))
        .master_fx(production_master_fx())
        .build();
    let host = WebHost::new(host_cfg)
        .map_err(|error| JsValue::from_str(&format!("host construction failed: {error}")))?;
    let (sender, receiver) = wasm::worker_host_channel(&host)
        .map_err(|error| JsValue::from_str(&format!("host channel failed: {error}")))?;
    play_wasm::spawn_webcodecs_probe(pools.clone());
    CHANNEL.with(|slot| {
        *slot.borrow_mut() = Some(HostChannel {
            receiver,
            host,
            pools: pools.clone(),
            sender: sender.clone(),
        })
    });
    Ok((sender, pools))
}

pub(crate) fn initialize() -> Result<(), JsValue> {
    ensure_host_channel().map(drop)
}

/// The local dispatcher drains the postbox on the browser main thread.
pub(crate) fn with_session<R>(
    apply: impl FnOnce(&WebHost) -> Result<R, PlayError>,
) -> Result<R, PlayError> {
    thread::assert_main_thread(concat!(module_path!(), "::with_session"));
    CHANNEL.with(|slot| {
        let channel = slot.borrow();
        let channel = channel.as_ref().ok_or(PlayError::SessionGone {
            reason: "web audio Host is unavailable",
        })?;
        apply(&channel.host)
    })
}

pub(crate) fn tick_and_poll() {
    thread::assert_main_thread(concat!(module_path!(), "::tick_and_poll"));
    CHANNEL.with(|slot| {
        if let Some(channel) = slot.borrow().as_ref() {
            wasm::tick_and_poll(&channel.receiver);
        }
    });
}

struct Engine {
    resources: Mutex<ResourceBuilder>,
    analysis: UnboundedSender<AnalysisRequest>,
}

/// Main-thread endpoint to the Queue's sole postbox and published view.
#[derive(Default)]
pub(crate) struct QueueBridge {
    pub(in crate::web) queue: Arc<OnceLock<FfiQueueControl>>,
    engine: OnceLock<Engine>,
}

impl QueueBridge {
    pub(in crate::web) fn analysis_request(
        &self,
        id: TrackId,
    ) -> Result<(UnboundedSender<AnalysisRequest>, AnalysisRequest), FfiError> {
        let engine = self.engine()?;
        Ok((
            engine.analysis.clone(),
            AnalysisRequest {
                id,
                request_id: crate::web::interop::next_request_id(),
                resources: engine.resources.lock().clone(),
            },
        ))
    }

    fn engine(&self) -> Result<&Engine, FfiError> {
        thread::assert_main_thread(concat!(module_path!(), "::engine"));
        if let Some(engine) = self.engine.get() {
            return Ok(engine);
        }
        let (host_sender, pools) = ensure_host_channel().map_err(|error| FfiError::Internal {
            description: error
                .as_string()
                .unwrap_or_else(|| "host construction failed".into()),
        })?;
        let resources = ResourceBuilder::new(pools.clone());
        let queue = WebQueue::new(
            QueueConfig::builder()
                .prep(
                    ResourcePrep::builder()
                        .worker(resources.worker.clone())
                        .build(),
                )
                .settings(crate::web::worker::queue_settings())
                .store(resources.store.clone())
                .downloader(resources.downloader.clone())
                .build(),
        );
        let control = queue.control();
        let (analysis, requests) = unbounded_channel();
        let worker = thread::spawn_named("kithara-web-queue", move || {
            crate::web::worker::worker_main(queue, host_sender, pools, requests);
        });
        std::mem::forget(worker);
        self.queue.get_or_init(|| control);
        Ok(self.engine.get_or_init(|| Engine {
            resources: Mutex::new(resources),
            analysis,
        }))
    }

    pub(crate) fn position_secs(&self) -> f64 {
        self.queue()
            .and_then(FfiQueueControl::position_seconds)
            .unwrap_or(0.0)
    }

    pub(in crate::web) fn post(
        &self,
        command: QueueCommand<FfiPools>,
    ) -> Result<Ticket<QueueError>, FfiError> {
        self.queue_control()?
            .post(command)
            .map_err(|error| FfiError::Internal {
                description: error.to_string(),
            })
    }

    pub(in crate::web) fn queue(&self) -> Option<&FfiQueueControl> {
        self.queue.get()
    }

    fn queue_control(&self) -> Result<&FfiQueueControl, FfiError> {
        if let Some(queue) = self.queue.get() {
            return Ok(queue);
        }
        self.engine()?;
        self.queue.get().ok_or_else(|| FfiError::Internal {
            description: "queue control unavailable".into(),
        })
    }

    pub(in crate::web) fn register_key_rule(
        &self,
        rule: FfiKeyRule,
        salt: String,
    ) -> Result<(), FfiError> {
        self.engine()?
            .resources
            .lock()
            .register_key_rule(rule, salt);
        Ok(())
    }

    pub(in crate::web) fn set_auth_token(&self, token: String) -> Result<(), FfiError> {
        self.engine()?.resources.lock().set_auth_token(token);
        Ok(())
    }

    pub(in crate::web) fn source(
        &self,
        item: &AudioPlayerItem,
    ) -> Result<FfiTrackSource, FfiError> {
        let beat_grid = item.beat_grid().ok().flatten().cloned();
        self.engine()?
            .resources
            .lock()
            .source(item.url(), beat_grid)
            .map_err(|reason| FfiError::InvalidArgument { reason })
    }

    delegate::delegate! {
        to self {
            #[expr($.map_or(0, FfiQueueControl::mixer_blocks))]
            #[call(queue)]
            pub(crate) fn process_calls(&self) -> u64;
            #[expr($.map_or(0, |queue| queue.mixer_metrics().underruns()))]
            #[call(queue)]
            pub(crate) fn underruns(&self) -> u64;
            #[expr(Ok($?.clone()))]
            #[call(queue_control)]
            pub(in crate::web) fn control(&self) -> Result<FfiQueueControl, FfiError>;
            #[expr($?.current().map(|entry| entry.id))]
            #[call(queue)]
            pub(crate) fn current_track_id(&self) -> Option<TrackId>;
        }
    }
}
