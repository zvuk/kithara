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
    ci::{cache::client_environment, config::CiConfig, kache, process::Process},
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
    /// Inside a GitLab CI job (`host:provision`), `CI_SERVER_URL` is exported
    /// with an empty `CI_SERVER_TOKEN`, turning `verify` into a selector that
    /// matches no runner in `config.toml` or `control.toml`.
    const VERIFY_CLEARED_ENV: [&'static str; 6] = [
        "CI_SERVER_URL",
        "CI_SERVER_TOKEN",
        "CI_SERVER_TLS_CA_FILE",
        "CI_SERVER_TLS_CERT_FILE",
        "CI_SERVER_TLS_KEY_FILE",
        "CONFIG_FILE",
    ];

    /// Cargo workers one admitted job may occupy.
    ///
    /// Derived rather than written down, because the two numbers drifted apart
    /// the one time they were: admission went from two jobs to three while this
    /// stayed at four, and twelve compilers on ten cores left nothing for the
    /// runner, sccache, and the linkers. The spare core is that remainder.
    fn cargo_build_jobs(&self) -> usize {
        self.config
            .host
            .cores
            .saturating_sub(1)
            .div_euclid(self.config.host.job_concurrency)
    }

    fn cargo_build_jobs_env(&self) -> String {
        format!("CARGO_BUILD_JOBS={}", self.cargo_build_jobs())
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

    /// Schedules a one-shot launchd agent that gracefully drains `gitlab-runner`
    /// with `SIGQUIT`, waits for all in-flight jobs to finish, and reloads the
    /// runner agent with its updated plist.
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

    /// launchd tears a service down asynchronously, and bootstrapping one
    /// that is still on its way out fails with `EIO` — which would leave the
    /// service unloaded and its process stopped.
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
        self.shell_config(self.config.host.job_concurrency - 1, registrations)
    }

    fn device_config(&self, token: &str) -> Result<String> {
        self.shell_config(
            1,
            [(consts::MAC_DEVICE_DESCRIPTION.to_owned(), token, 1, true)],
        )
    }

    fn measurement_config(&self, token: &str) -> Result<String> {
        self.shell_config(
            1,
            [(consts::MAC_MEASURE_DESCRIPTION.to_owned(), token, 1, false)],
        )
    }

    fn shell_config<'b>(
        &self,
        concurrency: usize,
        registrations: impl IntoIterator<Item = (String, &'b str, usize, bool)>,
    ) -> Result<String> {
        let cargo_build_jobs = self.cargo_build_jobs_env();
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
                (
                    "NEXTEST_TEST_THREADS".to_owned(),
                    self.cargo_build_jobs().to_string(),
                ),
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

    /// The control registration takes one job at a time, in a runner process
    /// of its own so the build registrations' `concurrent` never holds it. It
    /// carries no compiler cache and no host preflight: a control job compiles
    /// nothing and claims no room, and runs the host's installed CI executable
    /// rather than building one.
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

pub(super) fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

/// Provisioning reruns, and some sources are mode `0555` (Homebrew binaries),
/// so the destination cannot be reopened for writing. Stage beside it and
/// rename over it: renaming needs no write permission on the file itself, and
/// it never leaves the destination missing — clearing it first destroyed the
/// only copy whenever a command installed the executable it was running from.
///
/// Renaming is also what keeps a signed executable runnable. macOS validates a
/// signature once per inode and caches the verdict; rewriting the bytes in
/// place leaves that verdict attached to content it no longer describes, and
/// the kernel answers the next exec with SIGKILL. A rename installs a new
/// inode, so the next exec is validated afresh.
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
    use std::{
        collections::{BTreeMap, BTreeSet},
        ffi::{OsStr, OsString},
    };

    use super::*;
    use crate::{ci::config::fixture, testing::install_double};

    /// A token for every registration the host renders: one per macOS job it
    /// admits, and one for each other platform.
    fn tokens(config: &CiConfig) -> Tokens {
        Tokens {
            macos: (1..config.host.job_concurrency)
                .map(|number| format!("glrt-macos-{number}"))
                .collect(),
            android: "glrt-android".into(),
            release: "glrt-release".into(),
            device: "glrt-device".into(),
            measurement: "glrt-measurement".into(),
        }
    }

    fn build_registrations(manager: &RunnerManager<'_>, tokens: &Tokens) -> Vec<toml::Value> {
        [
            manager.runner_config(tokens).unwrap(),
            manager.device_config(&tokens.device).unwrap(),
            manager.measurement_config(&tokens.measurement).unwrap(),
        ]
        .into_iter()
        .flat_map(|text| {
            let value: toml::Value = toml::from_str(&text).unwrap();
            value["runners"].as_array().unwrap().clone()
        })
        .collect()
    }

    #[test]
    fn the_measurement_process_has_only_its_single_registration() {
        let config = fixture();
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);
        let measured: toml::Value =
            toml::from_str(&manager.measurement_config(&tokens.measurement).unwrap()).unwrap();
        assert_eq!(measured["concurrent"].as_integer(), Some(1));
        let registrations = measured["runners"].as_array().unwrap();
        assert_eq!(registrations.len(), 1);
        assert_eq!(registrations[0]["limit"].as_integer(), Some(1));
        assert_eq!(
            registrations[0]["token"].as_str(),
            Some(tokens.measurement.as_str())
        );
        for ordinary in [
            manager.runner_config(&tokens).unwrap(),
            manager.device_config(&tokens.device).unwrap(),
        ] {
            let ordinary: toml::Value = toml::from_str(&ordinary).unwrap();
            assert!(
                ordinary["runners"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|runner| runner["token"].as_str() != Some(tokens.measurement.as_str()))
            );
        }
    }

    #[test]
    fn simulator_capable_registrations_accept_a_custom_build_dir() {
        let mut config = fixture();
        config.host.job_concurrency = 5;
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        let general: toml::Value =
            toml::from_str(&manager.runner_config(&tokens).unwrap()).unwrap();
        assert_eq!(
            general["concurrent"].as_integer(),
            Some(config.host.job_concurrency as i64 - 1)
        );
        let mut macos = 0;
        for runner in general["runners"].as_array().unwrap() {
            let name = runner["name"].as_str().unwrap();
            if tokens
                .macos
                .iter()
                .any(|token| runner["token"].as_str() == Some(token))
            {
                macos += 1;
                assert_eq!(runner["limit"].as_integer(), Some(1), "{name}");
                assert_eq!(
                    runner["custom_build_dir"]["enabled"].as_bool(),
                    Some(true),
                    "{name}"
                );
            } else {
                assert_eq!(runner["limit"].as_integer(), Some(0), "{name}");
                assert!(runner.get("custom_build_dir").is_none(), "{name}");
            }
        }
        assert_eq!(macos, 4);

        let device: toml::Value =
            toml::from_str(&manager.device_config(&tokens.device).unwrap()).unwrap();
        assert_eq!(device["concurrent"].as_integer(), Some(1));
        let dedicated = &device["runners"][0];
        assert_eq!(dedicated["limit"].as_integer(), Some(1));
        assert_eq!(
            dedicated["custom_build_dir"]["enabled"].as_bool(),
            Some(true)
        );
        for text in [
            manager.measurement_config(&tokens.measurement).unwrap(),
            manager.control_config("glrt-control"),
        ] {
            let rendered: toml::Value = toml::from_str(&text).unwrap();
            for runner in rendered["runners"].as_array().unwrap() {
                assert!(runner.get("custom_build_dir").is_none());
            }
        }
    }

    #[test]
    fn the_device_process_preserves_the_total_host_capacity() {
        let mut config = fixture();
        let process = Process::new(Path::new("/"), BTreeMap::new());
        for concurrency in [2, 3, 4, 5] {
            config.host.job_concurrency = concurrency;
            let manager = RunnerManager::new(&config, &process);
            let tokens = tokens(&config);
            let general: toml::Value =
                toml::from_str(&manager.runner_config(&tokens).unwrap()).unwrap();
            let device: toml::Value =
                toml::from_str(&manager.device_config(&tokens.device).unwrap()).unwrap();
            assert_eq!(
                general["concurrent"].as_integer(),
                Some(concurrency as i64 - 1)
            );
            assert_eq!(device["concurrent"].as_integer(), Some(1));
            let dedicated = device["runners"].as_array().unwrap();
            assert_eq!(dedicated.len(), 1);
            assert_eq!(dedicated[0]["token"].as_str(), Some(tokens.device.as_str()));
            assert_eq!(dedicated[0]["limit"].as_integer(), Some(1));
            assert!(
                general["runners"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|runner| runner["token"].as_str() != Some(tokens.device.as_str()))
            );
            for runner in build_registrations(&manager, &tokens) {
                let expected = manager.cargo_build_jobs();
                let environment = runner["environment"].as_array().unwrap();
                for name in ["CARGO_BUILD_JOBS", "NEXTEST_TEST_THREADS"] {
                    let value = format!("{name}={expected}");
                    assert!(
                        environment
                            .iter()
                            .any(|entry| entry.as_str() == Some(value.as_str()))
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn shell_jobs_stop_before_sources_when_host_preflight_rejects() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = fixture();
        config.host.host_root = directory.path().join("host root");
        let bin = config.host.host_root.join("toolchains/shared-bin");
        fs::create_dir_all(&bin).unwrap();
        install_double(&bin, "kithara-ci");
        let process = Process::new(directory.path(), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        for runner in build_registrations(&manager, &tokens(&config)) {
            if runner["executor"].as_str() != Some("shell") {
                continue;
            }
            let hook = runner
                .get("pre_get_sources_script")
                .and_then(toml::Value::as_str)
                .expect("native jobs must check host admission before fetching sources");
            for code in [0, 73] {
                let trace = directory.path().join("preflight-arguments");
                let output = Command::new("bash")
                    .args(["-e", "-c", &format!("{hook}\nprintf 'admitted\\n'")])
                    .env("KITHARA_TEST_RULES", format!("kithara-ci:ci:*={code}"))
                    .env("KITHARA_TEST_TRACE", &trace)
                    .output()
                    .unwrap();
                assert_eq!(output.status.code(), Some(code), "{output:?}");
                assert_eq!(
                    output.stdout,
                    if code == 0 {
                        b"admitted\n".as_slice()
                    } else {
                        b""
                    },
                    "a rejected host must not start the source step"
                );
                assert!(
                    fs::read_to_string(&trace)
                        .unwrap()
                        .ends_with(" preflight\n")
                );
            }
        }
    }

    /// The budget has to leave the host a core. It is derived rather than
    /// written down because the two numbers drifted apart the one time they
    /// were separate: admission went from two jobs to three while the budget
    /// stayed at four, and twelve compilers on ten cores left the runner,
    /// sccache, and the linkers nothing to run on. Dividing admission into
    /// `cores - 1` is what keeps the remainder, and a formula dividing into
    /// `cores` would hand every core away and still render.
    ///
    /// That every rendered block carries the budget is
    /// `rendered_runner_configs_are_valid_toml_and_yaml`'s claim.
    #[test]
    fn the_cargo_budget_leaves_the_host_a_spare_core() {
        let root = crate::testing::workspace::root();
        let mut config = fixture();
        let process = Process::new(&root, BTreeMap::new());
        for (admitted, expected_workers) in [(2, 4), (3, 3), (4, 2), (5, 1)] {
            config.host.cores = 10;
            config.host.job_concurrency = admitted;
            let manager = RunnerManager::new(&config, &process);
            let workers = manager.cargo_build_jobs();
            assert_eq!(workers, expected_workers);
            assert!(admitted * workers < config.host.cores);
        }
    }

    #[test]
    fn the_general_runner_reserves_a_slot_for_the_device() {
        let root = crate::testing::workspace::root();
        let mut config = fixture();
        let process = Process::new(&root, BTreeMap::new());
        for concurrency in [2, 3, 4, 5] {
            config.host.cores = 10;
            config.host.job_concurrency = concurrency;
            let manager = RunnerManager::new(&config, &process);
            let rendered: toml::Value =
                toml::from_str(&manager.runner_config(&tokens(&config)).unwrap()).unwrap();
            assert_eq!(
                rendered["concurrent"].as_integer(),
                Some((concurrency - 1) as i64)
            );
            assert_eq!(
                rendered["runners"].as_array().unwrap().len(),
                concurrency + 1
            );
        }
    }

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

    #[test]
    fn shell_jobs_inherit_interactive_process_priority() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut config = fixture();
        config.host.host_root = directory.path().join("ci");
        let process = Process::new(directory.path(), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);

        manager
            .install_runner_agents(&manager.ci_home())
            .expect("render runner agents");

        let agents = manager.agent_root();
        let runner = fs::read_to_string(agents.join("com.zvuk.kithara-ci.gitlab-runner.plist"))
            .expect("read GitLab runner agent");
        assert!(!agents.join("com.zvuk.kithara-ci.colima.plist").exists());
        assert!(runner.contains("<key>ProcessType</key><string>Interactive</string>"));
        assert!(!runner.contains("<key>ProcessType</key><string>Background</string>"));
    }

    #[test]
    fn upgrade_boots_out_and_removes_the_legacy_macos_runner() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut config = fixture();
        config.host.host_root = directory.path().join("ci");
        let asked = directory.path().join("launchctl-arguments");
        let mut vars = BTreeMap::new();
        vars.insert(
            OsString::from("KITHARA_TEST_TRACE"),
            asked.clone().into_os_string(),
        );
        let process = Process::new(directory.path(), vars);
        let manager = RunnerManager::new(&config, &process);
        fs::create_dir_all(manager.agent_root()).expect("create launch agent directory");
        let legacy = manager
            .agent_root()
            .join("com.zvuk.kithara-ci.macos-runner.plist");
        fs::write(&legacy, "legacy").expect("seed legacy launch agent");
        let launchctl = install_double(directory.path(), "launchctl");

        manager
            .retire_legacy_macos_runner("gui/501", &launchctl)
            .expect("retire legacy runner");

        assert!(!legacy.exists());
        assert_eq!(
            fs::read_to_string(asked).expect("read launchctl arguments"),
            "bootout gui/501/com.zvuk.kithara-ci.macos-runner\n"
        );
    }

    fn legacy_runner_fixture(
        vars: BTreeMap<OsString, OsString>,
    ) -> (tempfile::TempDir, CiConfig, Process, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut config = fixture();
        config.host.host_root = directory.path().join("ci");
        let process = Process::new(directory.path(), vars);
        let manager = RunnerManager::new(&config, &process);
        fs::create_dir_all(manager.agent_root()).expect("create launch agent directory");
        let legacy = manager
            .agent_root()
            .join("com.zvuk.kithara-ci.macos-runner.plist");
        fs::write(&legacy, "legacy").expect("seed legacy launch agent");
        let launchctl = install_double(directory.path(), "launchctl");
        (directory, config, process, legacy, launchctl)
    }

    #[test]
    fn failed_legacy_bootout_preserves_a_loaded_service_plist() {
        let (_directory, config, process, legacy, launchctl) =
            legacy_runner_fixture(BTreeMap::from([(
                OsString::from("KITHARA_TEST_RULES"),
                OsString::from("launchctl:bootout:*=7"),
            )]));
        let manager = RunnerManager::new(&config, &process);

        let error = manager
            .retire_legacy_macos_runner("gui/501", &launchctl)
            .expect_err("a loaded service must make the failed bootout fatal");

        assert!(
            error.to_string().contains("retiring legacy macOS runner"),
            "unexpected retirement error: {error:#}"
        );
        assert!(legacy.is_file());
    }

    #[test]
    fn failed_legacy_bootout_removes_a_confirmed_absent_service_plist() {
        let (_directory, config, process, legacy, launchctl) =
            legacy_runner_fixture(BTreeMap::from([
                (
                    OsString::from("KITHARA_TEST_RULES"),
                    OsString::from("launchctl:bootout:*=7,launchctl:print:*=113"),
                ),
                (
                    OsString::from("KITHARA_TEST_STDERR"),
                    OsString::from(
                        "Bad request.\n\
                         Could not find service \"com.zvuk.kithara-ci.macos-runner\" \
                         in domain for user gui: 501\n",
                    ),
                ),
            ]));
        let manager = RunnerManager::new(&config, &process);

        manager
            .retire_legacy_macos_runner("gui/501", &launchctl)
            .expect("a confirmed absent service completes the migration");

        assert!(!legacy.exists());
    }

    #[test]
    fn legacy_runner_probe_failure_preserves_the_plist() {
        let (_directory, config, process, legacy, launchctl) =
            legacy_runner_fixture(BTreeMap::from([
                (
                    OsString::from("KITHARA_TEST_RULES"),
                    OsString::from("launchctl:bootout:*=7,launchctl:print:*=42"),
                ),
                (
                    OsString::from("KITHARA_TEST_STDERR"),
                    OsString::from("launchctl probe failed\n"),
                ),
            ]));
        let manager = RunnerManager::new(&config, &process);

        manager
            .retire_legacy_macos_runner("gui/501", &launchctl)
            .expect_err("an unclassified probe failure must stop migration");

        assert!(legacy.is_file());
    }

    #[test]
    fn runner_process_works_from_the_selected_checkout_root() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut config = fixture();
        config.host.host_root = directory.path().join("host");
        config.host.build_root = Some(directory.path().join("builds"));
        let process = Process::new(directory.path(), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);

        manager
            .install_runner_agents(&manager.ci_home())
            .expect("render runner agents");

        let runner = fs::read_to_string(
            manager
                .agent_root()
                .join("com.zvuk.kithara-ci.gitlab-runner.plist"),
        )
        .expect("read GitLab runner agent");
        let selected = config
            .host
            .build_root()
            .join("workspaces/gitlab")
            .display()
            .to_string();
        let stale = config
            .host
            .host_root
            .join("workspaces/gitlab")
            .display()
            .to_string();
        assert!(runner.contains(&selected));
        assert!(!runner.contains(&stale));
    }

    /// Provisioning loads every agent it installs: a runner process whose agent
    /// is written but never loaded serves nothing, and its jobs sit `pending`.
    /// The control registration runs in its own process, so the build
    /// registrations' `concurrent` never holds a control job.
    #[test]
    fn provisioning_loads_a_control_runner_of_its_own() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut config = fixture();
        config.host.host_root = directory.path().join("ci");
        let process = Process::new(directory.path(), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);

        manager
            .install_runner_agents(&manager.ci_home())
            .expect("render runner agents");

        let installed: BTreeSet<String> = fs::read_dir(manager.agent_root())
            .expect("read launch agents")
            .map(|entry| {
                let name = entry.expect("launch agent entry").file_name();
                name.to_string_lossy()
                    .trim_start_matches("com.zvuk.kithara-ci.")
                    .trim_end_matches(".plist")
                    .to_owned()
            })
            .collect();
        for agent in &installed {
            assert!(
                RunnerManager::AGENTS.contains(&agent.as_str()),
                "`{agent}` is installed but provisioning never loads it"
            );
        }
        let runner_root = manager.ci_home().join(".gitlab-runner");
        for (agent, config) in [
            ("gitlab-runner", "config.toml"),
            ("gitlab-runner-control", "control.toml"),
            ("gitlab-runner-device", "device.toml"),
            ("gitlab-runner-measured", "measured.toml"),
        ] {
            assert!(installed.contains(agent), "`{agent}` is not installed");
            let plist = fs::read_to_string(
                manager
                    .agent_root()
                    .join(format!("com.zvuk.kithara-ci.{agent}.plist")),
            )
            .expect("read runner agent");
            assert!(
                plist.contains(&runner_root.join(config).display().to_string()),
                "`{agent}` does not run {config}"
            );
        }
    }

    /// A control job takes no build slot and builds nothing: one job at a
    /// time, under a limit of its own, with no compiler cache, no Cargo job
    /// budget and no host preflight, and with the host's installed CI
    /// executable to run.
    #[test]
    fn the_control_runner_takes_one_job_and_compiles_nothing() {
        let root = crate::testing::workspace::root();
        let config = fixture();
        let process = Process::new(&root, BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);

        let rendered: toml::Value =
            toml::from_str(&manager.control_config("glrt-control")).expect("valid TOML");

        assert_eq!(rendered["concurrent"].as_integer(), Some(1));
        let runners = rendered["runners"].as_array().expect("runners");
        assert_eq!(runners.len(), 1, "one control registration");
        let runner = &runners[0];
        assert_eq!(runner["token"].as_str(), Some("glrt-control"));
        assert_eq!(runner["limit"].as_integer(), Some(1));
        assert_eq!(runner["executor"].as_str(), Some("shell"));
        assert!(runner.get("pre_get_sources_script").is_none());
        let environment: Vec<&str> = runner["environment"]
            .as_array()
            .expect("environment")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        for compiler in ["SCCACHE_", "KACHE_", "CARGO_BUILD_JOBS="] {
            assert!(
                !environment.iter().any(|entry| entry.starts_with(compiler)),
                "the control runner configures {compiler}: {environment:?}"
            );
        }
        assert!(
            environment
                .iter()
                .any(|entry| entry.starts_with("KITHARA_CI_HOST_BINARY=")),
            "{environment:?}"
        );
    }

    /// Every token gets a runner, and macOS runs on the host. A tag with no
    /// runner behind it does not fail: its jobs sit `pending` until someone
    /// notices, which is how an evening went.
    #[test]
    fn every_token_has_a_runner_and_macos_runs_on_the_host() {
        let root = crate::testing::workspace::root();
        let config = fixture();
        let process = Process::new(&root, BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        let runners = build_registrations(&manager, &tokens);
        let runner = |token: &str| {
            runners
                .iter()
                .find(|runner| runner["token"].as_str() == Some(token))
                .unwrap_or_else(|| panic!("{token} has no runner, so its jobs will never be taken"))
        };
        for token in [&tokens.android, &tokens.release] {
            assert_eq!(runner(token)["limit"].as_integer(), Some(0));
        }
        assert_eq!(runner(&tokens.device)["limit"].as_integer(), Some(1));
        for token in &tokens.macos {
            assert_eq!(runner(token)["executor"].as_str(), Some("shell"));
        }
    }

    /// The host takes one macOS job at a time per registration, and registers
    /// as many as it admits jobs. A registration holding one job checks it out
    /// at the same path every time, so a lane bound to it finds the build root
    /// beside that checkout as it left it; a registration holding two puts the
    /// second at another path, and a lane lands on whichever is free.
    #[test]
    fn the_macos_host_registers_one_single_job_runner_per_admitted_job() {
        let config = fixture();
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        let runners = build_registrations(&manager, &tokens);
        let macos: Vec<&toml::Value> = runners
            .iter()
            .filter(|runner| {
                tokens
                    .macos
                    .iter()
                    .any(|token| runner["token"].as_str() == Some(token))
                    || runner["token"].as_str() == Some(tokens.device.as_str())
            })
            .collect();
        assert_eq!(
            macos.len(),
            config.host.job_concurrency,
            "one macOS registration per admitted job"
        );
        for runner in &macos {
            assert_eq!(
                runner.get("limit").and_then(toml::Value::as_integer),
                Some(1),
                "{} takes more than one job at a time",
                runner["name"]
            );
        }
        let names: BTreeSet<&str> = macos
            .iter()
            .filter_map(|runner| runner["name"].as_str())
            .collect();
        assert_eq!(
            names.len(),
            macos.len(),
            "two macOS registrations share a name"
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

    #[test]
    fn rendered_runner_configs_are_valid_toml_and_yaml() {
        let root = crate::testing::workspace::root();
        let config = fixture();
        let process = Process::new(&root, BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        let rendered: toml::Value =
            toml::from_str(&manager.runner_config(&tokens).unwrap()).unwrap();
        assert_eq!(
            rendered["concurrent"].as_integer(),
            Some(config.host.job_concurrency as i64 - 1)
        );
        let runners = build_registrations(&manager, &tokens);
        assert_eq!(
            runners.len(),
            3 + config.host.job_concurrency,
            "one registration per runner token"
        );
        assert_eq!(
            runners
                .iter()
                .filter(|runner| runner["executor"].as_str() == Some("docker"))
                .count(),
            0,
            "Mac runners must not require a Linux guest"
        );
        assert_eq!(
            runners
                .iter()
                .filter(|runner| runner["executor"].as_str() == Some("shell"))
                .count(),
            runners.len(),
            "all build registrations use the native shell executor"
        );
        let shell_cache_roots: Vec<&str> = runners
            .iter()
            .filter(|runner| runner["executor"].as_str() == Some("shell"))
            .flat_map(|runner| runner["environment"].as_array().into_iter().flatten())
            .filter_map(toml::Value::as_str)
            .filter(|entry| entry.starts_with("KITHARA_CI_CACHE_ROOT="))
            .collect();
        assert_eq!(shell_cache_roots.len(), runners.len());
        assert!(
            shell_cache_roots
                .windows(2)
                .all(|roots| roots[0] == roots[1]),
            "all shell registrations must contend on one host-global slot root"
        );
        let deployed_inputs = [
            (
                "KITHARA_CI_PINS=",
                config.host.host_root.join("services/pins.toml"),
            ),
            (
                "KITHARA_CI_HOST_BINARY=",
                config
                    .host
                    .host_root
                    .join("toolchains/shared-bin/kithara-ci"),
            ),
        ];
        for runner in &runners {
            let environment = runner["environment"].as_array().unwrap();
            for (prefix, path) in &deployed_inputs {
                let values: Vec<&str> = environment
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .filter(|entry| entry.starts_with(prefix))
                    .collect();
                if runner["executor"].as_str() == Some("shell") {
                    assert_eq!(
                        values,
                        [format!("{prefix}{}", path.display())],
                        "{} must use deployed host inputs",
                        runner["name"]
                    );
                } else {
                    assert!(
                        values.is_empty(),
                        "the guest cannot read host service paths"
                    );
                }
            }
            assert!(
                runner["environment"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| {
                        value.as_str() == Some(manager.cargo_build_jobs_env().as_str())
                    }),
                "{} has no per-job Cargo CPU budget",
                runner["name"]
            );
            let test_budget = format!("NEXTEST_TEST_THREADS={}", manager.cargo_build_jobs());
            assert!(
                environment
                    .iter()
                    .any(|value| value.as_str() == Some(test_budget.as_str())),
                "{} has no per-job test CPU budget",
                runner["name"]
            );
            let pinned_toolchain = format!("RUSTUP_TOOLCHAIN={}", config.pins.stable_toolchain);
            assert!(
                runner["environment"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| value.as_str() == Some(pinned_toolchain.as_str())),
                "{} must carry the pinned RUSTUP_TOOLCHAIN from --pins",
                runner["name"]
            );
        }
    }

    fn scoped_config(directory: &Path) -> CiConfig {
        use std::os::unix::fs::PermissionsExt;

        let env_file = directory.join("cache.env");
        fs::write(
            &env_file,
            "SCCACHE_BUCKET=cache\nSCCACHE_ENDPOINT=http://127.0.0.1:19000\nAWS_ACCESS_KEY_ID=key\nAWS_SECRET_ACCESS_KEY=secret\n",
        )
        .expect("write cache environment");
        fs::set_permissions(&env_file, fs::Permissions::from_mode(0o600))
            .expect("restrict cache environment");
        let mut config = fixture();
        config.host.sccache_s3_env_file = Some(env_file);
        config
    }

    #[test]
    fn every_runner_names_a_kache_host_file_it_can_reach() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let config = scoped_config(directory.path());
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let files = manager.kache_host_files().expect("the host files render");

        let shared = config.host.host_root.join("cache").join(consts::KACHE_DIR);
        for runner in build_registrations(&manager, &tokens(&config)) {
            let named = shared.join(consts::KACHE_HOST_FILE);
            let store = config
                .host
                .host_root
                .join("cache/bootstrap")
                .join(format!("macos-{}", std::env::consts::ARCH))
                .join(consts::KACHE_DIR);
            let endpoint = "http://127.0.0.1:19000";
            let entry = format!("KACHE_HOST_CONFIG={}", named.display());
            assert!(
                runner["environment"]
                    .as_array()
                    .expect("runner environment")
                    .iter()
                    .any(|value| value.as_str() == Some(entry.as_str())),
                "{} does not name {entry}: {runner}",
                runner["name"]
            );
            let written = shared.join(named.file_name().expect("a file name"));
            let (_, contents) = files
                .iter()
                .find(|(path, _)| *path == written)
                .unwrap_or_else(|| panic!("{} is not written", written.display()));
            let file: toml::Table = toml::from_str(contents).expect("the host file is TOML");
            assert_eq!(
                file["cache"]["local_store"].as_str().map(PathBuf::from),
                Some(store)
            );
            assert_eq!(
                file["cache"]["local_max_size"].as_str(),
                Some(config.host.sccache_size.as_str())
            );
            assert_eq!(file["cache"]["remote"]["endpoint"].as_str(), Some(endpoint));
            assert_eq!(file["cache"]["remote"]["bucket"].as_str(), Some("cache"));
        }
    }

    #[test]
    fn bootstrap_compiler_stores_belong_to_their_execution_kernel() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let config = scoped_config(directory.path());
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        for (path, contents) in manager.kache_host_files().expect("host files") {
            let config: toml::Value = toml::from_str(&contents).expect("host configuration");
            let store = Path::new(
                config["cache"]["local_store"]
                    .as_str()
                    .expect("local store"),
            );
            assert_eq!(path.file_name(), Some(OsStr::new(consts::KACHE_HOST_FILE)));
            assert!(
                store
                    .components()
                    .any(|part| part.as_os_str().to_string_lossy().starts_with("macos-"))
            );
        }
    }

    #[test]
    fn every_runner_inherits_the_configured_s3_cache_environment() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("temporary directory");
        let env_file = directory.path().join("cache.env");
        fs::write(
            &env_file,
            "SCCACHE_BUCKET=cache\nSCCACHE_S3_KEY_PREFIX=sccache\nSCCACHE_ENDPOINT=http://127.0.0.1:19000\nSCCACHE_REGION=us-east-1\nSCCACHE_S3_USE_SSL=false\nAWS_ACCESS_KEY_ID=key\nAWS_SECRET_ACCESS_KEY=secret\nAWS_EC2_METADATA_DISABLED=true\n",
        )
        .expect("write cache environment");
        fs::set_permissions(&env_file, fs::Permissions::from_mode(0o600))
            .expect("restrict cache environment");

        let mut config = fixture();
        config.host.sccache_s3_env_file = Some(env_file);
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        for runner in build_registrations(&manager, &tokens) {
            assert!(
                runner["environment"]
                    .as_array()
                    .expect("runner environment")
                    .iter()
                    .any(|value| value.as_str() == Some("SCCACHE_BUCKET=cache")),
                "{} does not inherit the S3 cache: {runner}",
                runner["name"]
            );
            let endpoint = "SCCACHE_ENDPOINT=http://127.0.0.1:19000";
            assert!(
                runner["environment"]
                    .as_array()
                    .expect("runner environment")
                    .iter()
                    .any(|value| value.as_str() == Some(endpoint)),
                "{} cannot reach the S3 endpoint: {runner}",
                runner["name"]
            );
        }
    }

    #[test]
    fn every_runner_names_one_cargo_home_and_a_compiler_cache_socket_of_its_own() {
        let config = fixture();
        let process = Process::new(Path::new("/"), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        let runners = build_registrations(&manager, &tokens);
        let mut shell_homes = BTreeMap::new();
        let mut shell_sockets = BTreeMap::new();
        for runner in &runners {
            let name = runner["name"].as_str().expect("a runner has a name");
            let environment: Vec<&str> = runner["environment"]
                .as_array()
                .expect("runner environment")
                .iter()
                .filter_map(toml::Value::as_str)
                .collect();
            let home = environment
                .iter()
                .find_map(|entry| entry.strip_prefix("CARGO_HOME="))
                .unwrap_or_else(|| panic!("{name} names no Cargo home"));
            assert!(runner.get("docker").is_none(), "Mac runners must be native");
            shell_homes.insert(name, home);
            let socket = environment
                .iter()
                .find_map(|entry| entry.strip_prefix("SCCACHE_SERVER_UDS="))
                .unwrap_or_else(|| panic!("{name} names no compiler-cache socket"));
            shell_sockets.insert(socket, name);
        }
        let homes: Vec<&&str> = shell_homes.values().collect();
        assert_eq!(
            homes.len(),
            3 + config.host.job_concurrency,
            "every host runner names its home"
        );
        assert_eq!(
            shell_sockets.len(),
            homes.len(),
            "two host runners share a compiler-cache socket: {shell_sockets:?}"
        );
        assert!(
            homes.windows(2).all(|pair| pair[0] == pair[1]),
            "the host runners fetch into one home: {shell_homes:?}"
        );
        assert!(
            Path::new(homes[0]).starts_with(config.host.build_root()),
            "the host runners' home is not on the build volume: {shell_homes:?}"
        );
    }

    #[test]
    fn generated_configs_trust_the_platform_store_only() {
        let root = crate::testing::workspace::root();
        let config = fixture();
        let process = Process::new(&root, BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);
        let tokens = tokens(&config);

        let runner = manager.runner_config(&tokens).unwrap();
        let device = manager.device_config(&tokens.device).unwrap();
        for rendered in [&runner, &device] {
            for forbidden in [
                "tls-ca-file",
                "tls_ca_file",
                "ca.crt",
                "kithara-certs",
                "shared-certs",
                "tls-skip-verify",
                "insecure",
            ] {
                assert!(
                    !rendered.contains(forbidden),
                    "rendered CI configuration must not carry {forbidden}"
                );
            }
        }
        assert!(runner.contains(&config.host.gitlab_origin()));
    }

    /// Homebrew ships tools as mode `0555`, so a plain `fs::copy` onto a
    /// previous provisioning pass fails with EACCES.
    #[cfg(unix)]
    #[test]
    fn replacing_a_read_only_file_succeeds() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        fs::write(&source, "new").unwrap();
        fs::write(&destination, "old").unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o555)).unwrap();

        replace_file(&source, &destination).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "new");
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
    fn verify_command_strips_gitlab_ci_selector_env_vars() {
        let root = crate::testing::workspace::root();
        let config = fixture();
        let process = Process::new(
            &root,
            BTreeMap::from([
                ("CI_SERVER_URL".into(), "https://gitlab.example".into()),
                ("CI_SERVER_TOKEN".into(), "stale".into()),
                ("CONFIG_FILE".into(), "/tmp/other.toml".into()),
            ]),
        );
        let manager = RunnerManager::new(&config, &process);
        let command = manager
            .verify_command(Path::new("/Users/kithara-ci/.gitlab-runner/config.toml"))
            .unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "verify",
                "--config",
                "/Users/kithara-ci/.gitlab-runner/config.toml"
            ]
        );
        let envs: BTreeMap<_, _> = command
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(ToOwned::to_owned)))
            .collect();
        for name in RunnerManager::VERIFY_CLEARED_ENV {
            assert_eq!(
                envs.get(name),
                Some(&None),
                "`gitlab-runner verify` must clear `{name}` so CI job env does not activate selector filtering"
            );
        }
    }

    #[cfg(unix)]
    fn write_activate_launchctl(
        dir: &Path,
        log: &Path,
        state: &Path,
        fail_bootout: &Path,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let fake = dir.join("launchctl");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\n\
                 set -eu\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 cmd=\"$1\"\n\
                 target=\"$2\"\n\
                 key=$(printf '%s' \"$target\" | tr '/' '_')\n\
                 label=\"${{target##*/}}\"\n\
                 case \"$cmd\" in\n\
                   print)\n\
                     if [ -f '{state}/'\"$key\" ]; then\n\
                       exit 0\n\
                     fi\n\
                     printf 'Bad request.\\nCould not find service \"%s\" in domain for user gui: 501\\n' \"$label\" >&2\n\
                     exit 113\n\
                     ;;\n\
                   bootout)\n\
                     if [ -f '{fail_bootout}' ] && [ \"$target\" = \"$(cat '{fail_bootout}')\" ]; then\n\
                       echo 'Boot-out failed: 1: Operation not permitted' >&2\n\
                       exit 1\n\
                     fi\n\
                     if [ ! -f '{state}/'\"$key\" ]; then\n\
                       echo 'Boot-out failed: 3: No such process' >&2\n\
                       exit 3\n\
                     fi\n\
                     rm -f '{state}/'\"$key\"\n\
                     ;;\n\
                   bootstrap) : ;;\n\
                   enable) : ;;\n\
                   kickstart)\n\
                     target=\"$3\"\n\
                     key=$(printf '%s' \"$target\" | tr '/' '_')\n\
                     touch '{state}/'\"$key\"\n\
                     ;;\n\
                 esac\n",
                log = log.display(),
                state = state.display(),
                fail_bootout = fail_bootout.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[cfg(unix)]
    fn seed_activate_agents(manager: &RunnerManager<'_>, state: &Path) {
        let first = manager.install_runner_agents(&manager.ci_home()).unwrap();
        assert_eq!(
            first,
            BTreeSet::from([
                "gitlab-runner",
                "gitlab-runner-control",
                "gitlab-runner-device",
                "gitlab-runner-measured"
            ])
        );
        let second = manager.install_runner_agents(&manager.ci_home()).unwrap();
        assert!(second.is_empty(), "identical plists must report no change");

        for agent in ["cleanup", "health"] {
            fs::write(
                manager
                    .agent_root()
                    .join(format!("com.zvuk.kithara-ci.{agent}.plist")),
                "<plist/>",
            )
            .unwrap();
        }
        for name in RunnerManager::AGENTS {
            fs::write(
                state.join(format!("gui_501_com.zvuk.kithara-ci.{name}")),
                "",
            )
            .unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn activate_defers_runner_reloads_via_detached_graceful_drain() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = fixture();
        config.host.host_root = directory.path().join("ci");
        let process = Process::new(directory.path(), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);

        let log = directory.path().join("launchctl.log");
        let state = directory.path().join("loaded");
        let fail_bootout = directory.path().join("fail_bootout");
        fs::create_dir_all(&state).unwrap();
        seed_activate_agents(&manager, &state);
        let fake = write_activate_launchctl(directory.path(), &log, &state, &fail_bootout);

        manager
            .activate_with("gui/501", &fake, Some(&BTreeSet::new()))
            .unwrap();
        let unchanged_log = fs::read_to_string(&log).unwrap();
        assert!(
            unchanged_log.contains("bootout gui/501/com.zvuk.kithara-ci.cleanup"),
            "{unchanged_log}"
        );
        assert!(
            unchanged_log.contains("bootout gui/501/com.zvuk.kithara-ci.health"),
            "{unchanged_log}"
        );
        for runner in RunnerManager::RUNNER_AGENTS {
            assert!(
                !unchanged_log.contains(&format!("bootout gui/501/com.zvuk.kithara-ci.{runner}\n")),
                "unchanged runner {runner} must not be booted out: {unchanged_log}"
            );
            assert!(
                !unchanged_log.contains(&format!("reload-{runner}")),
                "unchanged runner {runner} needs no detached reload: {unchanged_log}"
            );
        }

        fs::write(&log, "").unwrap();
        manager.activate_with("gui/501", &fake, None).unwrap();
        let reload_log = fs::read_to_string(&log).unwrap();
        for runner in RunnerManager::RUNNER_AGENTS {
            assert!(
                !reload_log.contains(&format!("bootout gui/501/com.zvuk.kithara-ci.{runner}\n")),
                "runner {runner} must never be synchronously booted out: {reload_log}"
            );
            assert!(
                reload_log.contains(&format!(
                    "kickstart -k gui/501/com.zvuk.kithara-ci.reload-{runner}"
                )),
                "runner {runner} must schedule a detached reload agent: {reload_log}"
            );
            let reload_plist = fs::read(
                manager
                    .agent_root()
                    .join(format!("com.zvuk.kithara-ci.reload-{runner}.plist")),
            )
            .unwrap();
            let parsed = plist::Value::from_reader_xml(reload_plist.as_slice()).unwrap();
            let args = parsed
                .as_dictionary()
                .unwrap()
                .get("ProgramArguments")
                .unwrap()
                .as_array()
                .unwrap();
            let script = args[2].as_string().unwrap();
            let disable_pos = script
                .find(&format!("disable 'gui/501/com.zvuk.kithara-ci.{runner}'"))
                .expect("disables runner before SIGQUIT");
            let quit_pos = script.find("kill -QUIT").expect("sends SIGQUIT");
            let wait_pos = script.find("kill -0").expect("waits for process exit");
            let bootout_pos = script
                .find(&format!("bootout 'gui/501/com.zvuk.kithara-ci.{runner}'"))
                .expect("boots out runner after drain");
            let bootstrap_pos = script
                .find("bootstrap 'gui/501'")
                .expect("bootstraps updated plist");
            let enable_pos = script
                .rfind(&format!("enable 'gui/501/com.zvuk.kithara-ci.{runner}'"))
                .expect("enables runner after bootstrap");
            assert!(
                disable_pos < quit_pos
                    && quit_pos < wait_pos
                    && wait_pos < bootout_pos
                    && bootout_pos < bootstrap_pos
                    && bootstrap_pos < enable_pos,
                "reload order must be disable -> SIGQUIT -> wait -> bootout -> bootstrap -> enable: {script}"
            );
            assert!(
                script.contains(&RunnerManager::MAX_RUNNER_JOB_TIMEOUT_SECS.to_string()),
                "drain wait must use the max runner job timeout: {script}"
            );
            let bootstrap_line = script
                .lines()
                .find(|line| line.contains("bootstrap 'gui/501'"))
                .unwrap();
            assert!(
                !bootstrap_line.contains("|| true"),
                "bootstrap failure must not be swallowed: {bootstrap_line}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn activate_propagates_non_absent_reload_bootout_error() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = fixture();
        config.host.host_root = directory.path().join("ci");
        let process = Process::new(directory.path(), BTreeMap::new());
        let manager = RunnerManager::new(&config, &process);

        let log = directory.path().join("launchctl.log");
        let state = directory.path().join("loaded");
        let fail_bootout = directory.path().join("fail_bootout");
        fs::create_dir_all(&state).unwrap();
        seed_activate_agents(&manager, &state);
        fs::write(
            state.join("gui_501_com.zvuk.kithara-ci.reload-gitlab-runner"),
            "",
        )
        .unwrap();
        fs::write(
            &fail_bootout,
            "gui/501/com.zvuk.kithara-ci.reload-gitlab-runner",
        )
        .unwrap();
        let fake = write_activate_launchctl(directory.path(), &log, &state, &fail_bootout);

        let error = manager
            .activate_with("gui/501", &fake, Some(&BTreeSet::from(["gitlab-runner"])))
            .expect_err("bootout error on loaded reload agent must propagate");
        assert!(
            error
                .to_string()
                .contains("unload previous detached runner reload agent"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    fn write_reload_script_launchctl(
        dir: &Path,
        log: &Path,
        loaded: &Path,
        pid_file: &Path,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let fake = dir.join("launchctl");
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\n\
                 set -eu\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 cmd=\"$1\"\n\
                 target=\"$2\"\n\
                 case \"$cmd\" in\n\
                   print)\n\
                     [ -f '{loaded}' ] || exit 113\n\
                     printf '\\tstate = running\\n\\tpid = %s\\n' \"$(cat '{pid_file}')\"\n\
                     ;;\n\
                   bootout)\n\
                     if [ \"$target\" = 'gui/501/com.zvuk.kithara-ci.gitlab-runner' ]; then\n\
                       rm -f '{loaded}'\n\
                     fi\n\
                     ;;\n\
                   disable|bootstrap|enable|kickstart) : ;;\n\
                 esac\n",
                log = log.display(),
                loaded = loaded.display(),
                pid_file = pid_file.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[cfg(unix)]
    fn wait_for_marker(path: &Path) {
        for _ in 0..100 {
            if path.is_file() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("child marker {} did not appear in time", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn detached_reload_script_drains_runner_with_sigquit_before_bootstrap() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("launchctl.log");
        let loaded = directory.path().join("loaded");
        let pid_file = directory.path().join("runner.pid");
        let quit_marker = directory.path().join("quit.marker");
        let ready_marker = directory.path().join("ready.marker");
        let reload_plist = directory.path().join("reload.plist");
        let target_plist = directory.path().join("runner.plist");
        fs::write(&loaded, "").unwrap();
        fs::write(&reload_plist, "<plist/>").unwrap();
        fs::write(&target_plist, "<plist/>").unwrap();
        let fake = write_reload_script_launchctl(directory.path(), &log, &loaded, &pid_file);

        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                &format!(
                    "trap 'printf quit > \"{}\"; exit 0' QUIT; \
                     printf ready > \"{}\"; \
                     while :; do sleep 0.05; done",
                    quit_marker.display(),
                    ready_marker.display(),
                ),
            ])
            .spawn()
            .unwrap();
        fs::write(&pid_file, child.id().to_string()).unwrap();
        wait_for_marker(&ready_marker);
        // Reap the child as launchd does in production so it does not linger as a zombie.
        let reaper = thread::spawn(move || child.wait().unwrap());

        let script = detached_reload_script(&DetachedReloadSpec {
            launchctl: fake.to_str().unwrap(),
            domain: "gui/501",
            target_service: "gui/501/com.zvuk.kithara-ci.gitlab-runner",
            target_plist: target_plist.to_str().unwrap(),
            reload_service: "gui/501/com.zvuk.kithara-ci.reload-gitlab-runner",
            reload_plist: reload_plist.to_str().unwrap(),
            drain_timeout_secs: 10,
        });
        let output = Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        let status = reaper.join().unwrap();
        assert!(status.success(), "child should exit cleanly on SIGQUIT");
        assert!(
            output.status.success(),
            "reload script failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(&quit_marker).unwrap(), "quit");
        assert!(
            !reload_plist.exists(),
            "reload script must clean up its own plist"
        );
        let calls = fs::read_to_string(&log).unwrap();
        let disable = calls
            .find("disable gui/501/com.zvuk.kithara-ci.gitlab-runner\n")
            .expect("disable before SIGQUIT");
        let bootout = calls
            .find("bootout gui/501/com.zvuk.kithara-ci.gitlab-runner\n")
            .expect("bootout after drain");
        let bootstrap = calls
            .find(&format!("bootstrap gui/501 {}", target_plist.display()))
            .expect("bootstrap after unload");
        let enable = calls
            .find("enable gui/501/com.zvuk.kithara-ci.gitlab-runner\n")
            .expect("enable after bootstrap");
        let kickstart = calls
            .find("kickstart -k gui/501/com.zvuk.kithara-ci.gitlab-runner\n")
            .expect("kickstart after enable");
        assert!(
            disable < bootout && bootout < bootstrap && bootstrap < enable && enable < kickstart,
            "unexpected launchctl sequence:\n{calls}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn detached_reload_script_aborts_on_drain_timeout_without_bootout() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("launchctl.log");
        let loaded = directory.path().join("loaded");
        let pid_file = directory.path().join("runner.pid");
        let stuck_ready = directory.path().join("stuck.ready");
        let reload_plist = directory.path().join("reload.plist");
        let target_plist = directory.path().join("runner.plist");
        fs::write(&loaded, "").unwrap();
        fs::write(&reload_plist, "<plist/>").unwrap();
        fs::write(&target_plist, "<plist/>").unwrap();
        let fake = write_reload_script_launchctl(directory.path(), &log, &loaded, &pid_file);

        let mut stuck = Command::new("/bin/sh")
            .args([
                "-c",
                &format!(
                    "trap '' QUIT; printf ready > \"{}\"; exec sleep 30",
                    stuck_ready.display()
                ),
            ])
            .spawn()
            .unwrap();
        fs::write(&pid_file, stuck.id().to_string()).unwrap();
        wait_for_marker(&stuck_ready);

        let timeout_script = detached_reload_script(&DetachedReloadSpec {
            launchctl: fake.to_str().unwrap(),
            domain: "gui/501",
            target_service: "gui/501/com.zvuk.kithara-ci.gitlab-runner",
            target_plist: target_plist.to_str().unwrap(),
            reload_service: "gui/501/com.zvuk.kithara-ci.reload-gitlab-runner",
            reload_plist: reload_plist.to_str().unwrap(),
            drain_timeout_secs: 1,
        });
        let timeout_output = Command::new("/bin/sh")
            .args(["-c", &timeout_script])
            .output()
            .unwrap();
        let _ = stuck.kill();
        let _ = stuck.wait();
        assert!(!timeout_output.status.success());
        let stderr = String::from_utf8_lossy(&timeout_output.stderr);
        assert!(
            stderr.contains("timed out"),
            "missing timeout log: {stderr}"
        );
        let timeout_calls = fs::read_to_string(&log).unwrap();
        assert!(
            timeout_calls.contains("disable gui/501/com.zvuk.kithara-ci.gitlab-runner\n"),
            "drain must disable the runner before SIGQUIT: {timeout_calls}"
        );
        assert!(
            timeout_calls.contains("enable gui/501/com.zvuk.kithara-ci.gitlab-runner\n"),
            "timed-out drain must re-enable the runner before aborting: {timeout_calls}"
        );
        assert!(
            !timeout_calls.contains("bootout gui/501/com.zvuk.kithara-ci.gitlab-runner\n"),
            "timed-out drain must not force-bootout the runner: {timeout_calls}"
        );
        assert!(
            !timeout_calls.contains("bootstrap gui/501"),
            "timed-out drain must not bootstrap over the running runner: {timeout_calls}"
        );
    }
}
