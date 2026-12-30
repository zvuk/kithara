use bevy_platform::time::Instant;
use kithara_platform::{
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::is_main_thread,
};
use send_wrapper::SendWrapper;
use triple_buffer::Input;

use super::{device::OutputLease, worklet::ClockStamp};

/// Main-thread callers can read the device before its state event reaches workers.
pub(super) struct WebReadiness {
    lease: Weak<SendWrapper<OutputLease>>,
    running: AtomicBool,
}

impl WebReadiness {
    pub(super) fn new(lease: &Arc<SendWrapper<OutputLease>>) -> Self {
        Self {
            lease: Arc::downgrade(lease),
            running: AtomicBool::new(false),
        }
    }

    pub(super) fn update(&self, running: bool) {
        self.running.store(running, Ordering::Release);
    }

    pub(super) fn ready(&self) -> bool {
        if is_main_thread() {
            let ready = self.lease.upgrade().is_some_and(|lease| lease.ready());
            self.update(ready);
            return ready;
        }
        self.running.load(Ordering::Acquire)
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, vis = "pub(crate)")]
pub(crate) struct WebClock {
    pub(super) lease: Arc<SendWrapper<OutputLease>>,
    pub(super) input: Input<ClockStamp>,
    #[field(get(copy))]
    pub(super) requested: u32,
    #[field(get(copy))]
    pub(super) info: firewheel::ActivateInfo,
    #[field(get(copy))]
    pub(super) initial: bool,
}

impl WebClock {
    pub(crate) fn publish(&mut self) -> Result<(), String> {
        self.ready()?;
        self.input.write(ClockStamp {
            main: Instant::now(),
            audio: self.lease.current_time(),
        });
        Ok(())
    }

    pub(crate) fn ready(&self) -> Result<bool, String> {
        match self.lease.error() {
            Some(error) => Err(error),
            None => Ok(self.lease.ready()),
        }
    }
}
