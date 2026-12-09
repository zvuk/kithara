use std::path::Path;

use crate::{EncodeError, EncodeResult};

/// The SDK's `wchar_t` outside Windows.
pub(super) type WideChar = u32;

pub(super) fn wide_path(path: &Path) -> EncodeResult<Vec<WideChar>> {
    let text = path
        .to_str()
        .ok_or_else(|| EncodeError::InvalidInput("path is not Unicode".to_owned()))?;
    if text.contains('\0') {
        return Err(EncodeError::InvalidInput("path contains NUL".to_owned()));
    }
    Ok(text
        .chars()
        .map(u32::from)
        .chain(std::iter::once(0))
        .collect())
}
