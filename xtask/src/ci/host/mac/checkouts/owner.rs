//! Safe retirement of completed, project-scoped GitLab pipeline checkouts.
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use api::{Gitlab, read_credential};
use kithara_devtools::lease::{self, Lease};
use layout::{
    Candidate, Node, Phase, SuiteProducers, candidates, canonical_under, checkout_name,
    clone_target, inspect, locate_project, move_aside_and_remove, node, producers_match,
    reject_symlinks_under, require_producer_checkout,
};
use state::{JobBody, Qualified};
use tracing::{info, warn};

use super::{api, layout, state};
use crate::{
    child,
    ci::{config::CiConfig, process::Process},
    consts,
};

pub(super) enum Control {
    Keep,
    Halt,
}

/// Drops completed pipeline checkouts for the configured project.
///
/// An unset cleanup profile does nothing. A credential that cannot
/// be used is returned to the caller. API, layout, and liveness uncertainty
/// retain the affected checkouts and do not stop the caller's other cleanup.
///
/// # Errors
///
/// The read API credential is missing, readable by someone other than the CI
/// user, or is a runner token. No checkout is removed in that case.
pub(in crate::ci::host::mac) fn prune(
    config: &CiConfig,
    process: &Process,
    under_pressure: bool,
) -> Result<()> {
    let Some(cleanup) = &config.host.pipeline_checkout_cleanup else {
        return Ok(());
    };
    let Some(project_root) = locate_project(config.host.build_root(), &cleanup.project_path)?
    else {
        return Ok(());
    };
    let candidates = candidates(&project_root)?;
    if candidates.is_empty() {
        return Ok(());
    }
    let token = read_credential(config, &cleanup.token_file)?;
    let Some(mut api) = Gitlab::open(
        &config.host.gitlab_origin(),
        &token,
        config.host.cleanup_deadline(),
    )?
    else {
        return Ok(());
    };
    let project_id = match api.bind(&cleanup.project_path) {
        Ok(project_id) => project_id,
        Err(Control::Halt) | Err(Control::Keep) => return Ok(()),
    };
    for candidate in candidates {
        if api.halted {
            break;
        }
        if let Err(Control::Halt) = retire_candidate(
            &mut api,
            project_id,
            &project_root,
            candidate,
            process,
            under_pressure,
        ) {
            break;
        }
    }
    Ok(())
}

/// Leases the pipeline directory for an iOS producer or consumer.
///
/// Returns `None` when cleanup is unset or the job has no `GIT_CLONE_PATH`.
/// The caller keeps the lease until the job is finished. A consumer whose
/// producer checkout is already gone is refused; a later producer starts a new
/// checkout rather than replaying a retired tree.
///
/// # Errors
///
/// The clone path is not this host's pipeline checkout or is a symlink. Also
/// errors if a consumer cannot see the producer checkout under the lease.
pub(in crate::ci) fn hold_for_job(config: &CiConfig, process: &Process) -> Result<Option<Lease>> {
    let Some(cleanup) = &config.host.pipeline_checkout_cleanup else {
        return Ok(None);
    };
    let Some(target) = clone_target(config, cleanup, process)? else {
        return Ok(None);
    };
    reject_symlinks_under(config.host.build_root(), &target.pipeline_root)?;
    let existed = node(&target.pipeline_root)?.is_some();
    let before = existed
        .then(|| canonical_under(config.host.build_root(), &target.pipeline_root))
        .transpose()?;
    if target.phase == Phase::Consume {
        require_producer_checkout(config.host.build_root(), &target)?;
    }
    let lease = lease::hold(&target.pipeline_root).with_context(|| {
        format!(
            "leasing pipeline checkout {}",
            target.pipeline_root.display()
        )
    })?;
    let after = canonical_under(config.host.build_root(), &target.pipeline_root)?;
    if before.is_some_and(|before| before != after) {
        bail!("pipeline checkout changed while its lease was taken");
    }
    if target.phase == Phase::Consume {
        require_producer_checkout(config.host.build_root(), &target)?;
    }
    Ok(Some(lease))
}

fn retire_candidate(
    api: &mut Gitlab,
    project_id: u64,
    project_root: &Path,
    candidate: Candidate,
    process: &Process,
    under_pressure: bool,
) -> Result<(), Control> {
    let pipeline_id = candidate.id();
    let path = project_root.join(checkout_name(candidate));
    if canonical_under(project_root, &path).is_err() {
        return Err(Control::Keep);
    }
    let dirs = match inspect(&path, candidate.already_retired()) {
        Ok(dirs) => dirs,
        Err(error) => {
            warn!(pipeline = pipeline_id, %error, "retaining a pipeline checkout with an unexpected layout");
            return Err(Control::Keep);
        }
    };
    let qualified = api.snapshot(project_id, pipeline_id, &path, under_pressure)?;
    if !producers_match(&qualified.jobs, &dirs, candidate.already_retired()) {
        info!(
            pipeline = pipeline_id,
            "retaining a pipeline checkout that is not bound to its producer job"
        );
        return Err(Control::Keep);
    }
    let inspected = Inspected {
        path: &path,
        recovering: candidate.already_retired(),
        dirs,
    };
    retire(
        api,
        &qualified,
        &inspected,
        project_root,
        process,
        under_pressure,
    )
}

/// A candidate checkout and the producer layout its inspection found.
struct Inspected<'a> {
    path: &'a Path,
    recovering: bool,
    dirs: SuiteProducers,
}

fn retire(
    api: &mut Gitlab,
    qualified: &Qualified,
    inspected: &Inspected,
    project_root: &Path,
    process: &Process,
    under_pressure: bool,
) -> Result<(), Control> {
    let eviction = fence_checkout(inspected.path, qualified.pipeline_id)?;
    let live = project_root.join(qualified.pipeline_id.to_string());
    let retry = if inspected.recovering {
        match node(&live).map_err(|_| Control::Keep)? {
            None => None,
            Some(Node::Dir) => Some(fence_checkout(&live, qualified.pipeline_id)?),
            Some(_) => return Err(Control::Keep),
        }
    } else {
        None
    };
    let again = api.snapshot(
        qualified.project_id,
        qualified.pipeline_id,
        inspected.path,
        under_pressure,
    )?;
    if again != *qualified {
        warn!(
            pipeline = qualified.pipeline_id,
            "retaining a pipeline checkout that changed during retirement"
        );
        return Err(Control::Keep);
    }
    match inspect(inspected.path, inspected.recovering) {
        Ok(current) if current == inspected.dirs => {}
        _ => return Err(Control::Keep),
    }
    if !tree_is_idle(process, inspected.path, api.deadline)
        || retry.is_some() && !tree_is_idle(process, &live, api.deadline)
    {
        return Err(Control::Keep);
    }
    if let Err(error) = move_aside_and_remove(
        project_root,
        inspected.path,
        qualified.pipeline_id,
        inspected.recovering,
    ) {
        warn!(pipeline = qualified.pipeline_id, %error, "retaining a pipeline checkout that could not be retired");
        return Err(Control::Keep);
    }
    drop(eviction);
    Ok(())
}

/// Reports the checkout age lease from an iOS handoff or a prebuilt receipt.
///
/// An iOS handoff or prebuilt receipt adds a lease only while its consumer
/// job is unfinished and disk pressure is below soft.
pub(super) fn checkout_retention(
    path: &Path,
    jobs: &[JobBody],
    under_pressure: bool,
    deadline: Instant,
) -> Result<Duration> {
    let mut pending = vec![path.to_path_buf()];
    let mut retention = Duration::ZERO;
    while let Some(path) = pending.pop() {
        if Instant::now() >= deadline {
            bail!("checkout handoff inspection exceeded its deadline");
        }
        for entry in fs::read_dir(&path).with_context(|| format!("inspect {}", path.display()))? {
            if Instant::now() >= deadline {
                bail!("checkout handoff inspection exceeded its deadline");
            }
            let entry = entry?;
            if entry.file_name() == consts::IOS_BUILD_RETENTION_MARKER
                && handoff_holds_lease(consts::IOS_TEST_CONSUMER_JOB, jobs, under_pressure)
            {
                retention = retention.max(consts::IOS_BUILD_RETENTION);
            }
            if prebuilt_receipt_consumer(&entry.path())
                .is_some_and(|consumer| handoff_holds_lease(consumer, jobs, under_pressure))
            {
                retention = retention.max(consts::PREBUILT_TEST_RETENTION);
            }
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(retention)
}

fn prebuilt_receipt_consumer(path: &Path) -> Option<&'static str> {
    if path.file_name().is_none_or(|name| name != "receipt.json") {
        return None;
    }
    let lane_dir = path.parent()?;
    let consumer = match lane_dir.file_name()?.to_str()? {
        consts::APPLE_TEST_SUITE_DIR => consts::APPLE_TEST_CONSUMER_JOB,
        consts::APPLE_TEST_FLASH_OFF_SUITE_DIR => consts::APPLE_TEST_FLASH_OFF_CONSUMER_JOB,
        consts::APPLE_SAFARI_SUITE_DIR => consts::APPLE_SAFARI_CONSUMER_JOB,
        _ => return None,
    };
    lane_dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|dir| dir == ".ci-artifacts")
        .then_some(consumer)
}

fn handoff_holds_lease(consumer: &str, jobs: &[JobBody], under_pressure: bool) -> bool {
    !under_pressure
        && jobs
            .iter()
            .any(|job| job.name == consumer && !consumer_finished(&job.status))
}

fn consumer_finished(status: &str) -> bool {
    matches!(status, "success" | "failed" | "canceled")
}

fn fence_checkout(path: &Path, pipeline_id: u64) -> Result<lease::Eviction, Control> {
    Ok(match lease::evict(path) {
        Ok(Some(eviction)) => eviction,
        Ok(None) => {
            info!(
                pipeline = pipeline_id,
                "retaining a leased pipeline checkout"
            );
            return Err(Control::Keep);
        }
        Err(error) => {
            warn!(pipeline = pipeline_id, %error, "retaining a pipeline checkout whose lease could not be taken");
            return Err(Control::Keep);
        }
    })
}

pub(in crate::ci::host::mac) fn tree_is_idle(
    process: &Process,
    path: &Path,
    deadline: Instant,
) -> bool {
    tree_is_idle_with(process, Path::new("/usr/sbin/lsof"), path, deadline)
}

pub(in crate::ci::host::mac) fn tree_is_idle_with(
    process: &Process,
    lsof_program: &Path,
    path: &Path,
    deadline: Instant,
) -> bool {
    let Some(timeout) = probe_budget(deadline) else {
        warn!(path = %path.display(), "pipeline checkout liveness check has no time left; retaining it");
        return false;
    };
    let mut command = process.command(lsof_program);
    command
        .arg("-t")
        .arg("-a")
        .arg("-p")
        .arg(format!("^{}", std::process::id()))
        .arg("+D")
        .arg(path);
    let output = match child::output(&mut command, None, timeout) {
        Ok(output) => output,
        Err(error) => {
            warn!(path = %path.display(), %error, "pipeline checkout liveness is uncertain; retaining it");
            return false;
        }
    };
    idle_output(path, &output)
}

fn idle_output(path: &Path, output: &std::process::Output) -> bool {
    if output.stdout.len() > consts::PIPELINE_LSOF_OUTPUT_LIMIT
        || output.stderr.len() > consts::PIPELINE_LSOF_OUTPUT_LIMIT
    {
        warn!(path = %path.display(), "pipeline checkout liveness output exceeded its limit; retaining it");
        return false;
    }
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return true;
    }
    if output.status.success() && !output.stdout.is_empty() {
        info!(path = %path.display(), "retaining a pipeline checkout with open files");
    } else {
        warn!(path = %path.display(), status = ?output.status.code(), "pipeline checkout liveness is uncertain; retaining it");
    }
    false
}

fn probe_budget(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let budget = remaining.min(Duration::from_secs(15));
    (budget >= Duration::from_millis(200)).then_some(budget)
}

#[cfg(test)]
#[path = "tests/coverage.rs"]
mod tests;
