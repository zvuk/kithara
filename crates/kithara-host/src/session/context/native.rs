use firewheel::{error::DeactivateError, node::NodeError};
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

    pub(crate) fn output_error(&self) -> Option<GraphError> {
        (!self.is_active())
            .then(|| GraphError::Node(NodeError("session graph stream is inactive".into())))
    }
}

impl Drop for SessionGraph {
    fn drop(&mut self) {
        self.request_deactivate();
    }
}
