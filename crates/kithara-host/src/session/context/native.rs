use firewheel::error::DeactivateError;
use kithara_platform::time::{Duration, Instant};

use super::{GraphError, SessionGraph};

impl SessionGraph {
    pub(crate) fn deactivate_blocking(&mut self, timeout: Duration) -> Result<(), DeactivateError> {
        let until = Instant::now() + timeout;
        self.request_deactivate();
        while self.is_active() {
            if Instant::now() >= until {
                return Err(DeactivateError::TimedOut);
            }
            std::thread::yield_now();
        }
        Ok(())
    }

    pub(crate) const fn output_ready(&self) -> Result<bool, GraphError> {
        Ok(true)
    }
}

impl Drop for SessionGraph {
    fn drop(&mut self) {
        self.request_deactivate();
    }
}
