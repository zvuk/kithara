use std::{
    hash::{Hash, Hasher},
    ptr,
};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, stream::BoxStream},
};
#[cfg(feature = "masonry")]
use kithara::platform::sync::Mutex;
use kithara::platform::sync::{Arc, Notify};

use super::message::Message;

#[cfg(feature = "masonry")]
type UiWaker = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(crate)")]
pub(crate) struct UiWake {
    #[field(get)]
    notify: Arc<Notify>,
    #[cfg(feature = "masonry")]
    waker: Arc<Mutex<Option<UiWaker>>>,
}

impl UiWake {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn set_waker(&self, waker: UiWaker) {
        *self.waker.lock() = Some(waker);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
        self.wake_waker();
    }

    #[cfg(all(feature = "masonry", not(target_arch = "wasm32")))]
    fn wake_waker(&self) {
        let callback = self.waker.lock().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    #[cfg(all(not(feature = "masonry"), not(target_arch = "wasm32")))]
    fn wake_waker(&self) {}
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
    iced::stream::channel(1, async move |mut output| {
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
