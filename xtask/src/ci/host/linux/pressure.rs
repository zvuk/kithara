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
