#[cfg(target_os = "macos")]
mod os {
    use std::{io, mem::MaybeUninit};

    /// Count every native thread in this process, including third-party pools.
    ///
    /// # Errors
    /// Returns an error when the OS snapshot is unavailable or incomplete.
    pub fn native_thread_count() -> io::Result<usize> {
        let mut task = MaybeUninit::<libc::proc_taskinfo>::uninit();
        let size = i32::try_from(size_of::<libc::proc_taskinfo>()).map_err(io::Error::other)?;
        let pid = i32::try_from(std::process::id()).map_err(io::Error::other)?;
        // SAFETY: the OS writes at most `size` bytes into this task-info buffer.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                task.as_mut_ptr().cast(),
                size,
            )
        };
        if read <= 0 {
            return Err(io::Error::last_os_error());
        }
        if read != size {
            return Err(io::Error::other("native task-info snapshot is incomplete"));
        }
        // SAFETY: proc_pidinfo initialized the complete task-info structure.
        usize::try_from(unsafe { task.assume_init() }.pti_threadnum).map_err(io::Error::other)
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::io;

    /// Count every native thread in this process, including third-party pools.
    ///
    /// # Errors
    /// Returns an error when the process task directory cannot be read.
    pub fn native_thread_count() -> io::Result<usize> {
        std::fs::read_dir("/proc/self/task")?.try_fold(0, |count, entry| entry.map(|_| count + 1))
    }
}

pub use os::native_thread_count;
