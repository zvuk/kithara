use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

/// Derive host conditions from raw macOS power, thermal and process snapshots.
///
/// # Errors
///
/// Returns invalid-data errors for unsupported snapshots, invalid CPU values
/// and exclusions that do not describe the observer's actual direct child.
pub fn snapshot_values(
    power: &str,
    thermal: i64,
    processes: &str,
    observer: u32,
    child: Option<u32>,
) -> std::io::Result<Value> {
    derive_snapshot_values(power, thermal, processes, observer, child)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn derive_snapshot_values(
    power: &str,
    thermal: i64,
    processes: &str,
    observer: u32,
    child: Option<u32>,
) -> Result<Value> {
    let power_source = match power.lines().next() {
        Some("Now drawing from 'AC Power'") => "ac",
        Some("Now drawing from 'Battery Power'") => "battery",
        _ => anyhow::bail!("unsupported raw pmset power snapshot"),
    };
    let thermal_state = match thermal {
        0 => "nominal",
        1 => "fair",
        2 => "serious",
        3 => "critical",
        _ => anyhow::bail!("unsupported NSProcessInfo thermal state"),
    };
    let (competing, child_present) = competing_cpu(processes, observer, child)?;
    Ok(json!({
        "power_source":power_source,
        "thermal_state":thermal_state,
        "competing_cpu_percent":competing,
        "competing_cpu_scope":"recent decaying thread CPU reported by macOS ps as percent of one CPU; excludes the observer PPID tree from one snapshot; reparented descendants may appear competing",
        "observer_pid":observer,
        "child_pid":child,
        "child_present":child_present,
    }))
}

fn competing_cpu(text: &str, observer: u32, child: Option<u32>) -> Result<(f64, bool)> {
    ensure!(
        observer > 0 && child.is_none_or(|pid| pid > 0 && pid != observer),
        "invalid host observer/child identity"
    );
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let pid = fields
            .next()
            .context("process observation PID")?
            .parse::<u32>()?;
        let parent = fields
            .next()
            .context("process observation parent PID")?
            .parse::<u32>()?;
        let cpu = fields
            .next()
            .context("process observation CPU")?
            .parse::<f64>()?;
        ensure!(
            fields.next().is_some(),
            "process observation command is missing"
        );
        ensure!(seen.insert(pid), "duplicate PID in process snapshot");
        ensure!(
            cpu.is_finite() && cpu >= 0.0,
            "invalid process CPU observation"
        );
        rows.push((pid, parent, cpu));
    }
    ensure!(
        seen.contains(&observer),
        "host observer is absent from raw process snapshot"
    );
    let child_present = if let Some(child) = child {
        if let Some((_, parent, _)) = rows.iter().find(|(pid, _, _)| *pid == child) {
            ensure!(
                *parent == observer,
                "excluded child is not the observer's actual direct child"
            );
            true
        } else {
            false
        }
    } else {
        false
    };
    let mut excluded = BTreeSet::from([observer]);
    loop {
        let before = excluded.len();
        for (pid, parent, _) in &rows {
            if excluded.contains(parent) {
                excluded.insert(*pid);
            }
        }
        if excluded.len() == before {
            break;
        }
    }
    let total = rows
        .iter()
        .filter(|(pid, _, _)| !excluded.contains(pid))
        .map(|(_, _, cpu)| cpu)
        .sum::<f64>();
    ensure!(total.is_finite(), "host CPU sum overflowed");
    Ok((total, child_present))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROCESSES: &str = "10 1 1.0 observer\n11 10 3.0 ps\n20 10 90.0 player\n21 20 50.0 decoder\n30 1 400.0 compiler\n31 1 2.0 fixture-server\n";

    #[test]
    fn raw_snapshots_derive_actual_power_thermal_and_competing_load() {
        let values = snapshot_values(
            "Now drawing from 'Battery Power'\n",
            2,
            PROCESSES,
            10,
            Some(20),
        )
        .unwrap();
        assert_eq!(values["power_source"], "battery");
        assert_eq!(values["thermal_state"], "serious");
        assert_eq!(values["competing_cpu_percent"], 402.0);
        assert_eq!(values["child_pid"], 20);
        assert_eq!(values["child_present"], true);
    }

    #[test]
    fn foreign_processes_cannot_be_hidden_as_the_observed_child() {
        assert!(
            snapshot_values("Now drawing from 'AC Power'", 0, PROCESSES, 10, Some(30)).is_err()
        );
        assert!(snapshot_values("Now drawing from 'AC Power'", 0, PROCESSES, 99, None).is_err());
        assert!(
            snapshot_values(
                "Now drawing from 'AC Power'",
                0,
                "10 1 NaN observer",
                10,
                None
            )
            .is_err()
        );
        assert!(snapshot_values("unknown", 0, PROCESSES, 10, None).is_err());
        assert!(snapshot_values("Now drawing from 'AC Power'", 9, PROCESSES, 10, None).is_err());
    }

    #[test]
    fn a_reaped_child_remains_an_explicit_absent_observation() {
        let values = snapshot_values(
            "Now drawing from 'AC Power'",
            0,
            "10 1 1.0 observer\n31 1 2.0 fixture-server\n",
            10,
            Some(20),
        )
        .unwrap();
        assert_eq!(values["child_pid"], 20);
        assert_eq!(values["child_present"], false);
        assert_eq!(values["competing_cpu_percent"], 2.0);
    }

    #[test]
    fn a_reparented_descendant_is_competing_in_this_snapshot() {
        let processes = format!("{PROCESSES}22 1 4.0 reparented-decoder\n");
        let values =
            snapshot_values("Now drawing from 'AC Power'", 0, &processes, 10, Some(20)).unwrap();
        assert_eq!(values["competing_cpu_percent"], 406.0);
        let scope = values["competing_cpu_scope"].as_str().unwrap();
        assert!(scope.contains("recent decaying"));
        assert!(scope.contains("one snapshot"));
        assert!(scope.contains("reparented"));
        assert!(!scope.contains("lifetime"));
    }
}
