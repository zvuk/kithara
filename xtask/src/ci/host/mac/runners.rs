use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tracing::info;

use super::{control, services::launchd};
use crate::{
    ci::{
        cache::client_environment,
        config::CiConfig,
        kache,
        process::{Process, path_text},
    },
    consts,
};

pub(super) struct RunnerManager<'a> {
    pub(super) config: &'a CiConfig,
    pub(super) process: &'a Process,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LaunchdServiceState {
    Loaded,
    Absent,
}

impl<'a> RunnerManager<'a> {
    const LEGACY_MACOS_RUNNER_LABEL: &'static str = "com.zvuk.kithara-ci.macos-runner";
    /// Every CI user agent `activate` (re)loads, by the name in its label.
    const AGENTS: [&'static str; 6] = [
        "cleanup",
        "health",
        "gitlab-runner",
        "gitlab-runner-control",
        "gitlab-runner-device",
        "gitlab-runner-measured",
    ];
    /// Runner agents that automatically reload their configuration and
    /// only require a launchd restart when their `.plist` definition changes.
    const RUNNER_AGENTS: [&'static str; 4] = [
        "gitlab-runner",
        "gitlab-runner-control",
        "gitlab-runner-device",
        "gitlab-runner-measured",
    ];
    /// Longest timeout among jobs admitted by Mac runners (`release:publish`, 240m).
    const MAX_RUNNER_JOB_TIMEOUT_SECS: u64 = 240 * 60;
    /// Environment variables `gitlab-runner verify` binds to selector flags.
    /// In a GitLab CI job (`host:provision`), `CI_SERVER_URL` is set with an
    /// empty `CI_SERVER_TOKEN`. That selector matches no runner in `config.toml`
    /// or `control.toml`.
    const VERIFY_CLEARED_ENV: [&'static str; 6] = [
        "CI_SERVER_URL",
        "CI_SERVER_TOKEN",
        "CI_SERVER_TLS_CA_FILE",
        "CI_SERVER_TLS_CERT_FILE",
        "CI_SERVER_TLS_KEY_FILE",
        "CONFIG_FILE",
    ];

    /// Cargo workers per general job. Reserve one worker for the device
    /// consumer's fixture build and one core for host work and cache processes.
    fn cargo_build_jobs(&self) -> usize {
        self.config
            .host
            .cores
            .saturating_sub(2)
            .div_euclid(self.config.host.job_concurrency - 1)
    }

    pub(super) const fn new(config: &'a CiConfig, process: &'a Process) -> Self {
        Self { config, process }
    }

    pub(super) fn configure(&self) -> Result<BTreeSet<&'static str>> {
        require_macos()?;
        self.require_ci_user()?;
        let home = self.ci_home();
        let config_root = home.join(".config/kithara-ci");
        let runner_root = home.join(".gitlab-runner");
        let tokens = Tokens::load(&config_root, self.config.host.job_concurrency - 1)?;
        let control = read_token(&config_root, consts::MAC_CONTROL_RUNNER)?;
        for path in [
            &config_root,
            &runner_root,
            &self.config.host.host_root.join("cache/gitlab-runner"),
            &self.config.host.host_root.join("toolchains/shared-bin"),
            &self.config.host.build_root().join("workspaces/gitlab"),
            &self.agent_root(),
        ] {
            fs::create_dir_all(path)
                .with_context(|| format!("creating runner directory {}", path.display()))?;
        }
        self.copy_shared_tool("xcodegen")?;
        let current = std::env::current_exe().context("resolving CI executable")?;
        replace_file(
            &current,
            &self
                .config
                .host
                .host_root
                .join("toolchains/shared-bin/kithara-ci"),
        )
        .context("installing CI executable for macOS guests")?;
        for name in ["mac-host.toml", "pins.toml"] {
            replace_file(
                &self.config.host.host_root.join("services").join(name),
                &self
                    .config
                    .host
                    .host_root
                    .join("toolchains/shared-bin")
                    .join(name),
            )
            .with_context(|| format!("installing macOS guest {name}"))?;
        }

        for (path, contents) in self.kache_host_files()? {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            // The file names scoped environment variables, not credential values.
            fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
        }
        write_secure(
            &runner_root.join("config.toml"),
            &self.runner_config(&tokens)?,
        )?;
        write_secure(
            &runner_root.join("control.toml"),
            &self.control_config(&control),
        )?;
        write_secure(
            &runner_root.join("device.toml"),
            &self.device_config(&tokens.device)?,
        )?;
        write_secure(
            &runner_root.join("measured.toml"),
            &self.measurement_config(&tokens.measurement)?,
        )?;
        let changed = self.install_runner_agents(&home)?;
        for config in [
            "config.toml",
            "control.toml",
            "device.toml",
            "measured.toml",
        ] {
            let mut command = self.verify_command(&runner_root.join(config))?;
            self.process
                .run_command(&mut command, "verify GitLab runners")?;
        }
        let uid = self.process.capture("/usr/bin/id", &["-u"], "CI user id")?;
        self.retire_legacy_macos_runner(&format!("gui/{uid}"), Path::new("/bin/launchctl"))?;
        info!("GitLab runner configuration installed");
        Ok(changed)
    }

    fn verify_command(&self, config: &Path) -> Result<Command> {
        let mut command = self
            .process
            .command(path_text(&self.config.host.brew_tool("gitlab-runner"))?);
        command.args(["verify", "--config", path_text(config)?]);
        for name in Self::VERIFY_CLEARED_ENV {
            command.env_remove(name);
        }
        Ok(command)
    }

    fn retire_legacy_macos_runner(&self, domain: &str, launchctl: &Path) -> Result<()> {
        let service = format!("{domain}/{}", Self::LEGACY_MACOS_RUNNER_LABEL);
        self.bootout_if_loaded(launchctl, &service, "retiring legacy macOS runner")?;
        let plist = self
            .agent_root()
            .join(format!("{}.plist", Self::LEGACY_MACOS_RUNNER_LABEL));
        match fs::remove_file(&plist) {
            Ok(()) => info!(path = %plist.display(), "removed legacy macOS runner agent"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("removing legacy runner agent {}", plist.display()));
            }
        }
        Ok(())
    }

    fn bootout_if_loaded(&self, launchctl: &Path, service: &str, context: &str) -> Result<()> {
        let output = self
            .process
            .command(launchctl)
            .args(["bootout", service])
            .output()
            .with_context(|| format!("starting {context}"))?;
        if output.status.success() {
            return Ok(());
        }
        match self.service_state(launchctl, service, context)? {
            LaunchdServiceState::Absent => Ok(()),
            LaunchdServiceState::Loaded => {
                bail!(
                    "{context} failed with exit code {}: {}",
                    output.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            }
        }
    }

    fn service_state(
        &self,
        launchctl: &Path,
        service: &str,
        context: &str,
    ) -> Result<LaunchdServiceState> {
        let output = self
            .process
            .command(launchctl)
            .args(["print", service])
            .output()
            .with_context(|| format!("starting probe for {context}"))?;
        if output.status.success() {
            return Ok(LaunchdServiceState::Loaded);
        }
        if launchctl_reports_absent(
            service,
            output.status.code(),
            &output.stdout,
            &output.stderr,
        ) {
            return Ok(LaunchdServiceState::Absent);
        }
        bail!(
            "probe {context} failed with exit code {}: {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }

    pub(super) fn activate(&self) -> Result<()> {
        self.activate_agents(None)
    }

    pub(super) fn activate_provisioned(
        &self,
        changed_runners: &BTreeSet<&'static str>,
    ) -> Result<()> {
        self.activate_agents(Some(changed_runners))
    }

    fn activate_agents(&self, changed_runners: Option<&BTreeSet<&'static str>>) -> Result<()> {
        require_macos()?;
        self.require_ci_user()?;
        let uid = self.process.capture("/usr/bin/id", &["-u"], "CI user id")?;
        let domain = format!("gui/{uid}");
        let launchctl = Path::new("/bin/launchctl");
        if !self.launchctl_knows_with(launchctl, &domain) {
            bail!(
                "the {} GUI session is not active; log in locally first",
                self.config.host.ci_user
            );
        }
        self.activate_with(&domain, launchctl, changed_runners)
    }

    fn activate_with(
        &self,
        domain: &str,
        launchctl: &Path,
        changed_runners: Option<&BTreeSet<&'static str>>,
    ) -> Result<()> {
        let launchctl_text = path_text(launchctl)?;
        for name in Self::AGENTS {
            let label = format!("com.zvuk.kithara-ci.{name}");
            let plist = self.agent_root().join(format!("{label}.plist"));
            if !plist.is_file() {
                continue;
            }
            let service = format!("{domain}/{label}");
            if Self::RUNNER_AGENTS.contains(&name) {
                let plist_changed = changed_runners.is_none_or(|changed| changed.contains(name));
                if !plist_changed
                    && self.service_state(launchctl, &service, &label)?
                        == LaunchdServiceState::Loaded
                {
                    info!(
                        %service,
                        "runner agent plist unchanged; gitlab-runner reloads config in place"
                    );
                    continue;
                }
                self.schedule_detached_reload(domain, launchctl, name, &label, &plist)?;
                continue;
            }
            self.bootout_if_loaded(launchctl, &service, "unload CI launch agent")?;
            self.await_unload_with(launchctl, &service)?;
            self.process.run(
                launchctl_text,
                &["bootstrap", domain, path_text(&plist)?],
                "load CI launch agent",
            )?;
            self.process.run(
                launchctl_text,
                &["enable", &service],
                "enable CI launch agent",
            )?;
            self.process.run(
                launchctl_text,
                &["kickstart", "-k", &service],
                "start CI launch agent",
            )?;
        }
        info!("CI user services activated");
        Ok(())
    }

    /// Schedules a one-shot launchd agent to drain `gitlab-runner` with
    /// `SIGQUIT`. It waits for active jobs to finish, then reloads the agent
    /// plist.
    fn schedule_detached_reload(
        &self,
        domain: &str,
        launchctl: &Path,
        name: &str,
        label: &str,
        plist: &Path,
    ) -> Result<()> {
        let launchctl_text = path_text(launchctl)?;
        let reload_label = format!("com.zvuk.kithara-ci.reload-{name}");
        let reload_service = format!("{domain}/{reload_label}");
        let reload_plist = self.agent_root().join(format!("{reload_label}.plist"));
        let target_service = format!("{domain}/{label}");
        let script = detached_reload_script(&DetachedReloadSpec {
            launchctl: launchctl_text,
            domain,
            target_service: &target_service,
            target_plist: path_text(plist)?,
            reload_service: &reload_service,
            reload_plist: path_text(&reload_plist)?,
            drain_timeout_secs: Self::MAX_RUNNER_JOB_TIMEOUT_SECS,
        });
        let definition = launchd(
            &reload_label,
            &["/bin/sh", "-c", &script],
            &self
                .config
                .host
                .host_root
                .join(format!("logs/reload-{name}.log")),
            "/usr/bin:/bin:/usr/sbin:/sbin",
            "",
        );
        fs::write(&reload_plist, definition)
            .with_context(|| format!("writing detached reload agent {}", reload_plist.display()))?;
        self.bootout_if_loaded(
            launchctl,
            &reload_service,
            "unload previous detached runner reload agent",
        )?;
        self.await_unload_with(launchctl, &reload_service)?;
        self.process.run(
            launchctl_text,
            &["bootstrap", domain, path_text(&reload_plist)?],
            "load detached runner reload agent",
        )?;
        self.process.run(
            launchctl_text,
            &["enable", &reload_service],
            "enable detached runner reload agent",
        )?;
        self.process.run(
            launchctl_text,
            &["kickstart", "-k", &reload_service],
            "start detached runner reload agent",
        )?;
        info!(
            %target_service,
            %reload_label,
            drain_timeout_secs = Self::MAX_RUNNER_JOB_TIMEOUT_SECS,
            "scheduled detached graceful runner reload"
        );
        Ok(())
    }

    /// `launchctl print` answers for a domain or a loaded service and fails
    /// otherwise. Its output is enormous, so keep it off the console.
    fn launchctl_knows_with(&self, launchctl: &Path, target: &str) -> bool {
        self.process
            .command(launchctl)
            .args(["print", target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// launchd tears a service down asynchronously. Bootstrapping one still
    /// exiting fails with `EIO`, leaving the service unloaded and stopped.
    fn await_unload_with(&self, launchctl: &Path, service: &str) -> Result<()> {
        const ATTEMPTS: u32 = 120;
        const POLL: Duration = Duration::from_millis(500);
        for _ in 0..ATTEMPTS {
            if !self.launchctl_knows_with(launchctl, service) {
                return Ok(());
            }
            thread::sleep(POLL);
        }
        bail!("{service} is still loaded after being booted out")
    }

    /// General build registrations leave one slot to the independent device process.
    fn runner_config(&self, tokens: &Tokens) -> Result<String> {
        let registrations = tokens
            .macos
            .iter()
            .enumerate()
            .map(|(index, token)| {
                (
                    format!("kithara-mac-mini-macos-{}", index + 1),
                    token.as_str(),
                    1,
                    true,
                )
            })
            .chain([
                (
                    "kithara-mac-mini-android".to_owned(),
                    tokens.android.as_str(),
                    0,
                    false,
                ),
                (
                    "kithara-mac-mini-release".to_owned(),
                    tokens.release.as_str(),
                    0,
                    false,
                ),
            ]);
        self.shell_config(
            self.config.host.job_concurrency - 1,
            self.cargo_build_jobs(),
            registrations,
        )
    }

    fn device_config(&self, token: &str) -> Result<String> {
        self.shell_config(
            1,
            1,
            [(consts::MAC_DEVICE_DESCRIPTION.to_owned(), token, 1, true)],
        )
    }

    fn measurement_config(&self, token: &str) -> Result<String> {
        self.shell_config(
            1,
            self.cargo_build_jobs(),
            [(consts::MAC_MEASURE_DESCRIPTION.to_owned(), token, 1, false)],
        )
    }

    fn shell_config<'b>(
        &self,
        concurrency: usize,
        workers: usize,
        registrations: impl IntoIterator<Item = (String, &'b str, usize, bool)>,
    ) -> Result<String> {
        let cargo_build_jobs = format!("CARGO_BUILD_JOBS={workers}");
        let root = self.config.host.host_root.display();
        let preflight = toml::Value::String(
            [
                format!("{root}/toolchains/shared-bin/kithara-ci"),
                "ci".to_owned(),
                "host".to_owned(),
                "mac".to_owned(),
                "--config".to_owned(),
                format!("{root}/services/mac-host.toml"),
                "--pins".to_owned(),
                format!("{root}/services/pins.toml"),
                "preflight".to_owned(),
            ]
            .into_iter()
            .map(|argument| format!("'{}'", argument.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" "),
        );
        let builds = self.config.host.build_root().display();
        let url = self.config.host.gitlab_origin();
        let lane_config = consts::MAC_CONFIG_PATH;
        let cargo_home = consts::CARGO_HOME_DIR;
        let sccache_environment = self.store_environment()?;
        let kache = |file: PathBuf| {
            sccache_environment
                .as_ref()
                .map(|_| ("KACHE_HOST_CONFIG".to_owned(), file.display().to_string()))
        };
        let shell_kache = kache(self.kache_root().join(consts::KACHE_HOST_FILE));
        let sccache_s3 = sccache_environment
            .into_iter()
            .flatten()
            .chain(shell_kache)
            .chain([
                (
                    consts::KACHE_LOCAL_ROOT_ENV.to_owned(),
                    self.config
                        .host
                        .host_root
                        .join("cache")
                        .display()
                        .to_string(),
                ),
                (
                    "RUSTUP_TOOLCHAIN".to_owned(),
                    self.config.pins.stable_toolchain.clone(),
                ),
                ("NEXTEST_TEST_THREADS".to_owned(), workers.to_string()),
                (
                    "SCCACHE_CACHE_SIZE".to_owned(),
                    self.config.host.sccache_size.clone(),
                ),
            ])
            .map(|(name, value)| format!(", \"{name}={value}\""))
            .collect::<String>();
        let registrations = registrations.into_iter().map(|(name, token, limit, custom_build_dir)| {
                let custom = if custom_build_dir {
                    "  [runners.custom_build_dir]\n    enabled = true\n"
                } else {
                    ""
                };
                format!(
                    "[[runners]]\n  name = \"{name}\"\n  url = \"{url}\"\n  token = \"{token}\"\n  limit = {limit}\n  executor = \"shell\"\n  shell = \"bash\"\n  pre_get_sources_script = {preflight}\n  builds_dir = \"{builds}/workspaces/gitlab\"\n  output_limit = 16384\n  environment = [\"CARGO_HOME={builds}/{cargo_home}\", \"KITHARA_CI_CACHE_ROOT={root}/cache\", \"KITHARA_CI_HOST_CONFIG={lane_config}\", \"KITHARA_CI_PINS={root}/services/pins.toml\", \"KITHARA_CI_HOST_BINARY={root}/toolchains/shared-bin/kithara-ci\", \"SCCACHE_SERVER_UDS=/tmp/{name}-sccache.sock\", \"{cargo_build_jobs}\"{sccache_s3}]\n{custom}\n"
                )
        }).collect::<String>();
        Ok(format!(
            "concurrent = {concurrency}\ncheck_interval = 3\nshutdown_timeout = 30\n\n{registrations}"
        ))
    }

    /// The control registration runs one job at a time in its own runner, so
    /// build `concurrent` never blocks it. It has no compiler cache or
    /// preflight, and runs the installed CI executable.
    fn control_config(&self, token: &str) -> String {
        let root = self.config.host.host_root.display();
        let builds = self.config.host.build_root().display();
        let url = self.config.host.gitlab_origin();
        let lane_config = consts::MAC_CONFIG_PATH;
        let cargo_home = consts::CARGO_HOME_DIR;
        let name = consts::MAC_CONTROL_DESCRIPTION;
        format!(
            "concurrent = 1\ncheck_interval = 3\nshutdown_timeout = 30\n\n\
             [[runners]]\n  name = \"{name}\"\n  url = \"{url}\"\n  token = \"{token}\"\n  limit = 1\n  executor = \"shell\"\n  shell = \"bash\"\n  builds_dir = \"{builds}/workspaces/gitlab\"\n  output_limit = 16384\n  environment = [\"CARGO_HOME={builds}/{cargo_home}\", \"KITHARA_CI_CACHE_ROOT={root}/cache\", \"KITHARA_CI_HOST_CONFIG={lane_config}\", \"KITHARA_CI_PINS={root}/services/pins.toml\", \"KITHARA_CI_HOST_BINARY={root}/toolchains/shared-bin/kithara-ci\"]\n"
        )
    }

    /// Issues service registrations before provisioning changes installed host state.
    pub(super) fn enrol_runners(&self) -> Result<()> {
        require_macos()?;
        self.require_ci_user()?;
        let api = format!("{}/api/v4", self.config.host.gitlab_origin());
        let project = self.process.environment_var("CI_PROJECT_ID");
        let project = project
            .as_ref()
            .map(|value| value.to_str().context("CI_PROJECT_ID is not UTF-8"))
            .transpose()?;
        let token = self.process.environment_var("GITLAB_TOKEN");
        let token = token
            .as_ref()
            .map(|value| value.to_str().context("GITLAB_TOKEN is not UTF-8"))
            .transpose()?;
        let gitlab = control::Gitlab {
            api: &api,
            project,
            token,
        };
        for registration in [
            control::Registration::Control,
            control::Registration::Device,
            control::Registration::Measurement,
        ] {
            control::enrol(
                &self.ci_home().join(".config/kithara-ci"),
                &gitlab,
                registration,
            )?;
        }
        Ok(())
    }

    fn install_runner_agents(&self, home: &Path) -> Result<BTreeSet<&'static str>> {
        let logs = self.config.host.host_root.join("logs");
        let gitlab_runner = self
            .config
            .host
            .brew_tool("gitlab-runner")
            .display()
            .to_string();
        let agent_path = self.config.host.agent_path(home);
        let working_directory = self
            .config
            .host
            .build_root()
            .join("workspaces/gitlab")
            .display()
            .to_string();
        let agents = [
            ("gitlab-runner", "config.toml"),
            ("gitlab-runner-control", "control.toml"),
            ("gitlab-runner-device", "device.toml"),
            ("gitlab-runner-measured", "measured.toml"),
        ]
        .map(|(name, config)| {
            (
                name,
                launchd(
                    &format!("com.zvuk.kithara-ci.{name}"),
                    &[
                        &gitlab_runner,
                        "run",
                        "--config",
                        &home
                            .join(".gitlab-runner")
                            .join(config)
                            .display()
                            .to_string(),
                        "--working-directory",
                        &working_directory,
                    ],
                    &logs.join(format!("{name}.log")),
                    &agent_path,
                    "<key>KeepAlive</key><true/><key>ProcessType</key><string>Interactive</string>\
                         <key>SoftResourceLimits</key><dict>\
                         <key>NumberOfFiles</key><integer>65536</integer></dict>",
                ),
            )
        });
        fs::create_dir_all(self.agent_root())?;
        let mut changed = BTreeSet::new();
        for (name, contents) in agents {
            let path = self
                .agent_root()
                .join(format!("com.zvuk.kithara-ci.{name}.plist"));
            let existing = fs::read_to_string(&path).ok();
            if existing.as_deref() != Some(contents.as_str()) {
                fs::write(&path, contents)
                    .with_context(|| format!("writing runner agent {}", path.display()))?;
                changed.insert(name);
            }
        }
        Ok(changed)
    }

    fn copy_shared_tool(&self, name: &str) -> Result<()> {
        replace_file(
            &self.config.host.brew_tool(name),
            &self
                .config
                .host
                .host_root
                .join("toolchains/shared-bin")
                .join(name),
        )
        .with_context(|| format!("installing shared {name}"))
    }

    /// Native bootstrap configuration shared by runners; each job selects its trust scope.
    pub(super) fn kache_host_files(&self) -> Result<Vec<(PathBuf, String)>> {
        let Some(environment) = self.store_environment()? else {
            return Ok(Vec::new());
        };
        let shared = self.kache_root();
        let size = &self.config.host.sccache_size;
        Ok(vec![(
            shared.join(consts::KACHE_HOST_FILE),
            kache::host_config(
                &environment,
                &self
                    .config
                    .host
                    .host_root
                    .join("cache/bootstrap")
                    .join(format!("macos-{}", std::env::consts::ARCH))
                    .join(consts::KACHE_DIR),
                size,
            )?,
        )])
    }

    fn kache_root(&self) -> PathBuf {
        self.config
            .host
            .host_root
            .join("cache")
            .join(consts::KACHE_DIR)
    }

    pub(super) fn store_environment(&self) -> Result<Option<BTreeMap<String, String>>> {
        self.config
            .host
            .sccache_s3_env_file
            .as_deref()
            .map(client_environment)
            .transpose()
    }

    pub(super) fn require_ci_user(&self) -> Result<()> {
        let user = self
            .process
            .capture("/usr/bin/id", &["-un"], "current user")?;
        if user != self.config.host.ci_user {
            bail!(
                "run this command as {}, without sudo",
                self.config.host.ci_user
            );
        }
        Ok(())
    }

    pub(super) fn ci_home(&self) -> PathBuf {
        self.config
            .host
            .host_root
            .join("home")
            .join(&self.config.host.ci_user)
    }

    fn agent_root(&self) -> PathBuf {
        self.ci_home().join("Library/LaunchAgents")
    }
}

pub(super) struct Tokens {
    pub(super) macos: Vec<String>,
    android: String,
    release: String,
    device: String,
    measurement: String,
}

impl Tokens {
    /// Reads the platform tokens and one for each of `registrations` macOS
    /// runners, numbered from one.
    pub(super) fn load(root: &Path, registrations: usize) -> Result<Self> {
        Ok(Self {
            macos: (1..=registrations)
                .map(|number| read_token(root, &format!("macos-{number}")))
                .collect::<Result<_>>()?,
            android: read_token(root, "android")?,
            release: read_token(root, "release")?,
            device: read_token(root, consts::MAC_DEVICE_RUNNER)?,
            measurement: read_token(root, consts::MAC_MEASURE_RUNNER)?,
        })
    }
}

pub(super) fn read_token(root: &Path, name: &str) -> Result<String> {
    let path = root.join(format!("runner-{name}.token"));
    let token = read_secret(&path)?;
    if !token.starts_with("glrt-") || token.chars().any(char::is_whitespace) {
        bail!("invalid runner authentication token in {}", path.display());
    }
    Ok(token)
}

pub(crate) fn read_secret(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading metadata for {}", path.display()))?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        bail!("secret path must be a regular file: {}", path.display());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("secret file must have mode 0600: {}", path.display());
        }
    }
    read_trimmed(path)
}

pub(super) fn read_trimmed(path: &Path) -> Result<String> {
    let value = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("file is empty: {}", path.display());
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn write_secure(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("securing {}", path.display()))?;
    }
    Ok(())
}

/// Provisioning reruns, and some sources are mode `0555` (Homebrew binaries),
/// so the destination cannot be reopened for writing. Stage beside it and
/// rename over it. Renaming needs no write permission on the file and keeps a
/// live copy during self-install.
///
/// Renaming also keeps signed executables runnable. macOS caches signature
/// verdicts per inode. Rewriting bytes in place invalidates the cached verdict,
/// causing `SIGKILL` on the next exec; renaming creates a fresh inode.
pub(super) fn replace_file(source: &Path, destination: &Path) -> Result<()> {
    let name = destination
        .file_name()
        .with_context(|| format!("no file name in destination {}", destination.display()))?;
    let mut staged = name.to_os_string();
    staged.push(format!(".incoming.{}", std::process::id()));
    let staged = destination.with_file_name(staged);

    fs::copy(source, &staged).with_context(|| {
        format!(
            "staging {} beside {}",
            source.display(),
            destination.display()
        )
    })?;
    fs::rename(&staged, destination)
        .inspect_err(|_| {
            let _ = fs::remove_file(&staged);
        })
        .with_context(|| format!("installing {}", destination.display()))
}

struct DetachedReloadSpec<'a> {
    launchctl: &'a str,
    domain: &'a str,
    target_service: &'a str,
    target_plist: &'a str,
    reload_service: &'a str,
    reload_plist: &'a str,
    drain_timeout_secs: u64,
}

fn detached_reload_script(spec: &DetachedReloadSpec<'_>) -> String {
    let quote = |value: &str| value.replace('\'', "'\\''");
    format!(
        "set -eu\n\
         cleanup() {{\n\
           rm -f '{self_plist}'\n\
           '{lc}' bootout '{reload_service}' >/dev/null 2>&1 || true\n\
         }}\n\
         trap cleanup EXIT\n\
         pid=$('{lc}' print '{target}' 2>/dev/null | sed -n 's/^[[:space:]]*pid = \\([0-9][0-9]*\\)$/\\1/p' | head -n 1)\n\
         if [ -n \"$pid\" ]; then\n\
           '{lc}' disable '{target}'\n\
           kill -QUIT \"$pid\" 2>/dev/null || true\n\
           waited=0\n\
           while kill -0 \"$pid\" 2>/dev/null; do\n\
             if [ \"$waited\" -ge {timeout} ]; then\n\
               '{lc}' enable '{target}' >/dev/null 2>&1 || true\n\
               echo \"timed out after {timeout}s waiting for {target} (pid $pid) to drain after SIGQUIT\" >&2\n\
               exit 1\n\
             fi\n\
             sleep 1\n\
             waited=$((waited + 1))\n\
           done\n\
         fi\n\
         if '{lc}' print '{target}' >/dev/null 2>&1; then\n\
           if ! '{lc}' bootout '{target}'; then\n\
             if '{lc}' print '{target}' >/dev/null 2>&1; then\n\
               echo \"failed to bootout {target}\" >&2\n\
               exit 1\n\
             fi\n\
           fi\n\
         fi\n\
         i=0\n\
         while '{lc}' print '{target}' >/dev/null 2>&1; do\n\
           if [ \"$i\" -ge 120 ]; then\n\
             echo \"timed out waiting for {target} to unload\" >&2\n\
             exit 1\n\
           fi\n\
           sleep 0.5\n\
           i=$((i + 1))\n\
         done\n\
         '{lc}' bootstrap '{domain}' '{plist}'\n\
         '{lc}' enable '{target}'\n\
         '{lc}' kickstart -k '{target}'",
        lc = quote(spec.launchctl),
        domain = quote(spec.domain),
        target = quote(spec.target_service),
        plist = quote(spec.target_plist),
        reload_service = quote(spec.reload_service),
        self_plist = quote(spec.reload_plist),
        timeout = spec.drain_timeout_secs,
    )
}

fn launchctl_reports_absent(
    service: &str,
    code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> bool {
    // Observed `launchctl print` result for a missing GUI-domain service.
    const NOT_FOUND_EXIT: i32 = 113;
    let Some((domain, label)) = service.rsplit_once('/') else {
        return false;
    };
    let Some(uid) = domain.strip_prefix("gui/") else {
        return false;
    };
    let expected =
        format!("Bad request.\nCould not find service \"{label}\" in domain for user gui: {uid}\n");
    code == Some(NOT_FOUND_EXIT) && stdout.is_empty() && stderr == expected.as_bytes()
}

pub(super) fn require_macos() -> Result<()> {
    if std::env::consts::OS != "macos" {
        bail!("runner host command supports macOS only");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installing_an_executable_over_itself_keeps_it() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("kithara-ci");
        fs::write(&path, b"payload").expect("seed the destination");

        replace_file(&path, &path).expect("install in place");

        assert_eq!(fs::read(&path).expect("read the destination"), b"payload");
    }

    #[cfg(unix)]
    #[test]
    fn installing_over_a_read_only_destination_replaces_it() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::write(&source, b"new").expect("seed the source");
        fs::write(&destination, b"old").expect("seed the destination");
        fs::set_permissions(&destination, PermissionsExt::from_mode(0o555))
            .expect("make the destination read-only");

        replace_file(&source, &destination).expect("install over a read-only file");

        assert_eq!(
            fs::read(&destination).expect("read the destination"),
            b"new"
        );
    }

    /// A lane bound to a registration with no token waits `pending` for a
    /// runner that never comes, so a missing one stops the configuration.
    #[test]
    fn every_macos_registration_reads_a_token_of_its_own() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let write = |name: &str| {
            write_secure(
                &directory.path().join(format!("runner-{name}.token")),
                &format!("glrt-{name}"),
            )
            .expect("write a runner token");
        };
        for name in [
            "android",
            "release",
            "macos-1",
            "apple-device",
            "macos-measured",
        ] {
            write(name);
        }

        let error = Tokens::load(directory.path(), 2)
            .err()
            .expect("the second registration has no token");
        assert!(
            format!("{error:#}").contains("runner-macos-2.token"),
            "{error:#}"
        );

        write("macos-2");
        let tokens = Tokens::load(directory.path(), 2).expect("every registration has a token");
        assert_eq!(tokens.macos, ["glrt-macos-1", "glrt-macos-2"]);
    }

    #[cfg(unix)]
    #[test]
    fn secret_files_must_not_be_group_or_world_readable() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        fs::write(&path, "value\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_secret(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_secret(&path).unwrap(), "value");
    }

    #[test]
    fn launchctl_reports_absent_only_for_the_named_gui_service() {
        let service = "gui/501/example.agent";
        let absent =
            b"Bad request.\nCould not find service \"example.agent\" in domain for user gui: 501\n";
        assert!(launchctl_reports_absent(service, Some(113), b"", absent));

        assert!(!launchctl_reports_absent(service, Some(42), b"", absent));
        assert!(!launchctl_reports_absent(service, None, b"", absent));

        let foreign_service =
            b"Bad request.\nCould not find service \"other.agent\" in domain for user gui: 501\n";
        assert!(!launchctl_reports_absent(
            service,
            Some(113),
            b"",
            foreign_service
        ));
        assert!(!launchctl_reports_absent(
            "system/501/example.agent",
            Some(113),
            b"",
            absent
        ));
        let foreign_domain =
            b"Bad request.\nCould not find service \"example.agent\" in domain for user gui: 502\n";
        assert!(!launchctl_reports_absent(
            service,
            Some(113),
            b"",
            foreign_domain
        ));

        assert!(!launchctl_reports_absent(
            service,
            Some(113),
            b"loaded\n",
            absent
        ));
        assert!(!launchctl_reports_absent(
            service,
            Some(113),
            b"",
            b"launchctl probe failed\n"
        ));
    }
}
