use std::{
    hash::{Hash, Hasher},
    ptr,
};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, stream::BoxStream},
    stream,
};
use kithara::platform::sync::{self, Notify};

use super::message::Message;

#[derive(Clone, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(crate)")]
pub(crate) struct UiWake {
    #[field(get)]
    notify: sync::Arc<Notify>,
    #[cfg(feature = "masonry")]
    waker: sync::Arc<sync::Mutex<Option<sync::Arc<dyn Fn() + Send + Sync>>>>,
}

impl UiWake {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn set_waker(&self, waker: sync::Arc<dyn Fn() + Send + Sync>) {
        *self.waker.lock() = Some(waker);
    }

    #[cfg(all(feature = "masonry", not(target_arch = "wasm32")))]
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
        let callback = self.waker.lock().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    #[cfg(all(not(feature = "masonry"), not(target_arch = "wasm32")))]
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
    }
}

/// Clones share one notify allocation, which is the subscription identity.
struct WakeKey(UiWake);

impl Hash for WakeKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        ptr::from_ref(self.0.notify()).hash(state);
    }
}

fn ticks(key: &WakeKey) -> BoxStream<'static, Message> {
    let wake = key.0.clone();
    stream::channel(1, async move |mut output| {
        loop {
            wake.notify().notified().await;
            if output.send(Message::Tick).await.is_err() {
                break;
            }
        }
    })
    .boxed()
}

pub(super) fn subscription(ui_wake: &UiWake) -> Subscription<Message> {
    Subscription::run_with(WakeKey(ui_wake.clone()), ticks)
}
