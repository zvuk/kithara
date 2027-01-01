use js_sys::Reflect;
use kithara::{
    events::{Envelope, EventReceiver, TrackId},
    platform::{
        CancelToken,
        time::{Duration, sleep},
        tokio::{self, sync::broadcast::error::RecvError, task::spawn as task_spawn},
    },
    queue::QueueEvent,
};
use wasm_bindgen::JsValue;
use web_sys::{BroadcastChannel, console};

use super::{encode::encode, encode_item::encode_item_event};
use crate::{
    core::event_set::{ItemBusEvent, QueueBusEvent},
    pools::FfiQueueControl,
    types::{FfiError, FfiItemEvent, FfiPlayerEvent},
};

pub(crate) mod consts {
    /// `BroadcastChannel` name carrying structured player events from the
    /// worker to the main-thread [`router`](crate::web::observer::router).
    pub(crate) const EVENT_CHANNEL: &str = "kithara-events";
}

enum ObserverTask {
    Duration {
        cancel: CancelToken,
        queue: FfiQueueControl,
    },
    Items {
        cancel: CancelToken,
        rx: EventReceiver<ItemBusEvent>,
    },
    Queue {
        cancel: CancelToken,
        queue: FfiQueueControl,
        rx: EventReceiver<QueueBusEvent>,
    },
}

fn launch(task: ObserverTask) {
    drop(task_spawn(run_task(task)));
}

async fn run_task(task: ObserverTask) {
    match task {
        ObserverTask::Duration { cancel, queue } => run_duration(queue, cancel).await,
        ObserverTask::Items { cancel, rx } => run_items(rx, cancel).await,
        ObserverTask::Queue { cancel, queue, rx } => run(rx, queue, cancel).await,
    }
}

/// Subscribe to the queue's event bus inside the worker and forward every
/// translated [`FfiPlayerEvent`] to the main thread over
/// [`EVENT_CHANNEL`](consts::EVENT_CHANNEL). Spawned from
/// [`worker_main`](crate::web::worker::worker_main) and stopped when `cancel`
/// fires so the forwarding tasks do not pin the queue's `EventBus`.
pub(crate) fn spawn(queue: &FfiQueueControl, cancel: CancelToken) {
    launch(ObserverTask::Items {
        cancel: cancel.clone(),
        rx: queue.subscribe::<ItemBusEvent>(),
    });
    launch(ObserverTask::Queue {
        cancel: cancel.clone(),
        queue: queue.clone(),
        rx: queue.subscribe::<QueueBusEvent>(),
    });
    launch(ObserverTask::Duration {
        cancel,
        queue: queue.clone(),
    });
}

/// Emit [`FfiPlayerEvent::DurationChanged`] whenever the current track's
/// duration changes. `DurationChanged` is not a raw bus event: the native
/// bridge derives it by polling [`FfiQueueControl::duration_seconds`], so the
/// worker must do the same here. Without this the JS control surface never
/// learns the track length and the seek slider has no range.
async fn run_duration(queue: FfiQueueControl, cancel: CancelToken) {
    /// Poll cadence for the derived `DurationChanged` event, in milliseconds.
    const DURATION_POLL_MS: u64 = 250;

    let Ok(channel) = BroadcastChannel::new(consts::EVENT_CHANNEL) else {
        return;
    };
    let mut last: Option<f64> = None;
    loop {
        if cancel.is_cancelled() || queue.is_closed() {
            break;
        }
        let current = queue.duration_seconds();
        if current != last
            && let Some(seconds) = current
        {
            let _ = channel.post_message(&encode(&FfiPlayerEvent::DurationChanged { seconds }));
            last = current;
        }
        tokio::select! {
            () = cancel.cancelled() => break,
            () = sleep(Duration::from_millis(DURATION_POLL_MS)) => {}
        }
    }
    channel.close();
}

async fn run(mut rx: EventReceiver<QueueBusEvent>, queue: FfiQueueControl, cancel: CancelToken) {
    let Ok(channel) = BroadcastChannel::new(consts::EVENT_CHANNEL) else {
        console::warn_1(&JsValue::from_str(
            "kithara: BroadcastChannel unavailable in worker; event bridge disabled",
        ));
        return;
    };
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            event = rx.recv() => match event {
                Ok(Envelope { event, .. }) => {
                    if let QueueBusEvent::Queue(QueueEvent::TrackMetadataChanged { id }) = &event
                        && let Some(entry) = queue.track(*id)
                    {
                        post_item(
                            &channel,
                            *id,
                            &FfiItemEvent::TrackMetadataChanged {
                                metadata: crate::types::FfiTrackMetadata::from(entry.metadata()),
                            },
                        );
                    }
                    if let Some(ffi) = to_ffi(&event) {
                        let _ = channel.post_message(&encode(&ffi));
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    }
    channel.close();
}

fn to_ffi(event: &QueueBusEvent) -> Option<FfiPlayerEvent> {
    match event {
        QueueBusEvent::Player(pe) => FfiPlayerEvent::try_from(pe).ok(),
        QueueBusEvent::Queue(qe) => FfiPlayerEvent::try_from(qe).ok(),
        _ => FfiPlayerEvent::try_from(event).ok(),
    }
}

/// Forwards each item-bus event. A protocol failure is not its own item
/// event: it is the typed error the item settles on.
async fn run_items(mut rx: EventReceiver<ItemBusEvent>, cancel: CancelToken) {
    let Ok(channel) = BroadcastChannel::new(consts::EVENT_CHANNEL) else {
        return;
    };
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            event = rx.recv() => match event {
                Ok(Envelope { event, meta, .. }) => {
                    let item_ffi = match FfiItemEvent::try_from(&event) {
                        Ok(item_ffi) => item_ffi,
                        Err(_) => match FfiError::try_from(&event) {
                            Ok(FfiError::ItemFailed { failure }) => FfiItemEvent::Error { failure },
                            _ => continue,
                        },
                    };
                    if let Some(track) = meta.track {
                        post_item(&channel, track, &item_ffi);
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    }
    channel.close();
}

fn post_item(channel: &BroadcastChannel, track: TrackId, event: &FfiItemEvent) {
    let msg = encode_item_event(event);
    let _ = Reflect::set(
        &msg,
        &JsValue::from_str("scope"),
        &JsValue::from_str("item"),
    );
    let _ = Reflect::set(
        &msg,
        &JsValue::from_str("track_id"),
        &JsValue::from_f64(num_traits::cast(track.as_u64()).unwrap_or(0.0)),
    );
    let _ = channel.post_message(&msg);
}

#[cfg(test)]
mod tests {
    use ::kithara::{
        platform::{CancelScope, thread, time::timeout},
        play::{PlayWorker, PlayWorkerConfig, ResourcePrep},
        queue::QueueConfig,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::web::bridge::WebQueue;

    #[kithara::test(wasm)]
    async fn cancelling_subscription_releases_queue_event_bus() {
        thread::set_wasm_shim_name("wasm-bindgen-test");
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(crate::pools::build().expect("queue pools")).build(),
        );
        let queue = WebQueue::new(
            QueueConfig::builder()
                .prep(ResourcePrep::builder().worker(worker).build())
                .build(),
        );
        let control = queue.control();
        let mut observer_rx = control.subscribe::<QueueBusEvent>();
        let shutdown = CancelScope::new(None);
        spawn(&control, shutdown.token());
        drop(control);
        drop(queue);

        shutdown.cancel();

        let closed = timeout(Duration::from_secs(2), observer_rx.recv())
            .await
            .expect("observer tasks must release FfiQueueControl after cancel");
        assert!(matches!(closed, Err(RecvError::Closed)));
    }
}
