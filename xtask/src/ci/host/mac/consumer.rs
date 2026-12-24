use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, ensure};
use kithara_devtools::lease;
use reqwest::{StatusCode, blocking::Client, header::HeaderValue};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tracing::{info, warn};

use super::storage::admit_clone_path;
use crate::{
    ci::{build_cache, config::CiConfig, environment::CacheTrust, process::Process},
    consts,
};

/// Shared leases preserve the handoff across runner stages while allowing
/// `CiEnvironment` to enter the same slot. An exclusive slot lock here would
/// make the consumer select a new, empty build instead.
struct Consumer {
    slot: PathBuf,
    derived: PathBuf,
    alias: PathBuf,
    admitted: PathBuf,
    expires: SystemTime,
    job: u64,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    status: String,
}

impl Job {
    /// A job counts as active only when its identity matches and its status is running or canceling.
    fn active_for(&self, id: u64) -> bool {
        self.id == id && matches!(self.status.as_str(), "running" | "canceling")
    }
}

struct JobOwner {
    client: Client,
    url: String,
    id: u64,
}

impl JobOwner {
    fn new(process: &Process, id: u64) -> Result<Self> {
        let api = process
            .job_var("CI_API_V4_URL")
            .context("consumer needs CI_API_V4_URL")?;
        let token = process
            .job_var("CI_JOB_TOKEN")
            .context("consumer needs CI_JOB_TOKEN")?;
        let mut token = HeaderValue::from_bytes(token.as_encoded_bytes())?;
        token.set_sensitive(true);
        let client = Client::builder()
            .timeout(consts::GITLAB_API_TIMEOUT)
            .default_headers(reqwest::header::HeaderMap::from_iter([(
                "JOB-TOKEN".parse()?,
                token,
            )]))
            .build()?;
        Ok(Self {
            client,
            url: format!("{}/job", api.to_string_lossy().trim_end_matches('/')),
            id,
        })
    }

    fn active(&self) -> Result<bool> {
        let response = self.client.get(&self.url).send()?;
        if matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            return Ok(false);
        }
        let job: Job = response.error_for_status()?.json()?;
        Ok(job.active_for(self.id))
    }

    fn keep_handoff(&self) -> bool {
        match self.active() {
            Ok(active) => active,
            Err(error) => {
                warn!(%error, "could not inspect consumer job; preserving its handoff");
                true
            }
        }
    }
}

impl Consumer {
    fn read(config: &CiConfig, process: &Process) -> Result<Option<Self>> {
        if process.job_var("KITHARA_CI_PHASE").as_deref() != Some("consume".as_ref()) {
            return Ok(None);
        }
        admit_clone_path(process)?;
        if !ios_consumer_checkout(process) {
            return Ok(None);
        }
        let (slot, derived, alias) = handoff(process)?;
        let job = text(process, "CI_JOB_ID")?;
        ensure!(
            job.bytes().all(|b| b.is_ascii_digit()),
            "CI_JOB_ID must be decimal"
        );
        let job: u64 = job.parse().context("CI_JOB_ID is out of range")?;
        let trust = CacheTrust::read(&|name| process.job_var(name))?;
        let cache = process
            .job_var("KITHARA_CI_CACHE_ROOT")
            .map_or_else(|| config.host.cache_root_macos.clone(), PathBuf::from);
        let admitted = cache
            .join(trust.as_str())
            .join(format!(
                "{}-{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
            .join(".kithara-ci-leases")
            .join(format!("job-{job}"));
        let expires = deadline(process)?;
        Ok(Some(Self {
            slot,
            derived,
            alias,
            admitted,
            expires,
            job,
        }))
    }

    fn hold(&self) -> Result<[lease::Lease; 2]> {
        let held = [
            lease::hold(&self.slot).context("lease consumer Cargo slot")?,
            lease::hold(&self.derived).context("lease consumer DerivedData")?,
        ];
        ensure!(
            self.slot.join("ios-measured/rust.tar.zst").is_file(),
            "consumer handoff was reclaimed before ownership could be acquired"
        );
        let products = self.derived.join("Build/Products");
        let mut built = false;
        for entry in
            fs::read_dir(&products).context("inspect consumer Xcode products after leasing")?
        {
            let entry = entry?;
            built |= entry.file_type()?.is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "xctestrun");
        }
        ensure!(
            built,
            "consumer DerivedData was reclaimed before ownership could be acquired"
        );
        build_cache::release_ios_build(&self.slot)?;
        Ok(held)
    }

    fn transferred(&self) -> Result<bool> {
        Ok(self.admitted.try_exists()? && fs::canonicalize(&self.alias)? == self.slot)
    }

    fn serve(&self, owner: &JobOwner, ready: &mut impl Write) -> Result<()> {
        let cancel = crate::child::Cancel::install()?;
        let _holds = self.hold()?;
        ensure!(owner.keep_handoff(), "consumer job is no longer active");
        ready.write_all(b"1")?;
        ready.flush()?;
        self.wait(owner, &cancel)?;
        info!(slot = %self.slot.display(), "consumer preflight ownership released");
        Ok(())
    }

    fn wait(&self, owner: &JobOwner, cancel: &crate::child::Cancel) -> Result<()> {
        let mut checked = Instant::now();
        while SystemTime::now() < self.expires && !self.transferred()? {
            crate::child::check(Some(cancel))?;
            if checked.elapsed() >= consts::JOB_ROOM_POLL {
                if !owner.keep_handoff() {
                    break;
                }
                checked = Instant::now();
            }
            thread::sleep(consts::CACHE_READY_POLL);
        }
        Ok(())
    }
}

fn text(process: &Process, name: &str) -> Result<String> {
    process
        .job_var(name)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
        .with_context(|| format!("consumer needs {name}"))
}

fn ios_consumer_checkout(process: &Process) -> bool {
    let Some(raw) = process.job_text("GIT_CLONE_PATH") else {
        return true;
    };
    Path::new(&raw)
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some(consts::IOS_TEST_SUITE_DIR)
}

fn handoff(process: &Process) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let checkout = PathBuf::from(text(process, "GIT_CLONE_PATH")?);
    let target = PathBuf::from(text(process, "CARGO_TARGET_DIR")?);
    let parent = checkout
        .parent()
        .context("consumer checkout has no parent")?;
    ensure!(
        fs::symlink_metadata(&target)?.file_type().is_dir(),
        "consumer build root must be a real directory"
    );
    let target = fs::canonicalize(&target)?;
    let parent = fs::canonicalize(parent)?;
    ensure!(
        target.parent() == Some(parent.as_path()),
        "consumer build root must be beside its checkout"
    );
    let trust = CacheTrust::read(&|name| process.job_var(name))?;
    let scoped = fs::canonicalize(target.join(trust.as_str()))
        .context("resolve consumer trust-scoped build root")?;
    ensure!(
        scoped.parent() == Some(target.as_path()),
        "consumer trust directory leaves its build root"
    );
    let alias = scoped.join(consts::BUILD_ALIAS);
    let slot = fs::canonicalize(&alias).context("resolve consumer's published Cargo slot")?;
    ensure!(
        slot.parent() == Some(scoped.as_path()),
        "consumer build alias leaves its trust directory"
    );
    let name = slot
        .file_name()
        .and_then(|name| name.to_str())
        .context("consumer slot name is not UTF-8")?;
    ensure!(
        name.strip_prefix("apple-ios-test-")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit())),
        "consumer alias must name an iOS test slot"
    );
    let derived = build_cache::apple_derived_data_beside(&slot)
        .context("consumer slot has no paired DerivedData")?;
    ensure!(
        fs::symlink_metadata(&derived)?.file_type().is_dir(),
        "consumer's published DerivedData must be a real directory"
    );
    Ok((slot, derived, alias))
}

fn deadline(process: &Process) -> Result<SystemTime> {
    let started = OffsetDateTime::parse(&text(process, "CI_JOB_STARTED_AT")?, &Rfc3339)
        .context("parse consumer job start")?;
    let timeout: u64 = text(process, "CI_JOB_TIMEOUT")?
        .parse()
        .context("parse consumer job timeout")?;
    let expires = SystemTime::from(started)
        .checked_add(Duration::from_secs(timeout))
        .context("consumer job deadline overflow")?;
    ensure!(
        SystemTime::now() < expires,
        "consumer job deadline has expired"
    );
    Ok(expires)
}

/// Start the holder and wait for both leases before any cleanup is allowed.
/// Its pipes are private: a holder spanning runner stages must not keep the
/// source shell's job-output pipe open after preflight exits.
pub(super) fn protect(
    config: &CiConfig,
    process: &Process,
    command: &mut Command,
) -> Result<Option<PreflightOwner>> {
    let Some(consumer) = Consumer::read(config, process)? else {
        return Ok(None);
    };
    let holds = consumer.hold()?;
    let logs = config.host.host_root.join("logs");
    fs::create_dir_all(&logs)?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("consumer-preflight.log"))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log)
        .spawn()
        .context("start consumer preflight owner")?;
    let mut ready = [0];
    let result = child
        .stdout
        .take()
        .context("consumer owner has no readiness pipe")?
        .read_exact(&mut ready)
        .context("consumer owner exited before leasing its handoff");
    if result.is_err() || ready != *b"1" {
        let _ = child.kill();
        let _ = child.wait();
        result?;
        anyhow::bail!("consumer owner sent invalid readiness");
    }
    info!(slot = %consumer.slot.display(), pid = child.id(), "consumer handoff protected before cleanup");
    Ok(Some(PreflightOwner {
        child: Some(child),
        _holds: holds,
    }))
}

/// Keeps the parent-to-holder overlap until preflight succeeds. Failure kills
/// and reaps the child before releasing the parent's leases and heartbeats.
pub(super) struct PreflightOwner {
    child: Option<Child>,
    _holds: [lease::Lease; 2],
}

impl PreflightOwner {
    pub(super) fn detach(mut self) {
        self.child.take();
    }
}

impl Drop for PreflightOwner {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(super) fn serve(config: &CiConfig, process: &Process) -> Result<()> {
    let consumer =
        Consumer::read(config, process)?.context("consumer owner requires consume phase")?;
    consumer.serve(
        &JobOwner::new(process, consumer.job)?,
        &mut std::io::stdout(),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::{path::Path, process::Child};

    use super::*;
    use crate::ci::{config::fixture, process::Recording};

    fn consumer(root: &Path) -> Result<Consumer> {
        let root = fs::canonicalize(root)?;
        let target = root.join("workspaces/gitlab/group/project/99/apple-ios-test/.project.target");
        let scoped = target.join(CacheTrust::Quarantine.as_str());
        let slot = scoped.join("apple-ios-test-0");
        Ok(Consumer {
            derived: build_cache::apple_derived_data_beside(&slot)
                .context("fixture slot has a parent")?,
            slot,
            alias: scoped.join(consts::BUILD_ALIAS),
            admitted: root.join("admitted/job-29"),
            expires: SystemTime::now() + consts::GRACE,
            job: 29,
        })
    }

    fn publish(slot: &Path) -> Result<PathBuf> {
        fs::create_dir_all(slot.join("ios-measured"))?;
        fs::write(slot.join("ios-measured/rust.tar.zst"), b"archive")?;
        fs::write(slot.join(consts::IOS_BUILD_RETENTION_MARKER), b"")?;
        let derived =
            build_cache::apple_derived_data_beside(slot).context("fixture slot has a parent")?;
        fs::create_dir_all(&derived)?;
        fs::create_dir_all(derived.join("Build/Products"))?;
        fs::write(derived.join("Build/Products/suite.xctestrun"), b"tests")?;
        Ok(derived)
    }

    fn fixture_consumer(root: &Path) -> Result<Consumer> {
        let consumer = consumer(root)?;
        fs::create_dir_all(root.join("workspaces/gitlab/group/project/99/apple-ios-test/28"))?;
        publish(&consumer.slot)?;
        std::os::unix::fs::symlink(&consumer.slot, &consumer.alias)?;
        Ok(consumer)
    }

    fn wait_for(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + consts::GRACE;
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "consumer ownership did not change"
            );
            thread::sleep(consts::CHILD_POLL);
        }
    }

    struct Holder(Child);

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn start_holder(root: &Path, api: &str) -> Result<Holder> {
        let child = Command::new(std::env::current_exe()?)
            .args(kithara_devtools_context::common::child_test_args(
                module_path!(),
                "holder_process",
            ))
            .env("KITHARA_CONSUMER_TEST_ROOT", root)
            .env("KITHARA_CONSUMER_TEST_API", api)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let holder = Holder(child);
        wait_for(|| fs::read(root.join("ready")).is_ok_and(|ready| ready == b"1"));
        Ok(holder)
    }

    #[test]
    #[ignore = "run by consumer ownership tests"]
    fn holder_process() {
        let root = std::env::var_os("KITHARA_CONSUMER_TEST_ROOT").expect("holder workspace");
        let root = PathBuf::from(root);
        let owner = JobOwner {
            client: Client::new(),
            url: std::env::var("KITHARA_CONSUMER_TEST_API").unwrap(),
            id: 29,
        };
        consumer(&root)
            .unwrap()
            .serve(&owner, &mut fs::File::create(root.join("ready")).unwrap())
            .unwrap();
    }

    fn recording(root: &Path) -> Recording {
        Recording::default()
            .with_env("KITHARA_CI_PHASE", "consume")
            .with_env(
                "CI_BUILDS_DIR",
                &root.join("workspaces/gitlab").display().to_string(),
            )
            .with_env("CI_PROJECT_PATH", "group/project")
            .with_env("CI_PIPELINE_ID", "99")
            .with_env("CI_JOB_ID", "29")
            .with_env(
                "GIT_CLONE_PATH",
                &root
                    .join("workspaces/gitlab/group/project/99/apple-ios-test/28")
                    .display()
                    .to_string(),
            )
            .with_env(
                "CARGO_TARGET_DIR",
                &root
                    .join("workspaces/gitlab/group/project/99/apple-ios-test/28/../.project.target")
                    .display()
                    .to_string(),
            )
            .with_env("CI_JOB_STARTED_AT", "2026-12-13T00:00:00Z")
            .with_env("CI_JOB_TIMEOUT", "999999999")
    }

    #[test]
    fn held_handoff_survives_reclaim_and_leaves_the_slot_lock_free() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let abandoned = root.path().join("abandoned/apple-ios-test-0");
        let abandoned_derived = publish(&abandoned).unwrap();
        for slot in [&consumer.slot, &abandoned] {
            fs::File::open(slot.join(consts::IOS_BUILD_RETENTION_MARKER))
                .unwrap()
                .set_modified(SystemTime::now() - consts::IOS_BUILD_RETENTION - consts::DAY)
                .unwrap();
        }
        let roots = [
            consumer.slot.parent().unwrap().to_path_buf(),
            abandoned.parent().unwrap().to_path_buf(),
        ];
        let held = consumer.hold().unwrap();

        build_cache::reclaim_at_least(&roots, u64::MAX).unwrap();
        assert!(consumer.slot.join("ios-measured/rust.tar.zst").is_file());
        assert!(
            consumer
                .derived
                .join("Build/Products/suite.xctestrun")
                .is_file()
        );
        assert!(
            !abandoned.exists(),
            "expired unheld peers remain reclaimable"
        );
        assert!(!abandoned_derived.exists());

        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(build_cache::lock_beside(&consumer.slot))
            .unwrap();
        let slot = kithara_devtools::lock::FileLock::try_exclusive(file)
            .expect("shared leases must leave slot 0 available to the lane");
        drop((held, slot));
        build_cache::reclaim_at_least(&roots, u64::MAX).unwrap();
        assert!(!consumer.slot.exists());
        assert!(!consumer.derived.exists());
    }

    #[test]
    fn a_published_handoff_resolves_after_peer_reclaim_in_the_queue_gap() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let producer = lease::hold(&consumer.slot).unwrap();
        fs::write(consumer.slot.join(consts::IOS_BUILD_RETENTION_MARKER), b"").unwrap();
        drop(producer);

        build_cache::reclaim_at_least(&[consumer.slot.parent().unwrap().to_path_buf()], u64::MAX)
            .unwrap();

        let process = Process::recording(root.path(), recording(root.path()));
        let admitted = Consumer::read(&fixture(), &process).unwrap().unwrap();
        assert_eq!(admitted.slot, consumer.slot);
        let _holds = admitted.hold().unwrap();
    }

    #[test]
    fn only_the_validated_consumer_can_protect_an_existing_ios_handoff() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let config = fixture();
        let process = Process::recording(root.path(), recording(root.path()));
        assert_eq!(
            Consumer::read(&config, &process).unwrap().unwrap().slot,
            consumer.slot
        );
        let producer = Process::recording(
            root.path(),
            recording(root.path()).with_env("KITHARA_CI_PHASE", "produce"),
        );
        assert!(Consumer::read(&config, &producer).unwrap().is_none());
        let outside = Process::recording(
            root.path(),
            recording(root.path()).with_env("CARGO_TARGET_DIR", "/unrelated"),
        );
        assert!(Consumer::read(&config, &outside).is_err());
        let unscoped = consumer.slot.parent().unwrap().parent().unwrap();
        fs::remove_file(&consumer.alias).unwrap();
        std::os::unix::fs::symlink(&consumer.slot, unscoped.join(consts::BUILD_ALIAS)).unwrap();
        assert!(
            Consumer::read(&config, &process).is_err(),
            "an unscoped alias is not the trust-scoped handoff"
        );
        fs::remove_file(unscoped.join(consts::BUILD_ALIAS)).unwrap();
        std::os::unix::fs::symlink(&consumer.slot, &consumer.alias).unwrap();
        let local = Process::recording(root.path(), Recording::default());
        assert!(Consumer::read(&config, &local).unwrap().is_none());
        for suite in ["apple-test", "apple-test-flash-off", "apple-safari"] {
            let checkout = root
                .path()
                .join(format!("workspaces/gitlab/group/project/99/{suite}/28"));
            fs::create_dir_all(&checkout).unwrap();
            let native = Process::recording(
                root.path(),
                recording(root.path()).with_env("GIT_CLONE_PATH", checkout.to_str().unwrap()),
            );
            assert!(
                Consumer::read(&config, &native).unwrap().is_none(),
                "a native consume job must not take the iOS DerivedData handoff"
            );
        }
        fs::remove_file(consumer.slot.join("ios-measured/rust.tar.zst")).unwrap();
        assert!(
            consumer.hold().is_err(),
            "ownership cannot recreate an evicted handoff"
        );
    }

    #[test]
    fn a_reclaimed_derived_data_tree_cannot_be_recreated_as_a_valid_handoff() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        fs::remove_dir_all(&consumer.derived).unwrap();
        assert!(consumer.hold().is_err());
        assert!(!consumer.slot.join(lease::HEARTBEAT).exists());
        assert!(!consumer.derived.join(lease::HEARTBEAT).exists());
    }

    #[test]
    fn a_different_target_alias_does_not_transfer_ownership() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        fs::create_dir_all(consumer.admitted.parent().unwrap()).unwrap();
        fs::write(&consumer.admitted, b"pid=lane\n").unwrap();
        assert!(consumer.transferred().unwrap());
        fs::remove_file(&consumer.alias).unwrap();
        let other = consumer.slot.with_file_name("apple-ios-test-1");
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(other, &consumer.alias).unwrap();
        assert!(!consumer.transferred().unwrap());
    }

    #[test]
    fn failed_preflight_reaps_the_ready_child_and_releases_the_parent_overlap() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let mut config = fixture();
        config.host.host_root = root.path().to_path_buf();
        let process = Process::recording(root.path(), recording(root.path()));
        let mut command = Command::new("sh");
        command.args(["-c", "printf 1; exec sleep 30"]);
        let owner = protect(&config, &process, &mut command).unwrap().unwrap();
        let pid = owner.child.as_ref().unwrap().id();
        assert!(lease::evict(&consumer.slot).unwrap().is_none());
        drop(owner);
        assert_eq!(
            nix::sys::wait::waitpid(
                nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap()),
                Some(nix::sys::wait::WaitPidFlag::WNOHANG)
            ),
            Err(nix::errno::Errno::ECHILD)
        );
        for directory in [&consumer.slot, &consumer.derived] {
            assert!(lease::evict(directory).unwrap().is_some());
            assert!(!directory.join(lease::HEARTBEAT).exists());
        }
    }

    #[test]
    fn another_job_identity_does_not_count_as_active() {
        for (status, active) in [
            ("running", true),
            ("canceling", true),
            ("success", false),
            ("failed", false),
        ] {
            for id in [29, 30] {
                let job = Job {
                    id,
                    status: status.to_owned(),
                };
                assert_eq!(job.active_for(29), active && id == 29, "{id}: {status}");
            }
        }
    }

    #[test]
    fn an_expired_consumer_job_deadline_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        fixture_consumer(root.path()).unwrap();
        let process = Process::recording(
            root.path(),
            recording(root.path())
                .with_env("CI_JOB_STARTED_AT", "2000-01-01T00:00:00Z")
                .with_env("CI_JOB_TIMEOUT", "1"),
        );
        let error = Consumer::read(&fixture(), &process)
            .err()
            .expect("expired consumer must fail");
        assert!(
            error.to_string().contains("deadline has expired"),
            "{error:#}"
        );
    }

    #[test]
    fn uncertain_job_liveness_preserves_the_handoff() {
        let process = Process::recording(
            Path::new("."),
            Recording::default()
                .with_env("CI_API_V4_URL", "ftp://consumer.invalid")
                .with_env("CI_JOB_TOKEN", "job-token"),
        );
        let owner = JobOwner::new(&process, 29).unwrap();
        assert!(owner.active().is_err());
        assert!(
            owner.keep_handoff(),
            "an uncertain job query must preserve the handoff"
        );
    }

    /// A separate process keeps the shared leases after the preflight caller
    /// returns. Both emergency passes run with no caller-owned build lease.
    #[test]
    fn ownership_survives_preflight_and_overlaps_the_lane_without_holding_its_slot_lock() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let abandoned = root.path().join("abandoned/apple-ios-test-0");
        let abandoned_derived = publish(&abandoned).unwrap();
        for slot in [&consumer.slot, &abandoned] {
            fs::File::open(slot.join(consts::IOS_BUILD_RETENTION_MARKER))
                .unwrap()
                .set_modified(SystemTime::now() - consts::IOS_BUILD_RETENTION - consts::DAY)
                .unwrap();
        }
        let roots = [
            consumer.slot.parent().unwrap().to_path_buf(),
            abandoned.parent().unwrap().to_path_buf(),
        ];
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let api = format!("http://{}/job", server.server_addr());
        let answer = thread::spawn(move || {
            let request = server.recv_timeout(consts::GRACE).unwrap().unwrap();
            request
                .respond(tiny_http::Response::from_string(
                    r#"{"id":29,"status":"running"}"#,
                ))
                .unwrap();
        });
        let mut holder = start_holder(root.path(), &api).unwrap();
        answer.join().unwrap();

        build_cache::reclaim_at_least(&roots, u64::MAX).unwrap();
        assert!(consumer.slot.join("ios-measured/rust.tar.zst").is_file());
        assert!(
            consumer
                .derived
                .join("Build/Products/suite.xctestrun")
                .is_file()
        );
        assert!(
            !abandoned.exists(),
            "expired unheld peers remain reclaimable"
        );
        assert!(!abandoned_derived.exists());
        build_cache::reclaim_at_least(&roots, u64::MAX).unwrap();
        assert!(consumer.slot.join("ios-measured/rust.tar.zst").is_file());
        assert!(
            consumer
                .derived
                .join("Build/Products/suite.xctestrun")
                .is_file()
        );

        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(build_cache::lock_beside(&consumer.slot))
            .unwrap();
        let slot = kithara_devtools::lock::FileLock::try_exclusive(file)
            .expect("preflight must leave slot 0 available to the lane");
        let lane = consumer.hold().unwrap();
        fs::create_dir_all(consumer.admitted.parent().unwrap()).unwrap();
        fs::write(&consumer.admitted, b"pid=lane\n").unwrap();
        wait_for(|| holder.0.try_wait().unwrap().is_some());
        assert!(holder.0.wait().unwrap().success());
        assert!(lease::evict(&consumer.slot).unwrap().is_none());
        assert!(lease::evict(&consumer.derived).unwrap().is_none());
        drop((lane, slot));
        build_cache::reclaim_at_least(&roots, u64::MAX).unwrap();
        assert!(!consumer.slot.exists());
        assert!(!consumer.derived.exists());
    }

    #[test]
    fn job_liveness_releases_ended_jobs_and_rejects_another_jobs_token() {
        for (response, expected) in [
            (r#"{"id":29,"status":"running"}"#, Some(true)),
            (r#"{"id":29,"status":"canceled"}"#, Some(false)),
            (r#"{"id":30,"status":"running"}"#, Some(false)),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let owner = JobOwner {
                client: Client::new(),
                url: format!("http://{}/job", server.server_addr()),
                id: 29,
            };
            let answer = thread::spawn(move || {
                server
                    .recv()
                    .unwrap()
                    .respond(tiny_http::Response::from_string(response))
                    .unwrap();
            });
            assert_eq!(owner.active().ok(), expected);
            answer.join().unwrap();
        }
    }

    #[test]
    fn transient_startup_error_keeps_the_handoff_until_the_lane_takes_over() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let api = format!("http://{}/job", server.server_addr());
        let answer = thread::spawn(move || {
            server
                .recv()
                .unwrap()
                .respond(tiny_http::Response::empty(503))
                .unwrap();
        });
        let mut holder = start_holder(root.path(), &api).unwrap();
        answer.join().unwrap();
        assert!(lease::evict(&consumer.slot).unwrap().is_none());
        assert!(lease::evict(&consumer.derived).unwrap().is_none());
        fs::create_dir_all(consumer.admitted.parent().unwrap()).unwrap();
        fs::write(&consumer.admitted, b"pid=lane\n").unwrap();
        wait_for(|| holder.0.try_wait().unwrap().is_some());
        assert!(holder.0.wait().unwrap().success());
    }

    #[test]
    fn revoked_job_tokens_release_ownership_and_the_request_sends_the_job_token() {
        for status in [401, 403] {
            let root = tempfile::tempdir().unwrap();
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let process = Process::recording(
                root.path(),
                Recording::default()
                    .with_env("CI_API_V4_URL", &format!("http://{}", server.server_addr()))
                    .with_env("CI_JOB_TOKEN", "test-token"),
            );
            let owner = JobOwner::new(&process, 29).unwrap();
            let answer = thread::spawn(move || {
                let request = server.recv_timeout(consts::GRACE).unwrap().unwrap();
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|header| header.field.equiv("JOB-TOKEN")
                            && header.value.as_str() == "test-token")
                );
                request.respond(tiny_http::Response::empty(status)).unwrap();
            });
            assert!(!owner.keep_handoff());
            answer.join().unwrap();
        }
    }

    #[test]
    fn sigterm_releases_both_directory_leases_and_their_heartbeats() {
        let root = tempfile::tempdir().unwrap();
        let consumer = fixture_consumer(root.path()).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let api = format!("http://{}/job", server.server_addr());
        let answer = thread::spawn(move || {
            server
                .recv()
                .unwrap()
                .respond(tiny_http::Response::from_string(
                    r#"{"id":29,"status":"running"}"#,
                ))
                .unwrap();
        });
        let mut holder = start_holder(root.path(), &api).unwrap();
        answer.join().unwrap();
        for directory in [&consumer.slot, &consumer.derived] {
            assert!(lease::evict(directory).unwrap().is_none());
            assert!(directory.join(lease::HEARTBEAT).exists());
        }
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(holder.0.id()).unwrap()),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        wait_for(|| holder.0.try_wait().unwrap().is_some());
        for directory in [&consumer.slot, &consumer.derived] {
            assert!(lease::evict(directory).unwrap().is_some());
            assert!(!directory.join(lease::HEARTBEAT).exists());
        }
    }
}
