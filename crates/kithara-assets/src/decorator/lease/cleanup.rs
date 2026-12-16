use kithara_platform::sync::Arc;

use super::layer::LeaseBinding;
use crate::resource::AssetResourceState;

/// Cleanup hook for an abandoned writer. Lives as a field so the writer
/// has no `Drop` impl, allowing its terminal operations to move the inner
/// handle. A committed resource, or one another handle still views, stays: the
/// next acquire resumes it through that shared resource and its tmp claim.
pub(super) struct WriterCleanup {
    pub(super) binding: LeaseBinding,
    armed: bool,
}

impl WriterCleanup {
    pub(super) fn new(binding: LeaseBinding) -> Self {
        Self {
            binding,
            armed: true,
        }
    }

    pub(super) const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WriterCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let binding = &self.binding;
        if binding.live.as_ref().is_some_and(|live| {
            Arc::strong_count(live) > 1
                || matches!(live.snapshot(), AssetResourceState::Committed { .. })
        }) {
            return;
        }
        if let (Some(remove), Some(key)) = (&binding.remove, &binding.resource_key) {
            remove(key);
        }
    }
}
