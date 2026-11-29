use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::ci::process::Process;

/// What the provisioning pass is told about the machine it is on.
pub(super) struct Provision<'a> {
    pub(super) process: &'a Process,
    /// Machine profile, as this platform's command spells it.
    pub(super) config: &'a Path,
    /// Reviewed build pins tracked in the repository.
    pub(super) pins: &'a Path,
}

impl Provision<'_> {
    /// Run one of this host's own subcommands again, as root, using the
    /// current executable.
    pub(super) fn as_root(&self, platform: &str, step: &str) -> Result<()> {
        let executable = std::env::current_exe().context("locating this executable")?;
        self.as_root_executable(&executable, platform, step)
    }

    /// Run one of this host's own subcommands again, as root, invoking
    /// `executable` with a fixed argument shape.
    ///
    /// The provisioning job is served by the unprivileged runner user, so the
    /// steps that own root-owned files — the installed executable, the service
    /// definitions — cannot run in-process. `sudo -n` never prompts: a machine
    /// that has not granted this fails the step with the exact sudoers rule to
    /// grant instead of hanging the pipeline on a password nobody is there to
    /// type.
    pub(super) fn as_root_executable(
        &self,
        executable: &Path,
        platform: &str,
        step: &str,
    ) -> Result<()> {
        let executable = path_text(executable)?;
        let config = path_text(self.config)?;
        let pins = path_text(self.pins)?;
        let arguments = root_arguments(executable, platform, config, pins, step);
        if self.process.capture("id", &["-u"], "current user id")? == "0" {
            return self
                .process
                .run(arguments[0], &arguments[1..], &format!("{platform} {step}"));
        }
        let mut command = self.process.command("sudo");
        command.arg("-n").args(arguments);
        let rule = sudoers_rule("<runner user>", executable, platform, config, pins, step);
        self.process
            .run_command(&mut command, &format!("{platform} {step} as root"))
            .with_context(|| {
                format!(
                    "this machine does not let the runner user run `{step}` as root. \
                     Grant exactly that one command, and nothing else, with a line in \
                     /etc/sudoers.d/kithara-ci: `{rule}`"
                )
            })
    }
}

fn root_arguments<'a>(
    executable: &'a str,
    platform: &'a str,
    config: &'a str,
    pins: &'a str,
    step: &'a str,
) -> [&'a str; 9] {
    [
        executable, "ci", "host", platform, "--config", config, "--pins", pins, step,
    ]
}

fn sudoers_rule(
    user: &str,
    executable: &str,
    platform: &str,
    config: &str,
    pins: &str,
    step: &str,
) -> String {
    format!(
        "{user} ALL=(root) NOPASSWD: {}",
        root_arguments(executable, platform, config, pins, step).join(" ")
    )
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

/// Provision the machine this is running on. A machine only ever provisions
/// itself: the profile, the images and the services are all local, and the
/// platform decides which of them there are.
pub(super) fn run(process: &Process, config: Option<&Path>, pins: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        let config = config.context(
            "the macOS host profile lives outside the repository; \
             pass --config or export KITHARA_CI_HOST_CONFIG",
        )?;
        return super::mac::command::provision(&Provision {
            process,
            config,
            pins,
        });
    }
    if cfg!(target_os = "linux") {
        return super::linux::command::provision(process, config, pins);
    }
    bail!("no CI host provisioning for this platform");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudoers_rule_names_exact_command_without_wildcards() {
        let rule = sudoers_rule(
            "kithara-ci",
            "/Volumes/KitharaCI/toolchains/shared-bin/kithara-ci",
            "mac",
            "/etc/kithara-ci/mac-host.toml",
            ".config/ci-pins.toml",
            "install-services",
        );
        assert_eq!(
            rule,
            "kithara-ci ALL=(root) NOPASSWD: /Volumes/KitharaCI/toolchains/shared-bin/kithara-ci \
             ci host mac --config /etc/kithara-ci/mac-host.toml --pins .config/ci-pins.toml \
             install-services"
        );
        assert!(!rule.contains('*'));
    }

    /// The Mac provisioning step must invoke the stable installed binary under
    /// `shared-bin/kithara-ci` with a fixed argument shape — never `current_exe`,
    /// whose `.git/xtask-cache/generation-<hash>` path changes on every build.
    #[cfg(unix)]
    #[test]
    fn mac_provision_sudo_invokes_stable_shared_binary_with_fixed_arguments() {
        use std::{collections::BTreeMap, ffi::OsString, fs, os::unix::fs::PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let log = temp.path().join("sudo.argv");

        let id_script = bin.join("id");
        fs::write(&id_script, "#!/bin/sh\necho 503\n").unwrap();
        fs::set_permissions(&id_script, fs::Permissions::from_mode(0o755)).unwrap();

        let sudo_script = bin.join("sudo");
        fs::write(
            &sudo_script,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&sudo_script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut env = BTreeMap::new();
        env.insert(OsString::from("PATH"), bin.as_os_str().to_os_string());
        let process = Process::new(temp.path(), env);
        let provision = Provision {
            process: &process,
            config: Path::new("/etc/kithara-ci/mac-host.toml"),
            pins: Path::new(".config/ci-pins.toml"),
        };
        let stable = Path::new("/Volumes/KitharaCI/toolchains/shared-bin/kithara-ci");

        provision
            .as_root_executable(stable, "mac", "install-services")
            .unwrap();

        let argv: Vec<String> = fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            argv,
            [
                "-n",
                "/Volumes/KitharaCI/toolchains/shared-bin/kithara-ci",
                "ci",
                "host",
                "mac",
                "--config",
                "/etc/kithara-ci/mac-host.toml",
                "--pins",
                ".config/ci-pins.toml",
                "install-services",
            ]
        );
        assert_eq!(
            sudoers_rule(
                "kithara-ci",
                "/Volumes/KitharaCI/toolchains/shared-bin/kithara-ci",
                "mac",
                "/etc/kithara-ci/mac-host.toml",
                ".config/ci-pins.toml",
                "install-services",
            ),
            "kithara-ci ALL=(root) NOPASSWD: /Volumes/KitharaCI/toolchains/shared-bin/kithara-ci \
             ci host mac --config /etc/kithara-ci/mac-host.toml --pins .config/ci-pins.toml \
             install-services"
        );
    }
}
