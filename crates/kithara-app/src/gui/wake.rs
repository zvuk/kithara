use std::{
    hash::{Hash, Hasher},
    ptr,
};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, stream::BoxStream},
};
use kithara::platform::sync::{Arc, Mutex, Notify};

use super::message::Message;

type UiWaker = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(crate)")]
pub(crate) struct UiWake {
    #[field(get)]
    notify: Arc<Notify>,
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

    pub(crate) fn wake(&self) {
        self.notify.notify_one();
        let callback = self.waker.lock().clone();
        if let Some(callback) = callback {
            callback();
        }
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
