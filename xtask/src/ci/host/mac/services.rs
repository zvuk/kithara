use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::{
    ci::{
        bridge,
        config::{CiConfig, StagedToml},
        process::{Process, path_text, require_platform},
    },
    consts,
};

pub(super) struct ServiceInstaller<'a> {
    config: &'a CiConfig,
    process: &'a Process,
}

impl<'a> ServiceInstaller<'a> {
    const BINARY_NAME: &'static str = "kithara-ci";
    const HOST_CONFIG_NAME: &'static str = "mac-host.toml";
    const PINS_NAME: &'static str = "pins.toml";

    pub(super) const fn new(config: &'a CiConfig, process: &'a Process) -> Self {
        Self { config, process }
    }

    pub(super) fn install(&self, config_path: &Path, pins_path: &Path) -> Result<()> {
        require_platform("macos", "service installation supports macOS only")?;
        self.require_root()?;
        self.ensure_sync_user()?;
        self.ensure_layout()?;
        Self::validate_inputs(config_path, pins_path)?;
        self.install_artifacts_with_rollback()?;
        info!(
            binary = %self.installed_binary().display(),
            "root-owned CI services installed"
        );
        Ok(())
    }

    fn install_artifacts_with_rollback(&self) -> Result<()> {
        let mut committed = Vec::new();
        let outcome = (|| -> Result<()> {
            backup_for_rollback(&mut committed, self.installed_binary())?;
            self.install_binary()?;

            for name in ["cleanup", "health"] {
                backup_for_rollback(
                    &mut committed,
                    self.agent_root()
                        .join(format!("com.zvuk.kithara-ci.{name}.plist")),
                )?;
            }
            self.install_maintenance_agents()?;

            backup_for_rollback(
                &mut committed,
                self.service_root()
                    .join("bridge/com.zvuk.kithara-ci.bridge.plist.pending"),
            )?;
            self.stage_bridge_agent()?;

            self.publish_config_and_pins()
        })();
        match outcome {
            Ok(()) => {
                remove_backups_best_effort(committed.into_iter().filter_map(|(_, backup)| backup));
                Ok(())
            }
            Err(error) => Err(rollback_committed(committed, error)),
        }
    }

    /// Puts this executable where control jobs and the periodic agents run it
    /// from, so they run the default branch's code rather than the code of the
    /// last provisioning pass.
    pub(super) fn replace_binary(&self) -> Result<()> {
        require_platform("macos", "service installation supports macOS only")?;
        let source = std::env::current_exe().context("resolving current CI executable")?;
        let target = self.replaceable_binary();
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        replace_executable(&source, &target)?;
        info!(binary = %target.display(), "replaceable CI executable updated");
        Ok(())
    }

    /// Replace the shared CI executable and run `publish` to install its
    /// matching host config, pins, and services. If `publish` fails, restore
    /// the previous shared executable atomically and surface any rollback
    /// failure in the returned error. On the success path there is a brief
    /// window between updating the shared executable and `publish` committing
    /// the matching host config and pins.
    pub(super) fn replace_binary_with_rollback<F>(&self, publish: F) -> Result<()>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        require_platform("macos", "service installation supports macOS only")?;
        let target = self.replaceable_binary();
        let backup = backup_existing_file(&target)?;
        if let Err(error) = self.replace_binary() {
            if let Some(backup) = backup
                && let Err(cleanup) = remove_file_if_exists(&backup)
            {
                return Err(error.context(format!(
                    "cleanup of backup {} also failed: {cleanup:#}",
                    backup.display()
                )));
            }
            return Err(error);
        }
        match publish(&target) {
            Ok(()) => {
                remove_backups_best_effort(backup);
                Ok(())
            }
            Err(error) => {
                if let Err(rollback) = rollback_file(&target, backup.as_deref()) {
                    return Err(anyhow::anyhow!("{error:#}; {rollback:#}"));
                }
                Err(error)
            }
        }
    }

    pub(super) fn install_cache(&self, binary_directory: &Path) -> Result<()> {
        require_platform("macos", "service installation supports macOS only")?;
        let root = self.service_root().join("ci-cache");
        fs::create_dir_all(root.join("admin-home/.config"))?;
        let settings = fs::read_to_string(root.join("macos.env"))
            .context("read native cache scopes and budgets")?;
        let definition = super::cache::launchd(self.config, binary_directory, &settings)?;
        self.write_agent("cache", &definition)
    }

    pub(super) fn activate_bridge(&self) -> Result<()> {
        require_platform("macos", "service installation supports macOS only")?;
        self.require_root()?;
        let bridge = self.service_root().join("bridge");
        let config = bridge.join("config.toml");
        let pending = bridge.join("com.zvuk.kithara-ci.bridge.plist.pending");
        if !config.is_file() {
            bail!("missing bridge configuration: {}", config.display());
        }
        if !pending.is_file() {
            bail!("missing staged bridge service: {}", pending.display());
        }
        self.require_private_sync_file(&config)?;
        for secret in bridge::secret_files(&config)? {
            self.require_private_sync_file(&secret)?;
        }
        let binary = self.installed_binary();
        self.process.run(
            path_text(&binary)?,
            &["ci", "bridge", "validate", "--config", path_text(&config)?],
            "validate repository bridge configuration",
        )?;
        let destination = Path::new("/Library/LaunchDaemons/com.zvuk.kithara-ci.bridge.plist");
        self.install_file(&pending, destination, "0644", "root")?;
        let service = "system/com.zvuk.kithara-ci.bridge";
        let _ = self
            .process
            .command("/bin/launchctl")
            .args(["bootout", service])
            .status();
        self.process.run(
            "/bin/launchctl",
            &["bootstrap", "system", path_text(destination)?],
            "activate repository bridge",
        )?;
        self.process.run(
            "/bin/launchctl",
            &["enable", service],
            "enable repository bridge",
        )?;
        self.process.run(
            "/bin/launchctl",
            &["kickstart", "-k", service],
            "start repository bridge",
        )?;
        info!("repository bridge activated");
        Ok(())
    }

    fn require_root(&self) -> Result<()> {
        let uid = self
            .process
            .capture("/usr/bin/id", &["-u"], "current user id")?;
        if uid != "0" {
            bail!("run this command with sudo");
        }
        Ok(())
    }

    fn ensure_sync_user(&self) -> Result<()> {
        let user = &self.config.host.sync_user;
        let uid = self.config.host.sync_uid.to_string();
        let home = self.sync_home();
        let owner = self
            .process
            .capture(
                "/usr/bin/dscl",
                &[".", "-search", "/Users", "UniqueID", &uid],
                "lookup synchronization UID",
            )
            .unwrap_or_default();
        if let Some(existing) = owner.split_whitespace().next()
            && existing != user
        {
            bail!(
                "UID {} already belongs to {existing}",
                self.config.host.sync_uid
            );
        }
        let exists = self
            .process
            .command("/usr/bin/id")
            .arg(user)
            .status()
            .is_ok_and(|status| status.success());
        if !exists {
            let record = format!("/Users/{user}");
            let home = home.to_str().context("synchronization home is not UTF-8")?;
            for args in [
                vec![".", "-create", &record],
                vec![
                    ".",
                    "-create",
                    &record,
                    "RealName",
                    "Kithara Repository Sync",
                ],
                vec![".", "-create", &record, "UniqueID", &uid],
                vec![".", "-create", &record, "PrimaryGroupID", "20"],
                vec![".", "-create", &record, "NFSHomeDirectory", home],
                vec![".", "-create", &record, "UserShell", "/usr/bin/false"],
                vec![".", "-create", &record, "IsHidden", "1"],
            ] {
                let mut command = self.process.command("/usr/bin/dscl");
                command.args(args);
                self.process
                    .run_command(&mut command, "create synchronization user")?;
            }
        }
        let actual_uid =
            self.process
                .capture("/usr/bin/id", &["-u", user], "verify synchronization user")?;
        if actual_uid != uid {
            bail!("{user} has UID {actual_uid}, expected {uid}");
        }
        Ok(())
    }

    fn ensure_layout(&self) -> Result<()> {
        for (path, mode, owner) in [
            (self.service_root().join("bin"), "0755", "root"),
            (self.service_root().join("bridge"), "0755", "root"),
            (
                self.service_root().join("bridge/logs"),
                "0750",
                self.config.host.sync_user.as_str(),
            ),
            (
                self.service_root().join("bridge/secrets"),
                "0700",
                self.config.host.sync_user.as_str(),
            ),
            (
                self.service_root().join("bridge/state"),
                "0700",
                self.config.host.sync_user.as_str(),
            ),
            (
                self.sync_home(),
                "0700",
                self.config.host.sync_user.as_str(),
            ),
            (self.agent_root(), "0755", self.config.host.ci_user.as_str()),
        ] {
            self.install_directory(&path, mode, owner)?;
        }
        let log = self.service_root().join("bridge/logs/bridge.log");
        if !log.exists() {
            self.install_empty_file(&log, "0640", &self.config.host.sync_user)?;
        }
        Ok(())
    }

    fn install_binary(&self) -> Result<()> {
        let source = std::env::current_exe().context("resolving current CI executable")?;
        let installed = self.installed_binary();
        stage_and_rename(&installed, |staged| {
            fs::copy(&source, staged)
                .with_context(|| format!("copying {} to {}", source.display(), staged.display()))?;
            let staged_text = path_text(staged)?;
            self.process.run(
                "/usr/sbin/chown",
                &["root:wheel", staged_text],
                "set installed CI executable ownership",
            )?;
            self.process.run(
                "/bin/chmod",
                &["0755", staged_text],
                "set installed CI executable permissions",
            )
        })?;
        let shared = self.config.host.host_root.join("toolchains/shared-bin");
        self.install_directory(&shared, "0755", &self.config.host.ci_user)?;
        let shared_binary = shared.join(Self::BINARY_NAME);
        if same_path(&source, &shared_binary) {
            self.process.run(
                "/usr/sbin/chown",
                &[
                    &format!("{}:staff", self.config.host.ci_user),
                    path_text(&shared_binary)?,
                ],
                "set shared CI executable ownership",
            )?;
            self.process.run(
                "/bin/chmod",
                &["0755", path_text(&shared_binary)?],
                "set shared CI executable permissions",
            )
        } else {
            self.install_file(&source, &shared_binary, "0755", &self.config.host.ci_user)
        }
    }

    fn validate_inputs(config_path: &Path, pins_path: &Path) -> Result<()> {
        for (label, path) in [
            ("CI host profile", config_path),
            ("CI build pins", pins_path),
        ] {
            if !path.is_file() {
                bail!("missing {label}: {}", path.display());
            }
        }
        Ok(())
    }

    fn stage_config_and_pins(&self) -> Result<Vec<StagedToml>> {
        let shared = self.config.host.host_root.join("toolchains/shared-bin");
        let ci_owner = format!("{}:staff", self.config.host.ci_user);
        let staged_entries = vec![
            (
                self.config.host.stage(&self.installed_config())?,
                "root:wheel",
                "set installed CI config ownership",
                "set installed CI config permissions",
            ),
            (
                self.config
                    .host
                    .stage(&shared.join(Self::HOST_CONFIG_NAME))?,
                ci_owner.as_str(),
                "set shared CI config ownership",
                "set shared CI config permissions",
            ),
            (
                self.config.pins.stage(&self.installed_pins())?,
                "root:wheel",
                "set installed CI pins ownership",
                "set installed CI pins permissions",
            ),
            (
                self.config.pins.stage(&shared.join(Self::PINS_NAME))?,
                ci_owner.as_str(),
                "set shared CI pins ownership",
                "set shared CI pins permissions",
            ),
        ];

        for (staged, owner, chown_step, chmod_step) in &staged_entries {
            let staged_path = path_text(staged.path())?;
            self.process
                .run("/usr/sbin/chown", &[owner, staged_path], chown_step)?;
            self.process
                .run("/bin/chmod", &["0644", staged_path], chmod_step)?;
        }

        Ok(staged_entries
            .into_iter()
            .map(|(file, _, _, _)| file)
            .collect())
    }

    /// Stage and publish all host-config and pins files together as the final
    /// operation of root service installation. Every file is staged and
    /// permissioned before any live target is touched; if any persist or the
    /// final `/etc/kithara-ci/mac-host.toml` move fails, every already-committed
    /// file under `host_root` is rolled back from its same-directory backup so
    /// binary rollback sees a consistent previous tuple.
    fn publish_config_and_pins(&self) -> Result<()> {
        let files = self.stage_config_and_pins()?;
        let lane_config = Path::new(consts::MAC_CONFIG_PATH);
        let lane_staged = staged_path_for(lane_config)?;
        self.install_directory(Path::new(consts::LANE_CONFIG_DIR), "0755", "root")?;

        let lane_staged_text = path_text(&lane_staged)?.to_owned();
        let lane_config_text = path_text(lane_config)?;
        let outcome = (|| -> Result<()> {
            self.install_file(files[0].path(), &lane_staged, "0644", "root")?;
            commit_staged_files(files, || {
                self.process.run(
                    "/bin/mv",
                    &["-f", &lane_staged_text, lane_config_text],
                    "publish lane CI host config",
                )
            })
        })();
        if let Err(error) = outcome {
            if let Err(cleanup) = remove_file_if_exists(&lane_staged) {
                return Err(anyhow::anyhow!(
                    "{error:#}; cleanup of staged lane config {} also failed: {cleanup:#}",
                    lane_staged.display()
                ));
            }
            return Err(error);
        }
        Ok(())
    }

    fn install_maintenance_agents(&self) -> Result<()> {
        let binary = self.replaceable_binary().display().to_string();
        let config = self.installed_config().display().to_string();
        let pins = self.installed_pins().display().to_string();
        let logs = &self.config.host.host_root.join("logs");
        let path = self.config.host.agent_path(&self.ci_home());
        let cleanup = launchd(
            "com.zvuk.kithara-ci.cleanup",
            &[
                "/usr/bin/env",
                &binary,
                "ci",
                "host",
                "mac",
                "--config",
                &config,
                "--pins",
                &pins,
                "cleanup",
            ],
            &logs.join("cleanup.log"),
            &path,
            // Every five minutes, because the host spends faster than that.
            // Under a build this volume loses about 2.7 GB a minute — measured
            // dropping from 53 to 31 GB free in eight minutes — so a quarter of
            // an hour is enough to fall from a healthy 45 GB to the refusal
            // threshold. At fifteen minutes the pass was measured *starting* at
            // 12.5 GB, already refusing work: it arrived at the wreck instead
            // of preventing it. A pass over a volume already inside its budget
            // costs nothing (`freed_bytes=0`, well under a second), so the
            // frequency is only paid for when it is needed.
            "<key>StartInterval</key><integer>300</integer>",
        );
        let health = launchd(
            "com.zvuk.kithara-ci.health",
            &[
                "/usr/bin/env",
                &binary,
                "ci",
                "host",
                "mac",
                "--config",
                &config,
                "--pins",
                &pins,
                "health",
            ],
            &logs.join("health.log"),
            &path,
            "<key>StartInterval</key><integer>300</integer>",
        );
        self.write_agent("cleanup", &cleanup)?;
        self.write_agent("health", &health)?;
        // Writing the plist is half the job: launchd keeps the definition it
        // loaded until something replaces it, and this runs as root, outside
        // the GUI domain the agents live in. The cleanup agent on this host
        // ran once an hour for days from an older definition while the file
        // beside it asked for every five minutes.
        info!("maintenance agents staged; load them with `ci host mac activate` as the CI user");
        Ok(())
    }

    /// The daemon runs the copy under `toolchains/shared-bin`, the one the CI
    /// user can replace, for the same reason the maintenance agents do: every
    /// fix to the bridge otherwise needs a password, and the bridge is the part
    /// that gets fixed while it is being brought up. The secrets stay out of
    /// reach — they belong to the sync user, and the CI user cannot read them.
    fn stage_bridge_agent(&self) -> Result<()> {
        let binary = self
            .config
            .host
            .host_root
            .join("toolchains/shared-bin")
            .join(Self::BINARY_NAME)
            .display()
            .to_string();
        let config = self
            .service_root()
            .join("bridge/config.toml")
            .display()
            .to_string();
        let log = self.service_root().join("bridge/logs/bridge.log");
        let plist = bridge_launchd(
            &binary,
            &config,
            &log,
            self.config.host.log_limit_bytes,
            &self.config.host.agent_path(&self.sync_home()),
            &self.config.host.sync_user,
        );
        let pending = self
            .service_root()
            .join("bridge/com.zvuk.kithara-ci.bridge.plist.pending");
        stage_and_rename(&pending, |staged| {
            fs::write(staged, &plist)
                .with_context(|| format!("writing pending bridge service {}", staged.display()))?;
            self.process.run(
                "/usr/sbin/chown",
                &["root:wheel", path_text(staged)?],
                "set bridge service ownership",
            )
        })
    }

    #[cfg(unix)]
    fn require_private_sync_file(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let metadata = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
        if metadata.uid() != self.config.host.sync_uid {
            bail!(
                "{} must be owned by UID {}",
                path.display(),
                self.config.host.sync_uid
            );
        }
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "{} must not be accessible by group or others",
                path.display()
            );
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn require_private_sync_file(&self, _path: &Path) -> Result<()> {
        bail!("bridge activation requires Unix ownership metadata")
    }

    fn write_agent(&self, name: &str, contents: &str) -> Result<()> {
        let path = self
            .agent_root()
            .join(format!("com.zvuk.kithara-ci.{name}.plist"));
        stage_and_rename(&path, |staged| {
            fs::write(staged, contents)
                .with_context(|| format!("writing launch agent {}", staged.display()))?;
            let staged_text = path_text(staged)?;
            self.process.run(
                "/usr/sbin/chown",
                &[&format!("{}:staff", self.config.host.ci_user), staged_text],
                "set launch agent ownership",
            )?;
            self.process.run(
                "/bin/chmod",
                &["0644", staged_text],
                "set launch agent permissions",
            )
        })
    }

    fn install_directory(&self, path: &Path, mode: &str, owner: &str) -> Result<()> {
        self.process.run(
            "/usr/bin/install",
            &[
                "-d",
                "-m",
                mode,
                "-o",
                owner,
                "-g",
                if owner == "root" { "wheel" } else { "staff" },
                path_text(path)?,
            ],
            "install service directory",
        )
    }

    fn install_file(&self, source: &Path, target: &Path, mode: &str, owner: &str) -> Result<()> {
        self.process.run(
            "/usr/bin/install",
            &[
                "-m",
                mode,
                "-o",
                owner,
                "-g",
                if owner == "root" { "wheel" } else { "staff" },
                path_text(source)?,
                path_text(target)?,
            ],
            "install service file",
        )
    }

    fn install_empty_file(&self, target: &Path, mode: &str, owner: &str) -> Result<()> {
        self.install_file(Path::new("/dev/null"), target, mode, owner)
    }

    fn service_root(&self) -> PathBuf {
        self.config.host.host_root.join("services")
    }

    delegate::delegate! {
        to self {
            #[expr($.join("bin").join(Self::BINARY_NAME))]
            #[call(service_root)]
            fn installed_binary(&self) -> PathBuf;
            #[expr($.join(Self::HOST_CONFIG_NAME))]
            #[call(service_root)]
            fn installed_config(&self) -> PathBuf;
            #[expr($.join(Self::PINS_NAME))]
            #[call(service_root)]
            fn installed_pins(&self) -> PathBuf;
            #[expr($.join("Library/LaunchAgents"))]
            #[call(ci_home)]
            fn agent_root(&self) -> PathBuf;
        }
    }

    /// The copy the CI user can replace, which is what the periodic agents run.
    ///
    /// `services/bin` is `root:wheel`, so a fix to cleanup or health reaches
    /// the host only through an operator with a password. That is how a broken
    /// cleanup stayed broken: the repository had the fix and the mac kept
    /// running the binary from before it. The bridge daemon already runs from
    /// here for exactly this reason.
    pub(super) fn replaceable_binary(&self) -> PathBuf {
        self.config
            .host
            .host_root
            .join("toolchains/shared-bin")
            .join(Self::BINARY_NAME)
    }

    fn ci_home(&self) -> PathBuf {
        self.config
            .host
            .host_root
            .join("home")
            .join(&self.config.host.ci_user)
    }

    fn sync_home(&self) -> PathBuf {
        self.config
            .host
            .host_root
            .join("home")
            .join(&self.config.host.sync_user)
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (fs::canonicalize(left), fs::canonicalize(right)),
            (Ok(a), Ok(b)) if a == b
        )
}

fn sibling_path(target: &Path, role: &str) -> Result<PathBuf> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .with_context(|| format!("path has no parent directory: {}", target.display()))?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("path has no UTF-8 file name: {}", target.display()))?;
    Ok(parent.join(format!(".{name}.{role}.{}", std::process::id())))
}

fn backup_path_for(target: &Path) -> Result<PathBuf> {
    sibling_path(target, "previous")
}

fn staged_path_for(target: &Path) -> Result<PathBuf> {
    sibling_path(target, "staged")
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

fn backup_existing_file(target: &Path) -> Result<Option<PathBuf>> {
    if !target.is_file() {
        return Ok(None);
    }
    let backup = backup_path_for(target)?;
    remove_file_if_exists(&backup)?;
    fs::hard_link(target, &backup).with_context(|| {
        format!(
            "preserving previous {} at {}",
            target.display(),
            backup.display()
        )
    })?;
    Ok(Some(backup))
}

fn remove_backups_best_effort(backups: impl IntoIterator<Item = PathBuf>) {
    for backup in backups {
        if let Err(error) = remove_file_if_exists(&backup) {
            warn!(
                path = %backup.display(),
                %error,
                "failed to remove post-commit backup file; publication already succeeded"
            );
        }
    }
}

fn backup_for_rollback(
    committed: &mut Vec<(PathBuf, Option<PathBuf>)>,
    target: PathBuf,
) -> Result<()> {
    let backup = backup_existing_file(&target)?;
    committed.push((target, backup));
    Ok(())
}

fn rollback_file(target: &Path, backup: Option<&Path>) -> Result<()> {
    backup.map_or_else(
        || {
            remove_file_if_exists(target).with_context(|| {
                format!(
                    "rollback failed removing newly installed {}",
                    target.display()
                )
            })
        },
        |backup| {
            fs::rename(backup, target).with_context(|| {
                format!(
                    "rollback failed restoring {} to {}",
                    backup.display(),
                    target.display()
                )
            })?;
            // POSIX rename(2) is a no-op when both names refer to the same inode.
            remove_file_if_exists(backup).with_context(|| {
                format!(
                    "rollback failed cleaning redundant backup {}",
                    backup.display()
                )
            })
        },
    )
}

fn rollback_committed(
    committed: Vec<(PathBuf, Option<PathBuf>)>,
    error: anyhow::Error,
) -> anyhow::Error {
    let mut rollback_errors = Vec::new();
    for (target, backup) in committed.into_iter().rev() {
        if let Err(rollback) = rollback_file(&target, backup.as_deref()) {
            rollback_errors.push(format!("{rollback:#}"));
        }
    }
    if rollback_errors.is_empty() {
        return error;
    }
    anyhow::anyhow!("{error:#}; {}", rollback_errors.join("; "))
}

fn persist_with_backup(entry: StagedToml) -> Result<(PathBuf, Option<PathBuf>)> {
    let target = entry.target.clone();
    let backup = backup_existing_file(&target)?;
    match entry.persist() {
        Ok(()) => Ok((target, backup)),
        Err(error) => {
            if let Some(backup) = backup
                && let Err(cleanup) = remove_file_if_exists(&backup)
            {
                return Err(anyhow::anyhow!(
                    "{error:#}; cleanup of backup {} failed: {cleanup:#}",
                    backup.display()
                ));
            }
            Err(error)
        }
    }
}

fn commit_staged_files<F>(staged: Vec<StagedToml>, finalize: F) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let mut committed = Vec::with_capacity(staged.len());
    for entry in staged {
        match persist_with_backup(entry) {
            Ok(record) => committed.push(record),
            Err(error) => return Err(rollback_committed(committed, error)),
        }
    }
    if let Err(error) = finalize() {
        return Err(rollback_committed(committed, error));
    }
    remove_backups_best_effort(committed.into_iter().filter_map(|(_, backup)| backup));
    Ok(())
}

fn stage_and_rename(target: &Path, write_staged: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let staged = staged_path_for(target)?;
    remove_file_if_exists(&staged)?;
    let outcome = (|| -> Result<()> {
        write_staged(&staged)?;
        fs::rename(&staged, target).with_context(|| format!("replacing {}", target.display()))
    })();
    if let Err(error) = outcome {
        if let Err(cleanup) = remove_file_if_exists(&staged) {
            return Err(anyhow::anyhow!(
                "{error:#}; cleanup of staged {} also failed: {cleanup:#}",
                staged.display()
            ));
        }
        return Err(error);
    }
    Ok(())
}

/// Swaps `target` for a copy of `source` in one rename, so a process already
/// running the old file keeps it and the next one starts the new file.
fn replace_executable(source: &Path, target: &Path) -> Result<()> {
    stage_and_rename(target, |staged| {
        fs::copy(source, staged)
            .with_context(|| format!("copying {} to {}", source.display(), staged.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(staged, fs::Permissions::from_mode(0o755))
                .with_context(|| format!("making {} executable", staged.display()))?;
        }
        Ok(())
    })
}

pub(super) fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(super) fn launchd(
    label: &str,
    arguments: &[&str],
    log: &Path,
    path: &str,
    extra: &str,
) -> String {
    let arguments = arguments
        .iter()
        .map(|argument| format!("<string>{}</string>", xml(argument)))
        .collect::<String>();
    let log = xml(&log.display().to_string());
    let path = xml(path);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\
         <key>EnvironmentVariables</key><dict>\
         <key>PATH</key><string>{path}</string>\
         </dict>\
         <key>Label</key><string>{label}</string>\
         <key>ProgramArguments</key><array>{arguments}</array>\
         <key>RunAtLoad</key><true/>{extra}\
         <key>StandardErrorPath</key><string>{log}</string>\
         <key>StandardOutPath</key><string>{log}</string>\
         </dict></plist>\n"
    )
}

fn bridge_launchd(
    binary: &str,
    config: &str,
    log: &Path,
    log_limit_bytes: u64,
    path: &str,
    user: &str,
) -> String {
    let extra = format!(
        "<key>StartInterval</key><integer>60</integer><key>UserName</key><string>{}</string>",
        xml(user)
    );
    let log_file = log.display().to_string();
    let log_limit = log_limit_bytes.to_string();
    launchd(
        "com.zvuk.kithara-ci.bridge",
        &[
            "/usr/bin/env",
            binary,
            "ci",
            "bridge",
            "reconcile",
            "--config",
            config,
            "--log-file",
            &log_file,
            "--log-limit-bytes",
            &log_limit,
        ],
        log,
        path,
        &extra,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use clap::Parser;

    use super::*;
    use crate::{
        Cli,
        ci::{config::fixture, process::Recording},
    };

    /// A control job already running the old executable keeps it; the next
    /// one starts the new executable, never a half-written file.
    #[cfg(unix)]
    #[test]
    fn replacing_the_binary_leaves_running_copies_whole() -> Result<()> {
        use std::{io::Read as _, os::unix::fs::PermissionsExt};

        let directory = tempfile::tempdir()?;
        let source = directory.path().join("built");
        let target = directory.path().join(ServiceInstaller::BINARY_NAME);
        fs::write(&source, "main head")?;
        fs::write(&target, "last provision")?;
        let mut running = fs::File::open(&target)?;

        replace_executable(&source, &target)?;

        let mut kept = String::new();
        running.read_to_string(&mut kept)?;
        assert_eq!(kept, "last provision");
        assert_eq!(fs::read_to_string(&target)?, "main head");
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(directory.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn periodic_agent_commands_are_accepted_by_the_host_cli() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = fixture();
        config.host.host_root = directory.path().to_path_buf();
        let process = Process::recording(directory.path(), Recording::default());
        let services = ServiceInstaller::new(&config, &process);
        fs::create_dir_all(services.agent_root())?;
        services.install_maintenance_agents()?;

        for name in ["cleanup", "health"] {
            let path = services
                .agent_root()
                .join(format!("com.zvuk.kithara-ci.{name}.plist"));
            let plist = plist::Value::from_file(path)?;
            let arguments = plist
                .as_dictionary()
                .and_then(|dictionary| dictionary.get("ProgramArguments"))
                .and_then(plist::Value::as_array)
                .context("agent command arguments")?
                .iter()
                .map(|value| value.as_string().context("string command argument"))
                .collect::<Result<Vec<_>>>()?;
            let expected_binary = services.replaceable_binary().display().to_string();
            assert_eq!(arguments.first().copied(), Some("/usr/bin/env"));
            assert_eq!(arguments.get(1).copied(), Some(expected_binary.as_str()));
            Cli::try_parse_from(arguments.get(1..).context("agent binary command")?)?;
        }
        Ok(())
    }

    #[test]
    fn generated_agent_escapes_paths() {
        let plist = launchd(
            "test",
            &["/a&b", "ci"],
            Path::new("/tmp/a&b.log"),
            "/opt/homebrew/bin:/usr/bin",
            "",
        );
        assert!(plist.contains("<string>/a&amp;b</string>"));
        assert!(plist.contains("<string>/tmp/a&amp;b.log</string>"));
    }

    /// `launchd` hands agents a minimal PATH, so an agent that shells out to a
    /// Homebrew tool (colima -> limactl) dies unless PATH is spelled out.
    #[test]
    fn generated_agent_declares_a_path() {
        let plist = launchd(
            "test",
            &["/opt/homebrew/bin/colima"],
            Path::new("/tmp/a.log"),
            "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/bin:/bin",
            "",
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains(
            "<key>PATH</key><string>/opt/homebrew/bin:/opt/homebrew/sbin:/usr/bin:/bin</string>"
        ));
    }

    /// The periodic agents ran `services/bin`, which is `root:wheel`. Every
    /// fix to cleanup then needed an operator with a password, and the one
    /// that did not arrive is why this host refused jobs for a week.
    #[test]
    fn the_periodic_agents_run_the_binary_the_ci_user_can_replace() {
        let mut config = fixture();
        config.host.host_root = PathBuf::from("/Volumes/CI");
        let process = Process::new(Path::new("/Volumes/CI"), BTreeMap::new());
        let services = ServiceInstaller::new(&config, &process);

        assert_eq!(
            services.replaceable_binary(),
            PathBuf::from("/Volumes/CI/toolchains/shared-bin/kithara-ci")
        );
    }

    #[test]
    fn bridge_agent_execs_mutable_binary_through_stable_env() -> Result<()> {
        let plist = bridge_launchd(
            "/Volumes/CI/toolchains/shared-bin/kithara-ci",
            "/Volumes/CI/services/bridge/config.toml",
            Path::new("/Volumes/CI/services/bridge/logs/bridge.log"),
            20_000_000,
            "/opt/homebrew/bin:/usr/bin:/bin",
            "kithara-sync",
        );

        let value = plist::Value::from_reader_xml(plist.as_bytes())?;
        let arguments = value
            .as_dictionary()
            .and_then(|dictionary| dictionary.get("ProgramArguments"))
            .and_then(plist::Value::as_array)
            .context("bridge command arguments")?
            .iter()
            .map(|entry| entry.as_string().context("string command argument"))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            arguments,
            [
                "/usr/bin/env",
                "/Volumes/CI/toolchains/shared-bin/kithara-ci",
                "ci",
                "bridge",
                "reconcile",
                "--config",
                "/Volumes/CI/services/bridge/config.toml",
                "--log-file",
                "/Volumes/CI/services/bridge/logs/bridge.log",
                "--log-limit-bytes",
                "20000000",
            ]
        );
        Cli::try_parse_from(arguments.get(1..).context("bridge binary command")?)?;
        assert!(!plist.contains("<string>/bin/sh</string>"));
        assert!(!plist.contains("<string>-c</string>"));
        Ok(())
    }

    #[test]
    fn ensure_layout_creates_sync_owned_bridge_log_under_service_directory() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = fixture();
        config.host.host_root = directory.path().to_path_buf();
        let process = Process::recording(directory.path(), Recording::default());
        let services = ServiceInstaller::new(&config, &process);

        services.ensure_layout()?;

        let recording = process.recorded().context("recorded steps")?;
        let log_dir = directory
            .path()
            .join("services/bridge/logs")
            .display()
            .to_string();
        let bridge_log = directory
            .path()
            .join("services/bridge/logs/bridge.log")
            .display()
            .to_string();
        assert!(recording.steps().iter().any(|step| {
            step.program == "/usr/bin/install"
                && step.args
                    == [
                        "-d",
                        "-m",
                        "0750",
                        "-o",
                        &config.host.sync_user,
                        "-g",
                        "staff",
                        &log_dir,
                    ]
        }));
        assert!(recording.steps().iter().any(|step| {
            step.program == "/usr/bin/install"
                && step.args
                    == [
                        "-m",
                        "0640",
                        "-o",
                        &config.host.sync_user,
                        "-g",
                        "staff",
                        "/dev/null",
                        &bridge_log,
                    ]
        }));
        let legacy_log = directory
            .path()
            .join("logs/bridge.log")
            .display()
            .to_string();
        assert!(
            !recording
                .steps()
                .iter()
                .any(|step| step.args.iter().any(|arg| arg == &legacy_log))
        );
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn legacy_host_toml_fixture(root: &Path, build: &Path) -> String {
        let mut base = fixture().host;
        base.host_root = root.to_path_buf();
        base.build_root = Some(build.to_path_buf());
        base.macos_guest = None;
        let mut text = toml::to_string_pretty(&base).unwrap();
        text.push_str(
            "macos_guest_shared_root = \"/Volumes/KitharaCI/shared\"\n\
             macos_guest_user = \"admin\"\n\
             macos_guest_xcode_developer_dir = \"/Applications/Xcode.app/Contents/Developer\"\n\
             macos_vm_bundle = \"/Volumes/KitharaCI/vm/macos.tart\"\n",
        );
        text
    }

    #[cfg(target_os = "macos")]
    fn assert_install_rollback_case(
        case: &str,
        services: &ServiceInstaller<'_>,
        old_host_text: &str,
        check_dirs: &[PathBuf],
    ) {
        use crate::ci::config::CiPins;

        let shared_dir = services.config.host.host_root.join("toolchains/shared-bin");
        assert!(
            fs::read(services.replaceable_binary()).unwrap() == b"previous-binary",
            "{case}: shared-bin/kithara-ci must roll back to the previous binary"
        );
        assert!(
            fs::read(services.installed_binary()).unwrap() == b"previous-installed-binary",
            "{case}: services/bin/kithara-ci must roll back to the previous installed binary"
        );
        if case != "install_maintenance_agents" {
            for (name, expected) in [
                ("cleanup", "previous-cleanup-plist"),
                ("health", "previous-health-plist"),
            ] {
                let plist = services
                    .agent_root()
                    .join(format!("com.zvuk.kithara-ci.{name}.plist"));
                assert_eq!(
                    fs::read_to_string(&plist).unwrap(),
                    expected,
                    "{case}: {name} plist must roll back to previous contents"
                );
            }
        }
        if case == "publish_shared_pins_after_host_config" {
            let pending = services
                .service_root()
                .join("bridge/com.zvuk.kithara-ci.bridge.plist.pending");
            assert_eq!(
                fs::read_to_string(&pending).unwrap(),
                "previous-bridge-plist",
                "{case}: pending bridge plist must roll back to previous contents"
            );
        }
        for path in [
            services.installed_config(),
            shared_dir.join(ServiceInstaller::HOST_CONFIG_NAME),
        ] {
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                old_host_text,
                "{case}: {} must stay on legacy schema matching rolled-back binary",
                path.display()
            );
        }
        let reader_pins = CiPins::load(&services.installed_pins())
            .unwrap_or_else(|error| panic!("{case}: reader must parse pins.toml: {error:#}"));
        assert_eq!(reader_pins.stable_toolchain, "1.89.0");
        if case != "publish_shared_pins_after_host_config" {
            let guest_pins = CiPins::load(&shared_dir.join(ServiceInstaller::PINS_NAME))
                .unwrap_or_else(|error| {
                    panic!("{case}: reader must parse shared-bin/pins.toml: {error:#}")
                });
            assert_eq!(guest_pins.stable_toolchain, "1.89.0");
        }
        for dir in check_dirs {
            let leftovers: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| {
                    name.contains(".tmp") || name.contains(".previous") || name.contains(".staged")
                })
                .collect();
            assert!(
                leftovers.is_empty(),
                "{case}: temp/backup/staged files left behind in {}: {leftovers:?}",
                dir.display()
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn run_install_failure_rollback_case(case: &str) {
        let directory = tempfile::tempdir().unwrap();
        let host_root = directory.path().join("host");
        let build_root = directory.path().join("build");
        let mut old_config = fixture();
        old_config.host.host_root = host_root.clone();
        old_config.host.build_root = Some(build_root.clone());
        old_config.pins.stable_toolchain = "1.89.0".into();

        let mut new_config = old_config.clone();
        new_config.host.macos_guest = None;
        new_config.pins.stable_toolchain = "1.99.0".into();

        let config_path = directory.path().join("mac-host.toml");
        let pins_path = directory.path().join("ci-pins.toml");
        new_config
            .host
            .stage(&config_path)
            .unwrap()
            .persist()
            .unwrap();
        new_config
            .pins
            .stage(&pins_path)
            .unwrap()
            .persist()
            .unwrap();

        let recording = Recording::default()
            .with_reply(&["/usr/bin/id", "-u"], "0")
            .with_reply(
                &["/usr/bin/id", "-u", &new_config.host.sync_user],
                &new_config.host.sync_uid.to_string(),
            );
        let process = Process::recording(directory.path(), recording);
        let services = ServiceInstaller::new(&new_config, &process);

        let shared_dir = host_root.join("toolchains/shared-bin");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::write(services.replaceable_binary(), b"previous-binary").unwrap();
        let installed_bin_dir = services.service_root().join("bin");
        fs::create_dir_all(&installed_bin_dir).unwrap();
        fs::write(services.installed_binary(), b"previous-installed-binary").unwrap();

        let shared_pins = shared_dir.join(ServiceInstaller::PINS_NAME);
        fs::create_dir_all(services.service_root()).unwrap();
        let old_host_text = legacy_host_toml_fixture(&host_root, &build_root);
        fs::write(services.installed_config(), &old_host_text).unwrap();
        fs::write(
            shared_dir.join(ServiceInstaller::HOST_CONFIG_NAME),
            &old_host_text,
        )
        .unwrap();
        old_config
            .pins
            .stage(&services.installed_pins())
            .unwrap()
            .persist()
            .unwrap();
        if case != "publish_shared_pins_after_host_config" {
            old_config
                .pins
                .stage(&shared_pins)
                .unwrap()
                .persist()
                .unwrap();
        }

        let mut check_dirs = vec![services.service_root(), installed_bin_dir, shared_dir];
        if case != "install_maintenance_agents" {
            fs::create_dir_all(services.agent_root()).unwrap();
            fs::write(
                services
                    .agent_root()
                    .join("com.zvuk.kithara-ci.cleanup.plist"),
                "previous-cleanup-plist",
            )
            .unwrap();
            fs::write(
                services
                    .agent_root()
                    .join("com.zvuk.kithara-ci.health.plist"),
                "previous-health-plist",
            )
            .unwrap();
            check_dirs.push(services.agent_root());
        }
        if case == "publish_shared_pins_after_host_config" {
            let bridge_dir = services.service_root().join("bridge");
            fs::create_dir_all(&bridge_dir).unwrap();
            fs::write(
                bridge_dir.join("com.zvuk.kithara-ci.bridge.plist.pending"),
                "previous-bridge-plist",
            )
            .unwrap();
            check_dirs.push(bridge_dir);
            fs::create_dir_all(shared_pins.join("blocker")).unwrap();
        }

        let outcome =
            services.replace_binary_with_rollback(|_| services.install(&config_path, &pins_path));
        assert!(
            outcome.is_err(),
            "{case}: install failure must surface as error"
        );
        assert_install_rollback_case(case, &services, &old_host_text, &check_dirs);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_binary_rolls_back_binary_pins_and_host_config_on_install_failure() {
        for case in [
            "install_maintenance_agents",
            "stage_bridge_agent",
            "publish_shared_pins_after_host_config",
        ] {
            run_install_failure_rollback_case(case);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_binary_surfaces_rollback_error_when_restore_fails() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = fixture();
        config.host.host_root = directory.path().join("host");
        let process = Process::recording(directory.path(), Recording::default());
        let services = ServiceInstaller::new(&config, &process);

        let shared_binary = services.replaceable_binary();
        fs::create_dir_all(shared_binary.parent().unwrap()).unwrap();
        fs::write(&shared_binary, b"previous-binary").unwrap();

        let error = services
            .replace_binary_with_rollback(|target| {
                // Force rollback rename to fail with EISDIR by replacing the target with a
                // non-empty directory before publish returns its own error.
                fs::remove_file(target).unwrap();
                fs::create_dir_all(target.join("block-rollback")).unwrap();
                bail!("simulated install-services failure")
            })
            .expect_err("failed publish with failed rollback must return error");
        let message = format!("{error:#}");
        assert!(
            message.contains("simulated install-services failure"),
            "must preserve original publish error: {message}"
        );
        assert!(
            message.contains("rollback"),
            "must surface rollback failure in returned error: {message}"
        );
    }

    #[test]
    fn commit_staged_files_rolls_back_all_targets_and_surfaces_rollback_errors() {
        use crate::ci::config::stage_toml;

        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("mac-host.toml");
        let second = directory.path().join("pins.toml");
        fs::write(&first, "legacy = true\n").unwrap();
        fs::write(&second, "version = \"old\"\n").unwrap();

        let staged = vec![
            stage_toml(&first, "CI host profile", "legacy = false\n").unwrap(),
            stage_toml(&second, "CI pins", "version = \"new\"\n").unwrap(),
        ];
        let error = commit_staged_files(staged, || bail!("lane config mv failed"))
            .expect_err("finalize error must roll back committed files");
        assert!(format!("{error:#}").contains("lane config mv failed"));
        assert_eq!(fs::read_to_string(&first).unwrap(), "legacy = true\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "version = \"old\"\n");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);

        let staged = vec![
            stage_toml(&first, "CI host profile", "legacy = false\n").unwrap(),
            stage_toml(&second, "CI pins", "version = \"new\"\n").unwrap(),
        ];
        let error = commit_staged_files(staged, || {
            fs::remove_file(&first).unwrap();
            fs::create_dir_all(first.join("block-rollback")).unwrap();
            bail!("lane config mv failed")
        })
        .expect_err("rollback error must surface alongside finalize error");
        let message = format!("{error:#}");
        assert!(message.contains("lane config mv failed"), "{message}");
        assert!(message.contains("rollback"), "{message}");
    }

    #[test]
    fn commit_staged_files_drains_remaining_backups_and_succeeds_if_one_backup_cleanup_fails() {
        use crate::ci::config::stage_toml;

        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("mac-host.toml");
        let second = directory.path().join("pins.toml");
        fs::write(&first, "legacy = true\n").unwrap();
        fs::write(&second, "version = \"old\"\n").unwrap();

        let first_backup = backup_path_for(&first).unwrap();
        let second_backup = backup_path_for(&second).unwrap();
        let staged = vec![
            stage_toml(&first, "CI host profile", "legacy = false\n").unwrap(),
            stage_toml(&second, "CI pins", "version = \"new\"\n").unwrap(),
        ];

        commit_staged_files(staged, || {
            // Turn first's backup into a non-empty directory so post-commit
            // cleanup fails with EISDIR/EPERM while finalize already succeeded.
            fs::remove_file(&first_backup).unwrap();
            fs::create_dir_all(first_backup.join("block-cleanup")).unwrap();
            Ok(())
        })
        .expect("post-commit backup cleanup failure must not fail or roll back publication");

        assert_eq!(fs::read_to_string(&first).unwrap(), "legacy = false\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "version = \"new\"\n");
        assert!(
            !second_backup.exists(),
            "post-commit cleanup must continue draining remaining backups"
        );
    }

    #[cfg(unix)]
    #[test]
    fn replace_executable_leaves_no_staged_file_on_copy_failure() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("does-not-exist");
        let target = directory.path().join(ServiceInstaller::BINARY_NAME);
        fs::write(&target, b"existing-binary").unwrap();

        assert!(replace_executable(&missing, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"existing-binary");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
