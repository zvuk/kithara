use anyhow::{Context, Result, bail, ensure};

use super::profile::{LinuxHost, LinuxRunner};

/// CPU sets in profile order, reserving stress capacity before ordinary jobs.
///
/// # Errors
///
/// Rejects reservations that cannot preserve every runner's CPU count.
pub(super) fn assignments(host: &LinuxHost, cores: usize) -> Result<Vec<String>> {
    if cores == 0 {
        bail!("Linux CI CPU allocation needs at least one CPU");
    }
    let requests = host
        .runners
        .iter()
        .map(|runner| {
            usize::try_from(runner.cpus)
                .context("Linux CI CPU request does not fit usize")
                .map(|cpus| cpus.clamp(1, cores))
        })
        .collect::<Result<Vec<_>>>()?;
    let reserved = host
        .runners
        .iter()
        .zip(&requests)
        .filter(|(runner, _)| is_stress(runner))
        .try_fold(0usize, |total, (_, cpus)| {
            total
                .checked_add(*cpus)
                .context("Linux CI stress CPU reservation overflow")
        })?;
    if reserved > cores {
        bail!("Linux CI stress runners need {reserved} CPUs, but the host has {cores}");
    }
    let ordinary = cores - reserved;
    if host
        .runners
        .iter()
        .zip(&requests)
        .any(|(runner, cpus)| !is_stress(runner) && *cpus > ordinary)
    {
        bail!(
            "Linux CI ordinary CPU requests do not fit the {ordinary} CPUs left after reserving {reserved} stress CPUs"
        );
    }
    for runner in &host.runners {
        if !runner.cpu_affinity.is_empty() {
            ensure!(
                !is_stress(runner),
                "stress runners require dedicated CPU sets"
            );
            let set: std::collections::BTreeSet<_> = runner.cpu_affinity.iter().copied().collect();
            ensure!(
                set.len() == runner.cpu_affinity.len(),
                "runner {} repeats a CPU",
                runner.name
            );
            ensure!(
                set.len() >= runner.cpus as usize,
                "runner {} affinity is smaller than its quota",
                runner.name
            );
            ensure!(
                set.iter().all(|cpu| *cpu < cores && *cpu >= reserved),
                "runner {} affinity crosses the host or stress reservation",
                runner.name
            );
        }
    }
    let mut stress_cpus = (0..reserved).cycle();
    let mut ordinary_cpus = (reserved..cores).cycle();
    Ok(host
        .runners
        .iter()
        .zip(requests)
        .map(|(runner, cpus)| {
            let pool = if is_stress(runner) {
                &mut stress_cpus
            } else {
                &mut ordinary_cpus
            };
            // Consume the same allocation even with an override. A later
            // runner must retain its old placement during an idle-slot update.
            let assigned: Vec<_> = pool.take(cpus).collect();
            let affinity = if runner.cpu_affinity.is_empty() {
                &assigned
            } else {
                &runner.cpu_affinity
            };
            affinity
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect())
}

fn is_stress(runner: &LinuxRunner) -> bool {
    runner
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case("kithara-stress"))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::PathBuf};

    use super::*;
    use crate::ci::{
        environment::CacheTrust,
        host::linux::profile::{RunnerFlavor, RunnerTarget},
    };

    fn runner(name: &str, cpus: u32, labels: &[&str]) -> LinuxRunner {
        LinuxRunner {
            name: name.to_owned(),
            target: RunnerTarget::Github {
                repository: "example/kithara".to_owned(),
            },
            sccache_s3_env_file: PathBuf::from("/synthetic/runner.env"),
            cache_trust: CacheTrust::Review,
            cache_scope: "synthetic".to_owned(),
            build_slots_root: None,
            cpus,
            cpu_affinity: Vec::new(),
            memory: "1g".to_owned(),
            labels: labels.iter().map(|label| (*label).to_owned()).collect(),
            devices: Vec::new(),
            groups: Vec::new(),
            flavor: RunnerFlavor::Plain,
        }
    }

    fn host(runners: Vec<LinuxRunner>) -> LinuxHost {
        LinuxHost {
            bounded_writeback: false,
            build_cache_size: "1GB".to_owned(),
            cache_root: PathBuf::from("/synthetic/cache"),
            compiler_cache_root: None,
            image_cache_env_file: PathBuf::from("/synthetic/images.env"),
            compiler_cache_size: "1G".to_owned(),
            cleanup_deadline_seconds: 1,
            network: "synthetic".to_owned(),
            subnet: "10.0.0.0/24".to_owned(),
            private_egress: Vec::new(),
            free_bytes_for_a_job: 1,
            job_room_wait_seconds: 1,
            repositories: Vec::new(),
            runners,
            gitlab: None,
            windows: None,
        }
    }

    fn stress(name: &str, cpus: u32) -> LinuxRunner {
        runner(name, cpus, &["kithara-stress"])
    }

    fn set(value: &str) -> BTreeSet<usize> {
        value
            .split(',')
            .map(|cpu| cpu.parse().expect("CPU index"))
            .collect()
    }

    fn ordinary_host(widths: impl IntoIterator<Item = u32>) -> LinuxHost {
        host(
            widths
                .into_iter()
                .enumerate()
                .map(|(index, cpus)| runner(&format!("ordinary-{index}"), cpus, &["ordinary"]))
                .collect(),
        )
    }

    #[test]
    fn broadened_affinity_keeps_the_quota_and_other_runner_placements() {
        let mut host = ordinary_host([4, 4, 4]);
        host.runners.push(stress("stress", 8));
        let before = assignments(&host, 32).unwrap();
        host.runners[0].cpu_affinity = (8..32).collect();
        host.runners[3].cpu_affinity = (0..8).collect();
        assert!(assignments(&host, 32).is_err());
        host.runners[3].cpu_affinity.clear();
        let after = assignments(&host, 32).unwrap();
        assert_eq!(set(&after[0]), (8..32).collect());
        assert_eq!(before[1..], after[1..]);
        for invalid in [
            vec![0, 8, 9, 10],
            vec![8, 8, 9, 10],
            vec![8, 9],
            vec![8, 9, 10, 32],
        ] {
            host.runners[0].cpu_affinity = invalid;
            assert!(assignments(&host, 32).is_err());
        }
    }

    #[test]
    fn stress_reservations_ignore_profile_position_and_do_not_overlap() {
        let mut host = ordinary_host([3, 3, 3, 3]);
        let first = stress("stress-a", 8);
        let mut second = stress("stress-b", 4);
        second.labels = vec!["KITHARA-STRESS".to_owned()];
        host.runners.insert(1, first);
        host.runners.push(second);
        let actual = assignments(&host, 32).unwrap();
        let a = set(&actual[1]);
        let b = set(actual.last().unwrap());
        assert_eq!(a.len(), 8);
        assert_eq!(b.len(), 4);
        assert!(a.is_disjoint(&b));
        for (runner, cpus) in host.runners.iter().zip(&actual) {
            assert_eq!(set(cpus).len(), runner.cpus as usize);
            assert!(set(cpus).iter().all(|cpu| *cpu < 32));
            if !is_stress(runner) {
                assert!(set(cpus).is_disjoint(&a));
                assert!(set(cpus).is_disjoint(&b));
            }
        }
    }

    #[test]
    fn an_impossible_reservation_does_not_shrink_an_ordinary_job() {
        let mut host = ordinary_host([8]);
        host.runners.push(stress("stress", 9));
        let error = assignments(&host, 16).expect_err("ordinary runner needs 8 CPUs");
        assert!(error.to_string().contains("ordinary CPU requests"));
    }

    #[test]
    fn stress_runners_cannot_oversubscribe_their_reserved_pool() {
        let mut host = host(vec![stress("first", 24), stress("second", 24)]);
        assert!(assignments(&host, 32).is_err());
        host.runners.pop();
        host.runners[0].cpus = 64;
        assert_eq!(set(&assignments(&host, 32).unwrap()[0]).len(), 32);
        assert!(assignments(&host, 0).is_err());
    }
}
