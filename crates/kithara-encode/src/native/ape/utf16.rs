use std::{os::windows::ffi::OsStrExt, path::Path};

use crate::{EncodeError, EncodeResult};

/// The SDK's `wchar_t` on Windows.
pub(super) type WideChar = u16;

pub(super) fn wide_path(path: &Path) -> EncodeResult<Vec<WideChar>> {
    let mut value: Vec<_> = path.as_os_str().encode_wide().collect();
    if value.contains(&0) {
        return Err(EncodeError::InvalidInput("path contains NUL".to_owned()));
    }
    value.push(0);
    Ok(value)
}
