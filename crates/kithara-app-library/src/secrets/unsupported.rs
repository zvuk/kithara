use std::path::Path;

use super::{Opened, SecretError};

/// A host without a secret store this build can open.
pub(super) fn store(_: Option<&Path>) -> Opened {
    Err(SecretError::Unsupported)
}
