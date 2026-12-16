#![forbid(unsafe_code)]

use super::AvailabilityIndex;
use crate::error::{AssetsError, AssetsResult};

impl AvailabilityIndex {
    pub(crate) fn checkpoint_offline(&self, _root: &str, _required: &[String]) -> AssetsResult<()> {
        Err(AssetsError::UnsupportedBackend)
    }
}
