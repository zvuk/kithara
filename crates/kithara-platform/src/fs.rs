//! Platform-aware filesystem durability helpers.

use std::{fs::File, io};

/// Flush modified file data from the OS page cache to the storage device.
///
/// On Apple platforms, [`File::sync_data`] issues `fcntl(F_FULLFSYNC)`, which
/// drains the `NVMe` controller's volatile write cache (~4-10 ms per file).
/// Issuing that barrier per file in a multi-file cohort serialises N full
/// controller flushes when pushing each file with `fsync(2)` (~0.05 ms)
/// commits its extents in the APFS transaction stream before a later manifest
/// write or cohort-level [`File::sync_data`].
///
/// # Errors
///
/// Returns any OS error reported by the underlying flush syscall.
pub fn flush_to_drive(file: &File) -> io::Result<()> {
    os::flush_to_drive(file)
}

#[cfg(all(not(miri), target_vendor = "apple"))]
mod os {
    use std::{fs::File, io, os::fd::AsRawFd};

    pub(super) fn flush_to_drive(file: &File) -> io::Result<()> {
        // SAFETY: `file.as_raw_fd()` borrows an open descriptor valid for the
        // duration of the call; `fsync` takes only that fd and reports errors
        // via `-1` and `errno`.
        let status = unsafe { libc::fsync(file.as_raw_fd()) };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(all(not(miri), target_vendor = "apple")))]
mod os {
    use std::{fs::File, io};

    pub(super) fn flush_to_drive(file: &File) -> io::Result<()> {
        file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use std::{env, fs, io::Write, process};

    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn flush_to_drive_succeeds_on_writable_file() {
        let path = env::temp_dir().join(format!("kithara-platform-fs-{}.bin", process::id()));
        let mut file = File::create(&path).expect("create");
        file.write_all(b"payload").expect("write");
        let result = flush_to_drive(&file);
        drop(file);
        let _ = fs::remove_file(&path);
        result.expect("flush_to_drive");
    }
}
