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
