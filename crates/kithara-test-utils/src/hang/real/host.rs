//! Host and cgroup v2 pressure snapshot captured beside a hang dump.
//!
//! Per-thread `schedstat` only counts time spent waiting in the kernel's
//! runqueue. A process frozen by hypervisor steal time, cgroup CPU quota
//! throttling, or cgroup `memory.high` reclaim sleep shows near-zero runqueue
//! wait while wall-clock jumps by seconds. Reading `/proc/stat`,
//! `/proc/pressure/*`, and the process's cgroup v2 counters distinguishes a
//! host-side stall from a code deadlock.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use serde::Serialize;

const MAX_FIELD_BYTES: usize = 512;
const CPU_STAT_KEYS: &[&str] = &["usage_usec", "nr_periods", "nr_throttled", "throttled_usec"];
const MEMORY_EVENT_KEYS: &[&str] = &["low", "high", "max", "oom", "oom_kill", "oom_group_kill"];

#[cfg(any(target_os = "linux", target_os = "android"))]
const UNAVAILABLE_REASON: &str = "procfs and cgroup v2 counters unavailable";
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const UNAVAILABLE_REASON: &str = "host pressure counters are unavailable on this platform";

#[derive(Debug, Eq, PartialEq, Serialize)]
pub(crate) struct CpuTicks {
    pub(crate) steal: u64,
    pub(crate) iowait: u64,
    pub(crate) total: u64,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub(crate) struct HostCounters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_ticks: Option<CpuTicks>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_cpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_memory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) psi_io: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_cpu_max: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_cpu_stat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_memory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cgroup_memory_events: Option<String>,
}

impl HostCounters {
    fn is_empty(&self) -> bool {
        self.cpu_ticks.is_none()
            && self.psi_cpu.is_none()
            && self.psi_memory.is_none()
            && self.psi_io.is_none()
            && self.cgroup_cpu_max.is_none()
            && self.cgroup_cpu_stat.is_none()
            && self.cgroup_memory.is_none()
            && self.cgroup_memory_events.is_none()
    }
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum HostSnapshot {
    Available(Box<HostCounters>),
    Unavailable { reason: &'static str },
}

/// Capture Linux host/cgroup pressure counters, or an explicit unavailable
/// record on targets without `/proc` and cgroup v2 (such as macOS).
pub(crate) fn snapshot() -> HostSnapshot {
    snapshot_from(Path::new("/proc"), Path::new("/sys/fs/cgroup"))
}

fn snapshot_from(proc_root: &Path, cgroup_root: &Path) -> HostSnapshot {
    let cpu_ticks = fs::read_to_string(proc_root.join("stat"))
        .ok()
        .and_then(|text| parse_proc_stat(&text));
    let psi_cpu = read_psi(&proc_root.join("pressure/cpu"));
    let psi_memory = read_psi(&proc_root.join("pressure/memory"));
    let psi_io = read_psi(&proc_root.join("pressure/io"));

    let cgroup_dir = resolve_cgroup_dir(proc_root, cgroup_root);
    let cgroup_cpu_max = cgroup_dir
        .as_deref()
        .and_then(|dir| read_trimmed(&dir.join("cpu.max")));
    let cgroup_cpu_stat = cgroup_dir
        .as_deref()
        .and_then(|dir| fs::read_to_string(dir.join("cpu.stat")).ok())
        .and_then(|text| parse_kv(&text, CPU_STAT_KEYS));
    let cgroup_memory = cgroup_dir.as_deref().and_then(read_cgroup_memory);
    let cgroup_memory_events = cgroup_dir
        .as_deref()
        .and_then(|dir| fs::read_to_string(dir.join("memory.events")).ok())
        .and_then(|text| parse_kv(&text, MEMORY_EVENT_KEYS));

    let counters = HostCounters {
        cpu_ticks,
        psi_cpu,
        psi_memory,
        psi_io,
        cgroup_cpu_max,
        cgroup_cpu_stat,
        cgroup_memory,
        cgroup_memory_events,
    };
    if counters.is_empty() {
        HostSnapshot::Unavailable {
            reason: UNAVAILABLE_REASON,
        }
    } else {
        HostSnapshot::Available(Box::new(counters))
    }
}

/// Parse the aggregate `cpu ` line from `/proc/stat`.
///
/// Linux columns are `user nice system idle iowait irq softirq steal` (plus
/// optional `guest`/`guest_nice`, already accounted inside `user`/`nice`).
fn parse_proc_stat(stat: &str) -> Option<CpuTicks> {
    let line = stat.lines().find(|line| line.starts_with("cpu "))?;
    let mut fields = line.split_whitespace().skip(1);
    let mut values = [0u64; 8];
    for slot in &mut values {
        *slot = fields.next()?.parse().ok()?;
    }
    let total = values.iter().fold(0u64, |acc, &v| acc.saturating_add(v));
    Some(CpuTicks {
        steal: values[7],
        iowait: values[4],
        total,
    })
}

fn read_psi(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let joined: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    (!joined.is_empty()).then(|| clamp(&joined.join("; ")))
}

fn resolve_cgroup_dir(proc_root: &Path, cgroup_root: &Path) -> Option<PathBuf> {
    let source = fs::read_to_string(proc_root.join("self/cgroup")).ok()?;
    let path = source.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let hierarchy = fields.next()?;
        let controllers = fields.next()?;
        let path = fields.next()?;
        (hierarchy == "0" && controllers.is_empty()).then_some(path)
    })?;
    let relative = path.strip_prefix('/')?;
    if !Path::new(relative)
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let candidate = if relative.is_empty() {
        cgroup_root.to_path_buf()
    } else {
        cgroup_root.join(relative)
    };
    candidate.is_dir().then_some(candidate)
}

fn read_cgroup_memory(dir: &Path) -> Option<String> {
    let pairs = [
        ("current", "memory.current"),
        ("high", "memory.high"),
        ("max", "memory.max"),
        ("swap_current", "memory.swap.current"),
        ("swap_max", "memory.swap.max"),
    ];
    let mut fields = Vec::new();
    for (label, file) in pairs {
        if let Some(value) = read_trimmed(&dir.join(file)) {
            fields.push(format!("{label}={value}"));
        }
    }
    (!fields.is_empty()).then(|| clamp(&fields.join(" ")))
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
    (!fields.is_empty()).then(|| clamp(&fields.join(" ")))
}

fn read_trimmed(path: &Path) -> Option<String> {
    let value = fs::read_to_string(path).ok()?;
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| clamp(trimmed))
}

fn clamp(value: &str) -> String {
    if value.len() <= MAX_FIELD_BYTES {
        return value.to_owned();
    }
    let mut end = MAX_FIELD_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kithara;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(path, content).expect("write fixture");
    }

    #[test]
    fn captures_steal_psi_and_cgroup_v2_throttling_and_memory_events() {
        let temp = tempfile::tempdir().expect("tempdir");
        let proc_root = temp.path().join("proc");
        let cgroup_root = temp.path().join("cgroup");

        write(
            &proc_root.join("stat"),
            "cpu  100 20 30 400 15 5 10 42 0 0\ncpu0 50 10 15 200 7 2 5 21 0 0\n",
        );
        write(
            &proc_root.join("pressure/cpu"),
            "some avg10=1.25 avg60=0.50 avg300=0.10 total=123456\n",
        );
        write(
            &proc_root.join("pressure/memory"),
            "some avg10=0.80 avg60=0.40 avg300=0.05 total=99000\n\
             full avg10=0.20 avg60=0.10 avg300=0.01 total=44000\n",
        );
        write(
            &proc_root.join("pressure/io"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        write(
            &proc_root.join("self/cgroup"),
            "0::/runner.slice/job.scope\n",
        );

        let cg = cgroup_root.join("runner.slice/job.scope");
        write(&cg.join("cpu.max"), "max 100000\n");
        write(
            &cg.join("cpu.stat"),
            "usage_usec 9000000\nuser_usec 7000000\nnr_periods 120\nnr_throttled 7\nthrottled_usec 1450000\n",
        );
        write(&cg.join("memory.current"), "1073741824\n");
        write(&cg.join("memory.high"), "2147483648\n");
        write(&cg.join("memory.max"), "4294967296\n");
        write(&cg.join("memory.swap.current"), "4096\n");
        write(
            &cg.join("memory.events"),
            "low 0\nhigh 12\nmax 0\noom 0\noom_kill 0\n",
        );

        let HostSnapshot::Available(snap) = snapshot_from(&proc_root, &cgroup_root) else {
            panic!("expected available host snapshot");
        };

        assert_eq!(
            snap.cpu_ticks,
            Some(CpuTicks {
                steal: 42,
                iowait: 15,
                total: 622,
            })
        );
        assert_eq!(
            snap.psi_cpu.as_deref(),
            Some("some avg10=1.25 avg60=0.50 avg300=0.10 total=123456")
        );
        assert_eq!(
            snap.psi_memory.as_deref(),
            Some(
                "some avg10=0.80 avg60=0.40 avg300=0.05 total=99000; full avg10=0.20 avg60=0.10 avg300=0.01 total=44000"
            )
        );
        assert_eq!(snap.cgroup_cpu_max.as_deref(), Some("max 100000"));
        assert_eq!(
            snap.cgroup_cpu_stat.as_deref(),
            Some("usage_usec=9000000 nr_periods=120 nr_throttled=7 throttled_usec=1450000")
        );
        assert_eq!(
            snap.cgroup_memory.as_deref(),
            Some("current=1073741824 high=2147483648 max=4294967296 swap_current=4096")
        );
        assert_eq!(
            snap.cgroup_memory_events.as_deref(),
            Some("low=0 high=12 max=0 oom=0 oom_kill=0")
        );
    }

    #[test]
    fn resolves_root_cgroup_inside_private_container_namespace() {
        let temp = tempfile::tempdir().expect("tempdir");
        let proc_root = temp.path().join("proc");
        let cgroup_root = temp.path().join("cgroup");
        write(&proc_root.join("self/cgroup"), "0::/\n");
        write(
            &cgroup_root.join("cpu.stat"),
            "nr_throttled 3\nthrottled_usec 500\n",
        );

        let HostSnapshot::Available(snap) = snapshot_from(&proc_root, &cgroup_root) else {
            panic!("expected available container cgroup snapshot");
        };
        assert_eq!(
            snap.cgroup_cpu_stat.as_deref(),
            Some("nr_throttled=3 throttled_usec=500")
        );
    }

    #[test]
    fn rejects_cgroup_path_traversal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let proc_root = temp.path().join("proc");
        let cgroup_root = temp.path().join("cgroup");
        fs::create_dir_all(&cgroup_root).expect("cgroup root");
        write(&proc_root.join("self/cgroup"), "0::/../escape\n");
        write(&temp.path().join("escape/cpu.stat"), "nr_throttled 99\n");

        assert_eq!(
            snapshot_from(&proc_root, &cgroup_root),
            HostSnapshot::Unavailable {
                reason: UNAVAILABLE_REASON,
            }
        );
    }

    #[test]
    fn reports_unavailable_explicitly_without_proc_or_cgroup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let snap = snapshot_from(&temp.path().join("no-proc"), &temp.path().join("no-cg"));
        assert_eq!(
            snap,
            HostSnapshot::Unavailable {
                reason: UNAVAILABLE_REASON,
            }
        );
        let value = serde_json::to_value(snap).expect("serialize unavailable snapshot");
        assert_eq!(value["status"], "unavailable");
        assert_eq!(value["reason"], UNAVAILABLE_REASON);
    }

    #[kithara::test(native, platform = linux)]
    fn live_linux_snapshot_captures_cpu_stat() {
        let HostSnapshot::Available(snap) = snapshot() else {
            panic!("Linux has /proc/stat");
        };
        assert!(snap.cpu_ticks.is_some());
    }

    #[kithara::test(native, platform = android)]
    fn live_android_snapshot_reports_cpu_stat_unavailable() {
        match snapshot() {
            HostSnapshot::Available(snap) => assert!(snap.cpu_ticks.is_none()),
            HostSnapshot::Unavailable { reason } => assert_eq!(reason, UNAVAILABLE_REASON),
        }
    }

    #[test]
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn live_non_linux_snapshot_reports_unavailable_explicitly() {
        assert_eq!(
            snapshot(),
            HostSnapshot::Unavailable {
                reason: UNAVAILABLE_REASON,
            }
        );
    }
}
