use std::{io, path::Path};

/// The browser build has no file to keep the preference in.
pub(super) fn persisted(_: &Path, _: Option<bool>) -> io::Result<bool> {
    Err(io::ErrorKind::Unsupported.into())
}
