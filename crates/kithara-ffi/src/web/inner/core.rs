use ::kithara::{
    platform::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
        tokio::task::spawn,
    },
    play::PlayError,
    queue::{QueueCommand, QueueTicket, TrackId},
};
use kithara_command::{Refused, Seq, Ticket};
use kithara_test_utils::kithara;

use super::items::ItemRegistry;
use crate::{
    observer::SeekCallback,
    pools::{FfiPools, FfiQueueControl},
    types::FfiError,
    web::{bridge::QueueBridge, observer::router::Routes},
};

pub(super) enum Completion {
    Command,
    Item(Seq),
    Replace {
        old: TrackId,
        queue: FfiQueueControl,
        seq: Seq,
    },
    Seek(Arc<dyn SeekCallback>),
}

/// Caller object custody and main-thread continuations for the Queue's postbox.
pub(crate) struct WasmInner {
    pub(super) items: Arc<Mutex<ItemRegistry>>,
    pub(in crate::web) routes: Routes,
    pub(super) bridge: QueueBridge,
}

impl Default for WasmInner {
    fn default() -> Self {
        let bridge = QueueBridge::default();
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        Self {
            routes: Routes::new(Arc::clone(&items), Arc::clone(&bridge.queue)),
            bridge,
            items,
        }
    }
}

pub(crate) type Inner = WasmInner;

impl WasmInner {
    pub(super) fn complete(&self, ticket: QueueTicket, completion: Completion) {
        let routes = self.routes.clone();
        drop(spawn(settle(routes, ticket, completion)));
    }

    pub(super) fn post(&self, command: QueueCommand<FfiPools>) -> Result<QueueTicket, FfiError> {
        if !self.routes.arm() {
            return Err(FfiError::Internal {
                description: "player event channel unavailable".into(),
            });
        }
        self.bridge.post(command)
    }

    #[inline(never)]
    pub(super) fn report(&self, result: Result<(), FfiError>) {
        if let Err(error) = result {
            self.routes.error(error.to_string());
        }
    }

    pub(super) fn send(&self, command: QueueCommand<FfiPools>) {
        self.report(self.submit(command));
    }

    pub(super) fn submit(&self, command: QueueCommand<FfiPools>) -> Result<(), FfiError> {
        let ticket = self.post(command)?;
        self.complete(ticket, Completion::Command);
        Ok(())
    }
}

async fn settle(routes: Routes, ticket: QueueTicket, completion: Completion) {
    let mut result = answer(ticket).await;
    match completion {
        Completion::Command => {}
        Completion::Item(seq) => routes.complete(seq),
        Completion::Replace { old, queue, seq } => {
            if result.is_ok() {
                result = match queue.post(QueueCommand::Remove(old)) {
                    Ok(remove) => answer(remove).await,
                    Err(error) => Err(FfiError::Internal {
                        description: error.to_string(),
                    }),
                };
            }
            routes.complete(seq);
        }
        Completion::Seek(callback) => callback.on_complete(result.is_ok()),
    }
    if let Err(error) = result {
        routes.error(error.to_string());
    }
}

pub(super) async fn answer(ticket: QueueTicket) -> Result<(), FfiError> {
    wait(ticket)
        .await
        .map(drop)
        .map_err(|error| FfiError::Internal {
            description: error.to_string(),
        })
}

#[kithara::hang_watchdog(ctx = String, timeout = kithara_test_utils::hang::default_timeout().min(Duration::from_secs(4)))]
pub(in crate::web) async fn wait<E: From<PlayError>, T>(mut ticket: Ticket<E, T>) -> Result<T, E> {
    let seq = ticket.seq().get();
    loop {
        let now = Instant::now();
        match ticket
            .wait_until_async(now + __hang_detector.remaining())
            .await
        {
            Ok(answer) => {
                hang_reset!();
                return answer.map_err(|refused| match refused {
                    Refused::Owner(error) => error,
                    Refused::Unanswered => PlayError::Closed.into(),
                });
            }
            Err(pending) => {
                ticket = pending;
                hang_tick!(format!("Web owner post {seq} wait_outcome=timeout"));
            }
        }
    }
}
