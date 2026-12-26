use std::{
    mem::{MaybeUninit, size_of, size_of_val},
    process::Child,
    ptr,
};

use anyhow::{Context, Result, ensure};
use nix::{errno::Errno, libc};

/// Observe exit without reaping, retaining the group leader's PID until cleanup.
pub(super) fn has_exited(child: &Child) -> Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: info is writable siginfo_t storage for our unreaped child.
    Errno::result(unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    })?;
    // SAFETY: storage was zeroed and waitid succeeded without reaping the child.
    Ok(unsafe { info.assume_init() }.si_pid != 0)
}

/// Darwin cannot signal zombie-only groups; accept only a complete absence of live members.
pub(super) fn group_has_exited(group: libc::pid_t) -> Result<bool> {
    let group_id = u32::try_from(group).context("owned process group id")?;
    // SAFETY: a null buffer requests the native process-list size.
    let count = Errno::result(unsafe { libc::proc_listpgrppids(group, ptr::null_mut(), 0) })?;
    let capacity = usize::try_from(count)? + 1;
    let mut members: Vec<libc::pid_t> = vec![0; capacity];
    let bytes = i32::try_from(size_of_val(members.as_slice()))?;
    // SAFETY: members is initialized pid_t storage with the supplied byte capacity.
    let written = Errno::result(unsafe {
        libc::proc_listpgrppids(group, members.as_mut_ptr().cast(), bytes)
    })?;
    let written = usize::try_from(written)?;
    ensure!(
        written < members.len(),
        "owned process group inventory was truncated"
    );
    members.truncate(written);
    for pid in members {
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let bytes = i32::try_from(size_of::<libc::proc_bsdinfo>())?;
        // SAFETY: info is writable proc_bsdinfo storage with its exact byte size.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                bytes,
            )
        };
        if written == 0 {
            let error = Errno::last();
            if error == Errno::ESRCH {
                continue;
            }
            return Err(error).context("examining owned process group member");
        }
        ensure!(
            written == bytes,
            "incomplete owned process group member info"
        );
        // SAFETY: proc_pidinfo returned the full initialized proc_bsdinfo record.
        let info = unsafe { info.assume_init() };
        if info.pbi_pgid == group_id && info.pbi_status != libc::SZOMB {
            return Ok(false);
        }
    }
    Ok(true)
}
