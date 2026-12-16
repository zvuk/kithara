use kithara_storage::StorageResult;

use crate::{
    index::{AvailabilityIndex, OfflinePinIndex, WriteChange},
    layout::ResourceKey,
};

/// Shared-store admission context carried by both resource phases and raw writers.
#[derive(Clone, derive_more::Debug)]
#[debug("WriteAdmission")]
pub(crate) struct WriteAdmission {
    offline: OfflinePinIndex,
    availability: AvailabilityIndex,
    key: ResourceKey,
    quota: Option<u64>,
}

pub(super) fn admitted<T>(
    admission: Option<&WriteAdmission>,
    change: &WriteChange,
    operation: impl FnOnce() -> StorageResult<T>,
) -> StorageResult<T> {
    match admission {
        Some(admission) => admission.offline.with_write_permit(
            &admission.key,
            change,
            admission.quota,
            &admission.availability,
            operation,
        ),
        None => operation(),
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;

    impl WriteAdmission {
        pub(crate) fn new(
            offline: OfflinePinIndex,
            availability: AvailabilityIndex,
            key: ResourceKey,
            quota: Option<u64>,
        ) -> Self {
            Self {
                offline,
                availability,
                key,
                quota,
            }
        }
    }
}
