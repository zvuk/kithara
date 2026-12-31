use std::{fs::File, io, path::Path};
#[cfg(unix)]
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};

/// Open for reading without waiting for a FIFO writer on Unix.
///
/// # Errors
/// Returns the operating system error if the open fails.
#[cfg(unix)]
pub fn open_read_only(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// Open a file for reading.
///
/// # Errors
/// Returns the operating system error if the open fails.
#[cfg(not(unix))]
pub fn open_read_only(path: &Path) -> io::Result<File> {
    File::open(path)
}
