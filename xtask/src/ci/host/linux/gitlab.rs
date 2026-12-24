use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::json;

use super::{
    container::{Container, container},
    profile::{LinuxHost, RunnerTarget},
    registration::{write_kache, write_secret},
};
use crate::{
    ci::{cache::client_environment, config::CiPins, process::Process},
    consts,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credential {
    url: String,
    project: u64,
    id: u64,
    #[serde(default)]
    token: String,
    labels: BTreeSet<String>,
    #[serde(default)]
    protected: bool,
}

impl Credential {
    fn load(runner: &super::profile::LinuxRunner) -> Result<Self> {
        let RunnerTarget::Gitlab {
            url,
            project,
            token_file,
            ..
        } = &runner.target
        else {
            return Err(anyhow!("native credentials require a GitLab worker"));
        };
        let credential: Self = serde_json::from_slice(
            &fs::read(token_file)
                .with_context(|| format!("reading GitLab credential {}", token_file.display()))?,
        )
        .map_err(|error| {
            anyhow!(
                "invalid project-bound GitLab credential at {}:{}",
                error.line(),
                error.column()
            )
        })?;
        let origin = reqwest::Url::parse(url)?;
        ensure!(
            credential.project == *project && reqwest::Url::parse(&credential.url)? == origin,
            "GitLab credential belongs to another project or server"
        );
        ensure!(
            credential.id > 0,
            "GitLab credential has no runner identity"
        );
        ensure!(
            credential.labels == runner.labels.iter().cloned().collect(),
            "GitLab credential tags differ from the declared worker"
        );
        ensure!(
            !matches!(
                runner.cache_trust,
                crate::ci::environment::CacheTrust::Trusted
            ) || credential.protected,
            "trusted GitLab cache requires a protected native runner"
        );
        Ok(credential)
    }
}

struct StagedCandidate {
    rendered: String,
    original: Option<String>,
    staged_path: PathBuf,
    target_path: PathBuf,
    owned_temp: Option<tempfile::NamedTempFile>,
}

impl StagedCandidate {
    fn original(&self) -> Option<&str> {
        self.original.as_deref()
    }

    fn publish(self, backup: &Path) -> Result<()> {
        ensure!(
            read_config(&self.target_path)? == self.original,
            "native configuration changed during preparation; candidate was not applied"
        );
        ensure!(
            read_config(&self.staged_path)?.as_deref() == Some(self.rendered.as_str()),
            "staged native configuration changed before publication; candidate was not applied"
        );
        if let Some(previous) = self.original
            && previous != self.rendered
        {
            write_secret(backup, &previous)?;
        }
        if let Some(temp) = self.owned_temp {
            temp.persist(&self.target_path)
                .map_err(|error| error.error)
                .context("publish native manager configuration")?;
            Ok(())
        } else {
            fs::rename(&self.staged_path, &self.target_path)
                .context("publish native manager configuration")
        }
    }
}

/// Stage native configuration without changing the active manager.
pub(super) fn prepare(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
    cpusets: &[String],
    out: &Path,
) -> Result<()> {
    prepare_candidate(process, host, pins, cpusets, out)?;
    Ok(())
}

fn prepare_candidate(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
    cpusets: &[String],
    out: &Path,
) -> Result<StagedCandidate> {
    let manager = host
        .gitlab
        .as_ref()
        .context("profile has no GitLab manager")?;
    ensure!(
        out.is_absolute() && out != manager.config_file,
        "stage GitLab configuration at an absolute path outside its active path"
    );
    match fs::symlink_metadata(&manager.config_file) {
        Ok(metadata) => ensure!(
            !metadata.file_type().is_symlink() || manager.config_file.try_exists()?,
            "active GitLab configuration is a dangling symbolic link"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read active configuration metadata"),
    }
    let parent = out.parent().context("staged configuration has no parent")?;
    fs::create_dir_all(parent).context("create staged configuration directory")?;
    let destination = fs::canonicalize(parent)?.join(
        out.file_name()
            .context("staged configuration has no file name")?,
    );
    let active_parent = manager
        .config_file
        .parent()
        .context("active configuration has no parent")?;
    if active_parent.try_exists()? {
        ensure!(
            destination
                != fs::canonicalize(active_parent)?.join(
                    manager
                        .config_file
                        .file_name()
                        .context("active configuration has no file name")?
                ),
            "staged configuration aliases the active directory entry"
        );
    }
    if out.try_exists()? && manager.config_file.try_exists()? {
        ensure!(
            fs::canonicalize(out)? != fs::canonicalize(&manager.config_file)?,
            "staged configuration aliases the active file"
        );
    }
    let binary = manager
        .binary
        .to_str()
        .context("GitLab runner path is not UTF-8")?;
    process.require_tools(&[binary])?;
    let version = process.capture(binary, &["--version"], "read GitLab Runner version")?;
    ensure!(
        version.lines().any(|line| line
            .strip_prefix("Version:")
            .is_some_and(|value| value.trim() == pins.gitlab_runner_version)),
        "installed GitLab Runner differs from the reviewed pin"
    );
    let original = read_config(&manager.config_file)?;
    let rendered = render_configuration(host, pins, cpusets, original.as_deref())?;
    write_secret(out, &rendered)?;
    let mut command = process.command(binary);
    command
        .args(["list", "--config"])
        .arg(out)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    process.run_command(&mut command, "validate native GitLab configuration")?;
    Ok(StagedCandidate {
        rendered,
        original,
        staged_path: out.to_path_buf(),
        target_path: manager.config_file.clone(),
        owned_temp: None,
    })
}

/// Change future native admission through config reload, never by restarting jobs.
pub(super) fn install(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
    cpusets: &[String],
) -> Result<Vec<String>> {
    let manager = host
        .gitlab
        .as_ref()
        .context("profile has no GitLab manager")?;
    let state = process.capture(
        "systemctl",
        &["show", &manager.service, "--property=LoadState", "--value"],
        "read native manager unit",
    )?;
    ensure!(
        matches!(state.as_str(), "loaded" | "not-found"),
        "native manager unit is not in an installable state"
    );
    if state == "loaded" {
        let command = process.capture(
            "systemctl",
            &["show", &manager.service, "--property=ExecStart", "--value"],
            "read native manager binding",
        )?;
        let argv = command
            .split_once("argv[]=")
            .and_then(|(_, value)| value.split(" ;").next())
            .context("native manager has no explicit command binding")?;
        let words = argv.split_whitespace().collect::<Vec<_>>();
        ensure!(
            words.first().copied() == manager.binary.to_str()
                && words
                    .windows(2)
                    .any(|pair| pair[0] == "--config"
                        && Some(pair[1]) == manager.config_file.to_str()),
            "active native manager uses a different executable or configuration"
        );
    }
    let config_parent = manager
        .config_file
        .parent()
        .context("active configuration has no parent")?;
    fs::create_dir_all(config_parent).context("create active configuration directory")?;
    let owned_temp = tempfile::Builder::new()
        .prefix(".kithara-gitlab-candidate-")
        .suffix(".toml")
        .tempfile_in(config_parent)
        .context("create exclusive GitLab candidate file")?;
    let candidate_path = owned_temp.path().to_path_buf();
    let mut candidate = prepare_candidate(process, host, pins, cpusets, &candidate_path)?;
    candidate.owned_temp = Some(owned_temp);
    let backup = manager.config_file.with_extension("toml.previous");
    super::services::install_worker_slices(process, host)?;
    let mut keep = Vec::new();
    if let Some(previous) = candidate.original() {
        collect_rollback_images(previous, &mut keep)?;
    }
    match fs::read_to_string(&backup) {
        Ok(text) => collect_rollback_images(&text, &mut keep)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read native rollback metadata"),
    }
    for runner in host
        .runners
        .iter()
        .filter(|runner| matches!(runner.target, RunnerTarget::Gitlab { .. }))
    {
        write_kache(host, runner)?;
    }
    if state == "not-found" {
        fs::create_dir_all(host.cache_root.join("gitlab-manager"))?;
        fs::write(
            Path::new(consts::SERVICE_SYSTEMD_ROOT).join(&manager.service),
            unit(host)?,
        )?;
    }
    process.run(
        "systemctl",
        &["daemon-reload"],
        "load native manager resource prerequisites",
    )?;
    for runner in host
        .runners
        .iter()
        .filter(|r| matches!(r.target, RunnerTarget::Gitlab { .. }))
    {
        let parent = Container::cgroup_parent(runner);
        let max = process.capture(
            "systemctl",
            &["show", &parent, "--property=TasksMax", "--value"],
            "verify native worker PID budget",
        )?;
        ensure!(
            max == Container::PIDS_LIMIT.to_string(),
            "native worker aggregate PID budget is not installed"
        );
    }
    candidate.publish(&backup)?;
    Ok(keep)
}

fn collect_rollback_images(text: &str, keep: &mut Vec<String>) -> Result<()> {
    let value: toml::Value =
        toml::from_str(text).map_err(|_| anyhow!("invalid native rollback configuration"))?;
    if let Some(runners) = value.get("runners").and_then(toml::Value::as_array) {
        for runner in runners {
            if let Some(docker) = runner.get("docker") {
                for name in ["image", "helper_image"] {
                    if let Some(image) = docker.get(name).and_then(toml::Value::as_str) {
                        keep.push(image.to_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

fn unit(host: &LinuxHost) -> Result<String> {
    let manager = host
        .gitlab
        .as_ref()
        .context("profile has no GitLab manager")?;
    let work = host.cache_root.join("gitlab-manager");
    Ok(format!(
        "[Unit]\nDescription=Kithara GitLab Docker workers\nAfter=docker.service network-online.target\nRequires=docker.service\nWants=network-online.target\n\n[Service]\nExecStart={} run --config {} --working-directory {}\nRestart=always\nRestartSec=10\nKillSignal=SIGQUIT\n\n[Install]\nWantedBy=multi-user.target\n",
        manager.binary.display(),
        manager.config_file.display(),
        work.display()
    ))
}

fn read_config(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("reading native manager configuration"),
    }
}

fn render_configuration(
    host: &LinuxHost,
    pins: &CiPins,
    cpusets: &[String],
    original: Option<&str>,
) -> Result<String> {
    let manager = host
        .gitlab
        .as_ref()
        .context("profile has no GitLab manager")?;
    ensure!(
        host.runners.len() == cpusets.len(),
        "CPU assignments do not cover the profile"
    );
    let mut ids = BTreeSet::new();
    let mut runners = Vec::new();
    for (runner, cpuset) in host.runners.iter().zip(cpusets) {
        let RunnerTarget::Gitlab { url, ca_file, .. } = &runner.target else {
            continue;
        };
        let credential = Credential::load(runner)?;
        let origin = reqwest::Url::parse(url)?;
        ensure!(
            ids.insert((origin.to_string(), credential.id)),
            "GitLab manager cannot configure one native runner twice"
        );
        let job = container(host, runner, cpuset.clone(), pins)?;
        let mut environment = Container::environment(host, runner);
        environment.push(format!(
            "KITHARA_CACHE_TRUST={}",
            runner.cache_trust.as_str()
        ));
        environment.extend(
            client_environment(&runner.sccache_s3_env_file)?
                .into_iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        let tmpfs = Container::tmpfs();
        let (temporary, options) = tmpfs
            .split_once(':')
            .context("invalid canonical tmpfs declaration")?;
        let mut config = json!({
            "id":credential.id,"name":runner.name,"url":url,"token":credential.token,
            "executor":"docker","limit":1,"request_concurrency":1,"use_slot_cgroups":false,
            "builds_dir":Container::WORKSPACE,"cache_dir":Container::CACHE,
            "environment":environment,
            "feature_flags":{"FF_DISABLE_UMASK_FOR_DOCKER_EXECUTOR":true},
            "docker":{
                "image":job.image,"helper_image":manager.helper_image,
                "user":format!("{id}:{id}",id=consts::JOB_USER),
                "cpuset_cpus":job.cpuset,"memory":job.memory,"memory_swap":job.memory,
                "cgroup_parent":job.cgroup_parent,"service_cgroup_parent":job.cgroup_parent,
                "network_mode":job.network,"privileged":false,
                "security_opt":["no-new-privileges"],
                "pull_policy":["never"],"allowed_pull_policies":["never"],
                "devices":job.devices.iter().map(|path|path.to_string_lossy()).collect::<Vec<_>>(),
                "group_add":job.groups.iter().map(u32::to_string).collect::<Vec<_>>(),
                "volumes":job.mounts.iter().map(|mount|format!("{}:{}:{}",mount.source,mount.target,if mount.read_only{"ro"}else{"rw"})).collect::<Vec<_>>(),
                "tmpfs":{temporary:options},
                "ulimit":{"nice":format!("{limit}:{limit}",limit=Container::NICE_LIMIT)}
            }
        });
        if let Some(quota) = job.cpu_quota {
            config["docker"]["cpus"] = json!(quota.to_string());
        }
        if let Some(ca_file) = ca_file {
            config["tls-ca-file"] = json!(ca_file);
        }
        runners.push(toml::Value::try_from(config)?);
    }
    ensure!(!runners.is_empty(), "profile has no GitLab workers");
    let mut document: toml::Table = match original {
        Some(text) => toml::from_str(text).map_err(|error: toml::de::Error| {
            anyhow!(
                "invalid installed GitLab configuration at {:?}",
                error.span()
            )
        })?,
        None => toml::Table::new(),
    };
    if let Some(existing) = document.get("runners") {
        for existing in existing
            .as_array()
            .context("installed runners must be an array")?
        {
            let url = existing
                .get("url")
                .and_then(toml::Value::as_str)
                .context("installed runner has no server")?;
            let id = existing
                .get("id")
                .and_then(toml::Value::as_integer)
                .context("installed runner has no identity")?;
            ensure!(
                id > 0
                    && ids.contains(&(reqwest::Url::parse(url)?.to_string(), u64::try_from(id)?)),
                "installed GitLab configuration contains workers outside this profile"
            );
            let current = existing
                .get("token")
                .and_then(toml::Value::as_str)
                .context("installed native runner has no authentication token")?;
            ensure!(
                !current.trim().is_empty(),
                "installed native runner token is empty"
            );
            let replacement = runners
                .iter_mut()
                .find(|candidate| {
                    candidate.get("id").and_then(toml::Value::as_integer) == Some(id)
                        && candidate
                            .get("url")
                            .and_then(toml::Value::as_str)
                            .is_some_and(|value| {
                                reqwest::Url::parse(value).ok() == reqwest::Url::parse(url).ok()
                            })
                })
                .context("installed native runner has no declared replacement")?
                .as_table_mut()
                .context("native runner must be a table")?;
            for field in ["token", "token_obtained_at", "token_expires_at"] {
                if let Some(value) = existing.get(field) {
                    replacement.insert(field.to_owned(), value.clone());
                }
            }
        }
    }
    ensure!(
        runners.iter().all(|runner| runner
            .get("token")
            .and_then(toml::Value::as_str)
            .is_some_and(|token| !token.trim().is_empty())),
        "new native workers require an issued authentication token"
    );
    document.insert(
        "concurrent".to_owned(),
        toml::Value::Integer(i64::try_from(runners.len())?),
    );
    document.insert("runners".to_owned(), toml::Value::Array(runners));
    toml::to_string(&document).context("serialize native GitLab configuration")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::{
        config::fixture, host::linux::profile::tests::gitlab_fixture, process::Recording,
    };

    fn configuration(host: &LinuxHost, pins: &CiPins, cpusets: &[String]) -> Result<String> {
        let original = read_config(&host.gitlab.as_ref().unwrap().config_file)?;
        render_configuration(host, pins, cpusets, original.as_deref())
    }

    fn setup(directory: &Path) -> LinuxHost {
        let mut host = gitlab_fixture();
        host.cache_root = directory.join("cache");
        let manager = host.gitlab.as_mut().unwrap();
        manager.config_file = directory.join("installed.toml");
        let store = directory.join("review.env");
        write_secret(&store, "SCCACHE_BUCKET=kithara-review\nSCCACHE_ENDPOINT=http://cache:9000\nSCCACHE_REGION=us-east-1\nSCCACHE_S3_USE_SSL=false\nAWS_ACCESS_KEY_ID=key\nAWS_SECRET_ACCESS_KEY=secret\nAWS_EC2_METADATA_DISABLED=true\n").unwrap();
        for (index, runner) in host.runners.iter_mut().enumerate() {
            runner.sccache_s3_env_file = store.clone();
            let RunnerTarget::Gitlab {
                url,
                project,
                token_file,
                ..
            } = &mut runner.target
            else {
                panic!("GitLab fixture");
            };
            *token_file = directory.join(format!("runner-{index}.json"));
            write_secret(token_file, &json!({"url":url,"project":project,"id":index+1,"token":format!("glrt-fixture-{index}"),"labels":runner.labels,"protected":false}).to_string()).unwrap();
        }
        host
    }

    #[test]
    fn staging_rejects_physical_active_aliases_and_preserves_installed_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = setup(directory.path());
        let pins = fixture().pins;
        let cpusets = ["0,1".into(), "2,3".into()];
        let installed = host.gitlab.as_ref().unwrap().config_file.clone();
        let before = configuration(&host, &pins, &cpusets).unwrap();
        write_secret(&installed, &before).unwrap();
        let metadata = fs::metadata(&installed).unwrap();
        host.runners[0].memory = "8g".to_owned();
        fs::create_dir(directory.path().join("subdir")).unwrap();
        let mut aliases = vec![directory.path().join("subdir/../installed.toml")];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(directory.path(), directory.path().join("alias")).unwrap();
            aliases.push(directory.path().join("alias/installed.toml"));
            std::os::unix::fs::symlink(&installed, directory.path().join("linked.toml")).unwrap();
            aliases.push(directory.path().join("linked.toml"));
        }
        for alias in aliases {
            let process = Process::recording(directory.path(), Recording::default());
            let result = prepare(&process, &host, &pins, &cpusets, &alias);
            assert_eq!(fs::read_to_string(&installed).unwrap(), before);
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("aliases the active")
            );
            let after = fs::metadata(&installed).unwrap();
            assert_eq!(metadata.modified().unwrap(), after.modified().unwrap());
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                assert_eq!(
                    (
                        metadata.ino(),
                        metadata.mode(),
                        metadata.ctime(),
                        metadata.ctime_nsec()
                    ),
                    (after.ino(), after.mode(), after.ctime(), after.ctime_nsec())
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_rejects_a_dangling_active_link_without_materializing_its_target() {
        use std::os::unix::fs::MetadataExt as _;

        let directory = tempfile::tempdir().unwrap();
        let host = setup(directory.path());
        let pins = fixture().pins;
        let installed = host.gitlab.as_ref().unwrap().config_file.clone();
        let target = directory.path().join("future/active.toml");
        std::os::unix::fs::symlink(&target, &installed).unwrap();
        assert!(!target.exists());
        let before = fs::symlink_metadata(&installed).unwrap();
        let process = Process::recording(directory.path(), Recording::default());
        let error = prepare(
            &process,
            &host,
            &pins,
            &["0,1".into(), "2,3".into()],
            &target,
        )
        .unwrap_err();
        assert!(error.to_string().contains("dangling symbolic link"));
        assert!(!target.exists());
        assert!(!target.parent().unwrap().exists());
        assert_eq!(fs::read_link(&installed).unwrap(), target);
        let after = fs::symlink_metadata(&installed).unwrap();
        assert_eq!(
            (
                before.ino(),
                before.mode(),
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec()
            ),
            (
                after.ino(),
                after.mode(),
                after.mtime(),
                after.mtime_nsec(),
                after.ctime(),
                after.ctime_nsec()
            )
        );
    }

    #[test]
    fn native_configuration_rejects_unprotected_or_foreign_workers() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = setup(directory.path());
        for runner in &mut host.runners {
            runner.cache_trust = crate::ci::environment::CacheTrust::Trusted;
        }
        let error =
            configuration(&host, &fixture().pins, &["0,1".into(), "2,3".into()]).unwrap_err();
        assert!(error.to_string().contains("protected native runner"));

        let directory = tempfile::tempdir().unwrap();
        let host = setup(directory.path());
        let RunnerTarget::Gitlab {
            project,
            token_file,
            ..
        } = &host.runners[0].target
        else {
            panic!("GitLab fixture");
        };
        let mut credential: serde_json::Value =
            serde_json::from_slice(&fs::read(token_file).unwrap()).unwrap();
        credential["project"] = json!(*project + 1);
        write_secret(token_file, &credential.to_string()).unwrap();
        let error =
            configuration(&host, &fixture().pins, &["0,1".into(), "2,3".into()]).unwrap_err();
        assert!(error.to_string().contains("another project or server"));

        let directory = tempfile::tempdir().unwrap();
        let host = setup(directory.path());
        let installed = host.gitlab.as_ref().unwrap().config_file.clone();
        let RunnerTarget::Gitlab { url, .. } = &host.runners[0].target else {
            panic!("GitLab fixture");
        };
        let foreign = format!("[[runners]]\nurl = {url:?}\nid = 99\ntoken = 'foreign-token'\n");
        write_secret(&installed, &foreign).unwrap();
        let error =
            configuration(&host, &fixture().pins, &["0,1".into(), "2,3".into()]).unwrap_err();
        assert!(error.to_string().contains("workers outside this profile"));
        assert_eq!(fs::read_to_string(&installed).unwrap(), foreign);
    }

    #[test]
    fn publish_rejects_configuration_drift_after_preparation() {
        for (active, staged, previous_backup, rejection) in [
            (
                "concurrent update",
                "replacement",
                None,
                "native configuration changed during preparation; candidate was not applied",
            ),
            (
                "initial",
                "changed staged content",
                Some("existing backup"),
                "staged native configuration changed before publication; candidate was not applied",
            ),
            (
                "initial",
                "changed staged content",
                None,
                "staged native configuration changed before publication; candidate was not applied",
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let installed = directory.path().join("installed.toml");
            let backup = installed.with_extension("previous");
            let candidate = StagedCandidate {
                original: Some("initial".into()),
                rendered: "replacement".into(),
                staged_path: directory.path().join("candidate.toml"),
                target_path: installed.clone(),
                owned_temp: None,
            };
            write_secret(&candidate.staged_path, staged).unwrap();
            write_secret(&installed, active).unwrap();
            if let Some(previous) = previous_backup {
                write_secret(&backup, previous).unwrap();
            }
            let error = candidate.publish(&backup).unwrap_err();
            assert_eq!(error.to_string(), rejection);
            assert_eq!(fs::read_to_string(&installed).unwrap(), active);
            if let Some(previous) = previous_backup {
                assert_eq!(fs::read_to_string(&backup).unwrap(), previous);
            } else {
                assert!(!backup.exists());
            }
        }
    }
}
