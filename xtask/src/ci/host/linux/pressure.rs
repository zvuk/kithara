//! Host CPU steal, PSI, and runner-slice cgroup pressure telemetry for Linux
//! health ticks.
//!
//! Real-clock test freezes of 1-2 seconds with near-zero thread runqueue wait
//! point to hypervisor steal, cgroup CPU throttling, or `MemoryHigh` reclaim
//! stalls inside `kithara-ci-runners.slice`. Logging these counters on each
//! health pass puts their timeline directly into the host journal.

use std::{fs, path::Path};

use tracing::info;

use crate::consts;

#[derive(Debug, Eq, PartialEq)]
struct HostPressure {
    steal_ticks: Option<u64>,
    iowait_ticks: Option<u64>,
    total_ticks: Option<u64>,
    psi_cpu: Option<String>,
    psi_memory: Option<String>,
    psi_io: Option<String>,
    slice_cpu_stat: Option<String>,
    slice_memory: Option<String>,
    slice_memory_events: Option<String>,
}

impl HostPressure {
    fn is_empty(&self) -> bool {
        self.steal_ticks.is_none()
            && self.psi_cpu.is_none()
            && self.psi_memory.is_none()
            && self.psi_io.is_none()
            && self.slice_cpu_stat.is_none()
            && self.slice_memory.is_none()
            && self.slice_memory_events.is_none()
    }
}

/// Emit current host steal, PSI, and runner-fleet slice counters into the
/// health journal, or record explicitly that counters are unavailable.
pub(super) fn report() {
    let slice_dir = Path::new("/sys/fs/cgroup").join(consts::SERVICE_SLICE);
    match collect(Path::new("/proc"), &slice_dir) {
        Some(pressure) => {
            info!(
                status = "available",
                steal_ticks = pressure.steal_ticks,
                iowait_ticks = pressure.iowait_ticks,
                total_ticks = pressure.total_ticks,
                psi_cpu = pressure.psi_cpu.as_deref(),
                psi_memory = pressure.psi_memory.as_deref(),
                psi_io = pressure.psi_io.as_deref(),
                slice_cpu_stat = pressure.slice_cpu_stat.as_deref(),
                slice_memory = pressure.slice_memory.as_deref(),
                slice_memory_events = pressure.slice_memory_events.as_deref(),
                "host pressure"
            );
        }
        None => {
            info!(
                status = "unavailable",
                reason = "procfs and cgroup v2 counters unavailable",
                "host pressure"
            );
        }
    }
}

fn collect(proc_root: &Path, slice_dir: &Path) -> Option<HostPressure> {
    let (steal_ticks, iowait_ticks, total_ticks) = fs::read_to_string(proc_root.join("stat"))
        .ok()
        .and_then(|text| parse_proc_stat(&text))
        .map_or((None, None, None), |(s, io, tot)| {
            (Some(s), Some(io), Some(tot))
        });

    let psi_cpu = read_psi(&proc_root.join("pressure/cpu"));
    let psi_memory = read_psi(&proc_root.join("pressure/memory"));
    let psi_io = read_psi(&proc_root.join("pressure/io"));

    let slice_cpu_stat = fs::read_to_string(slice_dir.join("cpu.stat"))
        .ok()
        .and_then(|text| parse_kv(&text, consts::HOST_PRESSURE_CPU_STAT_KEYS));
    let slice_memory = read_slice_memory(slice_dir);
    let slice_memory_events = fs::read_to_string(slice_dir.join("memory.events"))
        .ok()
        .and_then(|text| parse_kv(&text, consts::HOST_PRESSURE_MEMORY_EVENT_KEYS));

    let pressure = HostPressure {
        steal_ticks,
        iowait_ticks,
        total_ticks,
        psi_cpu,
        psi_memory,
        psi_io,
        slice_cpu_stat,
        slice_memory,
        slice_memory_events,
    };
    (!pressure.is_empty()).then_some(pressure)
}

fn parse_proc_stat(stat: &str) -> Option<(u64, u64, u64)> {
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let mut fields = line.split_whitespace().skip(1);
    let mut values = [0u64; 8];
    for slot in &mut values {
        *slot = fields.next()?.parse().ok()?;
    }
    let total = values.iter().fold(0u64, |acc, &v| acc.saturating_add(v));
    Some((values[7], values[4], total))
}

fn read_psi(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let joined: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    (!joined.is_empty()).then(|| joined.join("; "))
}

fn read_slice_memory(dir: &Path) -> Option<String> {
    let pairs = [
        ("current", "memory.current"),
        ("high", "memory.high"),
        ("max", "memory.max"),
        ("swap_current", "memory.swap.current"),
    ];
    let mut fields = Vec::new();
    for (label, file) in pairs {
        if let Ok(value) = fs::read_to_string(dir.join(file)) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                fields.push(format!("{label}={trimmed}"));
            }
        }
    }
    (!fields.is_empty()).then(|| fields.join(" "))
}

fn parse_kv(text: &str, keys: &[&str]) -> Option<String> {
    let mut fields = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(key), Some(value)) = (parts.next(), parts.next()) else {
            continue;
        };
        if keys.contains(&key) {
            fields.push(format!("{key}={value}"));
        }
    }
    (!fields.is_empty()).then(|| fields.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(path, content).expect("write fixture");
    }

    #[test]
    fn collects_steal_psi_and_fleet_slice_counters() {
        let temp = tempfile::tempdir().expect("tempdir");
        let proc_root = temp.path().join("proc");
        let slice_dir = temp.path().join("cgroup/kithara-ci-runners.slice");

        write(&proc_root.join("stat"), "cpu  10 2 3 40 5 1 2 9\n");
        write(
            &proc_root.join("pressure/cpu"),
            "some avg10=0.50 avg60=0.25 avg300=0.05 total=5000\n",
        );
        write(
            &proc_root.join("pressure/memory"),
            "some avg10=1.00 avg60=0.50 avg300=0.10 total=8000\nfull avg10=0.40 avg60=0.20 avg300=0.02 total=3000\n",
        );
        write(
            &proc_root.join("pressure/io"),
            "some avg10=0.10 avg60=0.05 avg300=0.01 total=100\n",
        );
        write(
            &slice_dir.join("cpu.stat"),
            "usage_usec 1000\nnr_periods 50\nnr_throttled 4\nthrottled_usec 250000\n",
        );
        write(&slice_dir.join("memory.current"), "60000000000\n");
        write(&slice_dir.join("memory.high"), "80000000000\n");
        write(&slice_dir.join("memory.max"), "90000000000\n");
        write(&slice_dir.join("memory.swap.current"), "1048576\n");
        write(
            &slice_dir.join("memory.events"),
            "low 0\nhigh 18\nmax 0\noom 0\noom_kill 0\n",
        );

        let pressure = collect(&proc_root, &slice_dir).expect("pressure snapshot");

        assert_eq!(pressure.steal_ticks, Some(9));
        assert_eq!(pressure.iowait_ticks, Some(5));
        assert_eq!(pressure.total_ticks, Some(72));
        assert_eq!(
            pressure.psi_cpu.as_deref(),
            Some("some avg10=0.50 avg60=0.25 avg300=0.05 total=5000")
        );
        assert_eq!(
            pressure.slice_cpu_stat.as_deref(),
            Some("usage_usec=1000 nr_periods=50 nr_throttled=4 throttled_usec=250000")
        );
        assert_eq!(
            pressure.slice_memory.as_deref(),
            Some("current=60000000000 high=80000000000 max=90000000000 swap_current=1048576")
        );
        assert_eq!(
            pressure.slice_memory_events.as_deref(),
            Some("low=0 high=18 max=0 oom=0 oom_kill=0")
        );
    }

    #[test]
    fn returns_none_when_sources_are_absent() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            collect(&temp.path().join("no-proc"), &temp.path().join("no-slice")),
            None
        );
    }
}
