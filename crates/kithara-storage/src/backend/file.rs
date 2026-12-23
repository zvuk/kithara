#![forbid(unsafe_code)]

use std::{fs::File, path::Path};

/// A single-use file lease whose owner holds an exclusive operating-system lock.
#[derive(Debug)]
pub struct FileLease<'a> {
    pub(crate) file: &'a File,
    pub(crate) path: &'a Path,
}

impl<'a> FileLease<'a> {
    pub(crate) fn from_claimed(file: &'a File, path: &'a Path) -> Self {
        Self { file, path }
    }
}
