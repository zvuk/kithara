use std::fmt;

use super::{AssetResource, AssetSource};

/// Policy that owns every cache-relative asset and resource path.
///
/// Implementations must be deterministic, non-blocking, and secret-free.
pub trait AssetLayout: fmt::Debug + Send + Sync {
    fn path(&self, resource: &AssetResource) -> String;

    fn root(&self, source: &AssetSource) -> String;
}
