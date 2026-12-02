use std::{
    collections::{BTreeSet, VecDeque},
    io,
    mem::{MaybeUninit, size_of, size_of_val},
    time::Instant,
};

use nix::libc::{self, PROC_PIDTBSDINFO, proc_bsdinfo};
use serde_json::{Value, json};

use super::usage;

pub(super) mod consts {
    pub(crate) const MAX_DESCENDANTS: usize = 256;
    pub(super) const PROC_PPID_ONLY: u32 = 6;
}

pub(super) fn snapshot(
    root: u32,
    root_start: u64,
    sequence: u64,
    started: Instant,
) -> io::Result<Vec<Value>> {
    let mut queue = VecDeque::from([(root, root_start)]);
    let mut seen = BTreeSet::from([root]);
    let mut records = Vec::new();
    while let Some((parent, parent_start)) = queue.pop_front() {
        let children = match child_pids(parent) {
            Ok(children) => children,
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                records.push(json!({
                    "kind":"descendant_unavailable", "scope":"child_inventory",
                    "elapsed_ns":started.elapsed().as_nanos(), "sample_sequence":sequence,
                    "root_pid":root, "root_start_abstime":root_start,
                    "pid":parent, "process_start_abstime":parent_start, "error_code":libc::ESRCH,
                }));
                continue;
            }
            Err(error) => return Err(error),
        };
        for pid in children {
            if !seen.insert(pid) || seen.len() > consts::MAX_DESCENDANTS + 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "owned process tree exceeds its bound or repeats a PID",
                ));
            }
            match owned_usage(parent, parent_start, pid) {
                Ok(mut record) => {
                    let identity = record["process_start_abstime"].as_u64().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "descendant kernel identity unavailable",
                        )
                    })?;
                    record["kind"] = json!("descendant_sample");
                    record["elapsed_ns"] = json!(started.elapsed().as_nanos());
                    record["sample_sequence"] = json!(sequence);
                    record["root_pid"] = json!(root);
                    record["root_start_abstime"] = json!(root_start);
                    record["pid"] = json!(pid);
                    record["parent_pid"] = json!(parent);
                    record["parent_start_abstime"] = json!(parent_start);
                    records.push(record);
                    queue.push_back((pid, identity));
                }
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                    records.push(unavailable(
                        root,
                        root_start,
                        parent,
                        parent_start,
                        pid,
                        sequence,
                        started,
                    ));
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(records)
}

fn unavailable(
    root: u32,
    root_start: u64,
    parent: u32,
    parent_start: u64,
    pid: u32,
    sequence: u64,
    started: Instant,
) -> Value {
    json!({
        "kind":"descendant_unavailable", "scope":"process_sample", "elapsed_ns":started.elapsed().as_nanos(),
        "sample_sequence":sequence, "root_pid":root, "root_start_abstime":root_start,
        "parent_pid":parent, "parent_start_abstime":parent_start, "pid":pid,
        "error_code":libc::ESRCH,
    })
}

fn child_pids(parent: u32) -> io::Result<Vec<u32>> {
    let mut pids = [0_i32; consts::MAX_DESCENDANTS + 1];
    let bytes = i32::try_from(size_of_val(&pids)).map_err(io::Error::other)?;
    // SAFETY: the kernel receives an aligned PID buffer and its exact byte capacity.
    let written = unsafe {
        libc::proc_listpids(
            consts::PROC_PPID_ONLY,
            parent,
            pids.as_mut_ptr().cast(),
            bytes,
        )
    };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    let written = usize::try_from(written).map_err(io::Error::other)?;
    if written % size_of::<i32>() != 0 || written >= size_of_val(&pids) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "owned child PID inventory was malformed or truncated",
        ));
    }
    pids[..written / size_of::<i32>()]
        .iter()
        .copied()
        .filter(|pid| *pid > 0)
        .map(|pid| u32::try_from(pid).map_err(io::Error::other))
        .collect()
}

fn parent_pid(pid: u32) -> io::Result<u32> {
    let pid = i32::try_from(pid).map_err(io::Error::other)?;
    let mut info = MaybeUninit::<proc_bsdinfo>::uninit();
    let bytes = i32::try_from(size_of::<proc_bsdinfo>()).map_err(io::Error::other)?;
    // SAFETY: PROC_PIDTBSDINFO writes exactly proc_bsdinfo into this aligned buffer.
    let written =
        unsafe { libc::proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), bytes) };
    if written != bytes {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful kernel call initialized the complete record.
    Ok(unsafe { info.assume_init() }.pbi_ppid)
}

fn owned_usage(parent: u32, parent_start: u64, pid: u32) -> io::Result<Value> {
    let before = usage(pid)?;
    let actual_parent = parent_pid(pid)?;
    let after = usage(pid)?;
    let owner = usage(parent)?;
    if actual_parent != parent
        || before["process_start_abstime"] != after["process_start_abstime"]
        || owner["process_start_abstime"].as_u64() != Some(parent_start)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process ownership changed during descendant sampling",
        ));
    }
    Ok(after)
}

#[cfg(test)]
mod tests {
    use std::{process::Command, time::Duration};

    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(platform = apple, native, flash(false), timeout(Duration::from_secs(20)))]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(20))]
    fn real_descendant_memory_is_bound_to_its_actual_parent_and_start() {
        let root = std::process::id();
        let root_start = usage(root).unwrap()["process_start_abstime"]
            .as_u64()
            .unwrap();
        let mut child = Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let result = snapshot(root, root_start, 7, Instant::now());
        child.kill().unwrap();
        child.wait().unwrap();
        let records = result.unwrap();
        let record = records
            .iter()
            .find(|record| record["kind"] == "descendant_sample" && record["pid"] == child.id())
            .unwrap();
        assert_eq!(record["parent_pid"], root);
        assert_eq!(record["parent_start_abstime"], root_start);
        assert_eq!(record["sample_sequence"], 7);
        assert!(record["process_start_abstime"].as_u64().unwrap() > 0);
        assert!(record["physical_footprint_bytes"].as_u64().unwrap() > 0);
    }
}
