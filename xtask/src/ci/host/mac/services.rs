use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::{
    ci::{bridge, config::CiConfig, process::Process},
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
        require_macos()?;
        self.require_root()?;
        self.ensure_sync_user()?;
        self.ensure_layout()?;
        self.validate_inputs(config_path, pins_path)?;
        self.install_binary()?;
        self.install_host_config()?;
        self.install_maintenance_agents()?;
        self.stage_bridge_agent()?;
        self.install_pins()?;
        info!(
            binary = %self.installed_binary().display(),
            "root-owned CI services installed"
        );
        Ok(())
    }

    /// Puts this executable where control jobs and the periodic agents run it
    /// from, so they run the default branch's code rather than the code of the
    /// last provisioning pass.
    pub(super) fn replace_binary(&self) -> Result<()> {
        require_macos()?;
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
    /// matching pins and services. If `publish` fails, restore the previous
    /// shared executable atomically so agents never see a newer binary paired
    /// with older installed pins.
    pub(super) fn replace_binary_with_rollback<F>(&self, publish: F) -> Result<()>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        require_macos()?;
        let target = self.replaceable_binary();
        let backup = target.with_extension("previous");
        let had_previous = target.is_file();
        if had_previous {
            let _ = fs::remove_file(&backup);
            fs::hard_link(&target, &backup).with_context(|| {
                format!(
                    "preserving previous CI executable {} at {}",
                    target.display(),
                    backup.display()
                )
            })?;
        }
        if let Err(error) = self.replace_binary() {
            if had_previous {
                let _ = fs::remove_file(&backup);
            }
            return Err(error);
        }
        match publish(&target) {
            Ok(()) => {
                if had_previous {
                    let _ = fs::remove_file(&backup);
                }
                Ok(())
            }
            Err(error) => {
                if had_previous {
                    if let Err(rollback) = fs::rename(&backup, &target) {
                        warn!(
                            %rollback,
                            backup = %backup.display(),
                            target = %target.display(),
                            "failed to restore previous CI executable after install-services error"
                        );
                    }
                } else {
                    let _ = fs::remove_file(&target);
                }
                Err(error)
            }
        }
    }

    pub(super) fn install_cache(&self, binary_directory: &Path) -> Result<()> {
        require_macos()?;
        let root = self.service_root().join("ci-cache");
        fs::create_dir_all(root.join("admin-home/.config"))?;
        let settings = fs::read_to_string(root.join("macos.env"))
            .context("read native cache scopes and budgets")?;
        let definition = super::cache::launchd(self.config, binary_directory, &settings)?;
        self.write_agent("cache", &definition)
    }

    pub(super) fn activate_bridge(&self) -> Result<()> {
        require_macos()?;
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
        let log = self.config.host.host_root.join("logs/bridge.log");
        if !log.exists() {
            self.install_empty_file(&log, "0640", &self.config.host.sync_user)?;
        }
        Ok(())
    }

    fn install_binary(&self) -> Result<()> {
        let source = std::env::current_exe().context("resolving current CI executable")?;
        self.install_file(&source, &self.installed_binary(), "0755", "root")?;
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

    fn validate_inputs(&self, config_path: &Path, pins_path: &Path) -> Result<()> {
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

    fn install_host_config(&self) -> Result<()> {
        let host = self.installed_config();
        self.config.host.write(&host)?;
        let shared = self.config.host.host_root.join("toolchains/shared-bin");
        self.process.run(
            "/usr/sbin/chown",
            &["root:wheel", path_text(&host)?],
            "set installed CI config ownership",
        )?;
        self.process.run(
            "/bin/chmod",
            &["0644", path_text(&host)?],
            "set installed CI config permissions",
        )?;
        self.install_file(
            &host,
            &shared.join(Self::HOST_CONFIG_NAME),
            "0644",
            &self.config.host.ci_user,
        )?;
        self.install_directory(Path::new(consts::LANE_CONFIG_DIR), "0755", "root")?;
        self.install_file(&host, Path::new(consts::MAC_CONFIG_PATH), "0644", "root")
    }

    /// Publish `services/pins.toml` as the final operation of root service
    /// installation via an atomic same-directory rename so any failure earlier
    /// in `install` leaves the previous pins untouched for binary rollback.
    fn install_pins(&self) -> Result<()> {
        let pins = self.installed_pins();
        let shared = self.config.host.host_root.join("toolchains/shared-bin");
        self.config.pins.write_staged(&pins, |staged| {
            self.process.run(
                "/usr/sbin/chown",
                &["root:wheel", path_text(staged)?],
                "set installed CI config ownership",
            )?;
            self.process.run(
                "/bin/chmod",
                &["0644", path_text(staged)?],
                "set installed CI config permissions",
            )?;
            self.install_file(
                staged,
                &shared.join(Self::PINS_NAME),
                "0644",
                &self.config.host.ci_user,
            )
        })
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
                &binary, "ci", "host", "mac", "--config", &config, "--pins", &pins, "cleanup",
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
                &binary, "ci", "host", "mac", "--config", &config, "--pins", &pins, "health",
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
        let log = self.config.host.host_root.join("logs/bridge.log");
        let plist = bridge_launchd(
            &binary,
            &config,
            &log,
            &self.config.host.agent_path(&self.sync_home()),
            &self.config.host.sync_user,
        );
        let pending = self
            .service_root()
            .join("bridge/com.zvuk.kithara-ci.bridge.plist.pending");
        fs::write(&pending, plist)
            .with_context(|| format!("writing pending bridge service {}", pending.display()))?;
        self.process.run(
            "/usr/sbin/chown",
            &["root:wheel", path_text(&pending)?],
            "set bridge service ownership",
        )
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
        fs::write(&path, contents)
            .with_context(|| format!("writing launch agent {}", path.display()))?;
        self.process.run(
            "/usr/sbin/chown",
            &[
                &format!("{}:staff", self.config.host.ci_user),
                path_text(&path)?,
            ],
            "set launch agent ownership",
        )?;
        self.process.run(
            "/bin/chmod",
            &["0644", path_text(&path)?],
            "set launch agent permissions",
        )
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

fn require_macos() -> Result<()> {
    if std::env::consts::OS != "macos" {
        bail!("service installation supports macOS only");
    }
    Ok(())
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (fs::canonicalize(left), fs::canonicalize(right)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Swaps `target` for a copy of `source` in one rename, so a process already
/// running the old file keeps it and the next one starts the new file.
fn replace_executable(source: &Path, target: &Path) -> Result<()> {
    let staged = target.with_extension("staged");
    fs::copy(source, &staged)
        .with_context(|| format!("copying {} to {}", source.display(), staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("making {} executable", staged.display()))?;
    }
    fs::rename(&staged, target).with_context(|| format!("replacing {}", target.display()))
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

fn bridge_launchd(binary: &str, config: &str, log: &Path, path: &str, user: &str) -> String {
    let extra = format!(
        "<key>StartInterval</key><integer>60</integer><key>UserName</key><string>{}</string>",
        xml(user)
    );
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
            Cli::try_parse_from(arguments)?;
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
    fn bridge_agent_execs_mutable_binary_through_stable_env() {
        let plist = bridge_launchd(
            "/Volumes/CI/toolchains/shared-bin/kithara-ci",
            "/Volumes/CI/services/bridge/config.toml",
            Path::new("/Volumes/CI/logs/bridge.log"),
            "/opt/homebrew/bin:/usr/bin:/bin",
            "kithara-sync",
        );

        assert!(plist.contains(
            "<key>ProgramArguments</key><array>\
             <string>/usr/bin/env</string>\
             <string>/Volumes/CI/toolchains/shared-bin/kithara-ci</string>\
             <string>ci</string><string>bridge</string><string>reconcile</string>\
             <string>--config</string>\
             <string>/Volumes/CI/services/bridge/config.toml</string></array>"
        ));
        assert!(!plist.contains("<string>/bin/sh</string>"));
        assert!(!plist.contains("<string>-c</string>"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_binary_keeps_matched_pair_on_every_install_step_failure() {
        use crate::ci::config::CiPins;

        let cases = [
            (
                "install_binary",
                "install service file",
                "services/bin/kithara-ci",
            ),
            (
                "install_host_config",
                "install service file",
                "mac-host.toml",
            ),
            (
                "install_maintenance_agents",
                "set launch agent ownership",
                "cleanup.plist",
            ),
            (
                "stage_bridge_agent",
                "set bridge service ownership",
                "bridge.plist.pending",
            ),
            (
                "install_pins",
                "install service file",
                "shared-bin/pins.toml",
            ),
        ];

        for (step_name, failure_label, failure_arg) in cases {
            let directory = tempfile::tempdir().unwrap();
            let mut old_config = fixture();
            old_config.host.host_root = directory.path().join("host");
            old_config.host.build_root = Some(directory.path().join("build"));
            old_config.pins.stable_toolchain = "1.89.0".into();

            let mut new_config = old_config.clone();
            new_config.pins.stable_toolchain = "1.99.0".into();

            let config_path = directory.path().join("mac-host.toml");
            let pins_path = directory.path().join("ci-pins.toml");
            new_config.host.write(&config_path).unwrap();
            new_config
                .pins
                .write_staged(&pins_path, |_| Ok(()))
                .unwrap();

            let recording = Recording::default()
                .with_reply(&["/usr/bin/id", "-u"], "0")
                .with_reply(
                    &["/usr/bin/id", "-u", &new_config.host.sync_user],
                    &new_config.host.sync_uid.to_string(),
                )
                .with_failure(failure_label, failure_arg);
            let process = Process::recording(directory.path(), recording);
            let services = ServiceInstaller::new(&new_config, &process);

            let shared_binary = services.replaceable_binary();
            fs::create_dir_all(shared_binary.parent().unwrap()).unwrap();
            fs::write(&shared_binary, b"previous-binary").unwrap();

            let installed_pins = services.installed_pins();
            fs::create_dir_all(installed_pins.parent().unwrap()).unwrap();
            fs::create_dir_all(services.agent_root()).unwrap();
            fs::create_dir_all(services.service_root().join("bridge")).unwrap();
            old_config
                .pins
                .write_staged(&installed_pins, |_| Ok(()))
                .unwrap();

            let outcome = services
                .replace_binary_with_rollback(|_| services.install(&config_path, &pins_path));
            assert!(
                outcome.is_err(),
                "{step_name}: install failure must surface as error"
            );
            assert!(
                fs::read(&shared_binary).unwrap() == b"previous-binary",
                "{step_name}: shared-bin/kithara-ci must roll back to the previous binary"
            );
            assert!(
                !shared_binary.with_extension("previous").exists(),
                "{step_name}: rollback backup must be removed"
            );
            let reader_pins = CiPins::load(&installed_pins).unwrap_or_else(|error| {
                panic!("{step_name}: reader must parse pins.toml: {error:#}")
            });
            assert_eq!(
                reader_pins.stable_toolchain, "1.89.0",
                "{step_name}: pins.toml must stay on the previous version matching the rolled-back binary"
            );
            let temp_leftovers: Vec<_> = fs::read_dir(services.service_root())
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp"))
                .collect();
            assert!(
                temp_leftovers.is_empty(),
                "{step_name}: staged pin temp files left behind: {temp_leftovers:?}"
            );
        }
    }
}
