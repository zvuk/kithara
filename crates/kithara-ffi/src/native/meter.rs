use kithara::{platform::sync::Mutex, queue::OutputMeter};

use crate::{pools::FfiPools, types::FfiOutputLevels};

/// One reader of a player's output peaks.
///
/// The player measures while any reader is open. Releasing the last reader,
/// or dropping it, stops the measurement without waiting for playback.
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
pub struct FfiOutputMeter {
    reader: Mutex<OutputMeter<FfiPools>>,
}

impl FfiOutputMeter {
    pub(crate) fn new(reader: OutputMeter<FfiPools>) -> Self {
        Self {
            reader: Mutex::new(reader),
        }
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl FfiOutputMeter {
    /// The latest complete window, without advancing the poll cursor.
    pub fn latest(&self) -> Option<FfiOutputLevels> {
        self.reader.lock().latest().map(Into::into)
    }

    /// The latest complete window this reader has yet to poll.
    pub fn poll(&self) -> Option<FfiOutputLevels> {
        self.reader.lock().poll().map(Into::into)
    }

    /// Retires this reader; later reads return nothing. Repeated calls do nothing.
    pub fn release(&self) {
        self.reader.lock().close();
    }
}
