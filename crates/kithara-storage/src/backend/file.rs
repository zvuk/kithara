#![forbid(unsafe_code)]

use std::{fs::File, path::Path};

/// A single-use file lease whose owner holds an exclusive operating-system lock.
#[derive(Debug)]
pub struct FileLease<'a> {
    pub(crate) file: &'a File,
    pub(crate) path: &'a Path,
}

pub(crate) fn matches_path(file: &File, path: &Path) -> crate::StorageResult<bool> {
    let current = match same_file::Handle::from_path(path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let locked = same_file::Handle::from_file(file.try_clone()?)?;
    Ok(locked == current)
}
