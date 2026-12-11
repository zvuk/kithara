use kithara_bufpool::SampleBuffer;
use kithara_command::Ticket;
use kithara_platform::{
    maybe_send::MaybeSend,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};
use kithara_play::PlayError;

use super::{
    OfflineSessionError, OfflineTaskRoute,
    task::{OfflineMsg, RenderRequest},
};
use crate::session::{
    decks::{DeckInbox, DeckMsg},
    protocol::{HostDispatchError, HostDispatcher, HostPostbox, not_taken},
};

pub(crate) struct OfflineSessionClient<C> {
    postbox: HostPostbox<C>,
    cmd_tx: Arc<Mutex<mpsc::Sender<OfflineMsg>>>,
    control: OfflineTaskRoute,
    position: Weak<AtomicU64>,
}

impl<C> OfflineSessionClient<C> {
    pub(super) fn new(
        postbox: HostPostbox<C>,
        cmd_tx: mpsc::Sender<OfflineMsg>,
        control: OfflineTaskRoute,
        position: Weak<AtomicU64>,
    ) -> Self {
        Self {
            postbox,
            cmd_tx: Arc::new(Mutex::new(cmd_tx)),
            control,
            position,
        }
    }

    /// Last completed render, without posting another session operation.
    pub(crate) fn published_position(&self) -> Result<u64, OfflineSessionError> {
        let position = self
            .position
            .upgrade()
            .ok_or(OfflineSessionError::SessionGone)?;
        Ok(position.load(Ordering::Acquire))
    }

    pub(crate) fn render(
        &self,
        position: u64,
        frames: u32,
    ) -> Result<SampleBuffer, OfflineSessionError> {
        let (answer, receipt) = mpsc::channel();
        self.send(OfflineMsg::Render(RenderRequest {
            position,
            frames,
            answer,
        }))
        .map_err(|_| OfflineSessionError::SessionGone)?;
        receive(&receipt, "render").map_err(|_| OfflineSessionError::SessionGone)?
    }

    fn send(&self, message: OfflineMsg) -> Result<(), PlayError> {
        self.cmd_tx
            .lock()
            .send(message)
            .map_err(|_| PlayError::SessionGone {
                reason: "offline session stopped taking commands",
            })?;
        self.control.wake();
        Ok(())
    }
}

impl<C: MaybeSend + 'static> HostDispatcher<C> for OfflineSessionClient<C> {
    fn dispatch(&self, command: C) -> Result<Ticket<PlayError>, HostDispatchError> {
        let ticket = self.postbox.post(command).map_err(not_taken)?;
        self.send(OfflineMsg::Posted)
            .map_err(HostDispatchError::NotTaken)?;
        Ok(ticket)
    }

    fn shutdown(&self) {
        let (completion, completed) = mpsc::channel();
        if self.send(OfflineMsg::Shutdown(completion)).is_ok() {
            #[cfg(not(target_arch = "wasm32"))]
            let _ = receive(&completed, "shutdown");
            #[cfg(target_arch = "wasm32")]
            drop(completed);
        }
    }
}

impl<C: MaybeSend + 'static> DeckInbox for OfflineSessionClient<C> {
    fn post(&self, message: DeckMsg) -> Result<(), PlayError> {
        self.send(OfflineMsg::Deck(message))
    }

    #[cfg(target_arch = "wasm32")]
    fn waker(self: Arc<Self>, message: DeckMsg) -> std::task::Waker {
        std::task::Waker::from(Arc::new(wasm::OfflineDeckWake {
            message,
            cmd_tx: self.cmd_tx.clone(),
            notify: self.control.notify().clone(),
        }))
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use kithara_platform::sync::{Arc, Mutex, Notify, mpsc};

    use super::{DeckMsg, OfflineMsg};

    pub(super) struct OfflineDeckWake {
        pub(super) cmd_tx: Arc<Mutex<mpsc::Sender<OfflineMsg>>>,
        pub(super) notify: Arc<Notify>,
        pub(super) message: DeckMsg,
    }

    impl std::task::Wake for OfflineDeckWake {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if self
                .cmd_tx
                .lock()
                .send(OfflineMsg::Deck(self.message))
                .is_ok()
            {
                self.notify.notify_one();
            }
        }
    }
}

#[kithara_test_utils::kithara::hang_watchdog(ctx = String, timeout = kithara_test_utils::hang::default_timeout().min(kithara_platform::time::Duration::from_secs(4)))]
fn receive<R>(receipt: &mpsc::Receiver<R>, operation: &str) -> Result<R, mpsc::RecvTimeoutError> {
    loop {
        hang_tick!(format!("offline session has not answered {operation}"));
        let result = receipt
            .recv_timeout(kithara_platform::time::Instant::now() + __hang_detector.remaining());
        if !matches!(result, Err(mpsc::RecvTimeoutError::Timeout)) {
            hang_reset!();
            return result;
        }
        hang_tick!(format!("offline session has not answered {operation}"));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_command::mailbox;
    use kithara_platform::{sync::mpsc::TryRecvError, time::Duration};
    use kithara_test_utils::kithara;
    use kithara_worker::{DispatcherConfig, TaskConfig, Worker, WorkerConfig};

    use super::*;

    #[kithara::test(native, timeout(Duration::from_secs(2)))]
    fn published_cursor_reads_do_not_need_a_session_turn() {
        let worker = Worker::new(WorkerConfig::new());
        let dispatcher = worker.dispatcher(DispatcherConfig::builder().name("cursor-view").build());
        let pending = dispatcher
            .reserve(TaskConfig::new())
            .expect("task reservation");
        let route = OfflineTaskRoute::new(&pending);
        let (postbox, _mailbox) = mailbox::<(), PlayError>();
        let (sender, receiver) = mpsc::channel();
        let position = Arc::new(AtomicU64::new(0));
        let view = Arc::downgrade(&position);
        let client = OfflineSessionClient::new(postbox, sender, route, view);
        assert!(matches!(client.published_position(), Ok(0)));
        position.store(128, Ordering::Release);
        assert!(matches!(client.published_position(), Ok(128)));
        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        drop(position);
        assert!(matches!(
            client.published_position(),
            Err(OfflineSessionError::SessionGone)
        ));
    }
}
