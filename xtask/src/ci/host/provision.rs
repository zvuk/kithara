use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::ci::process::{Process, path_text};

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
    /// The provisioning job runs as the unprivileged runner user. Steps that
    /// touch root-owned binaries or service files cannot run in-process.
    /// `sudo -n` never prompts; missing grants fail with the required sudoers
    /// rule instead of hanging.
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
    fn sudoers_rule_grants_no_wildcard_access() {
        let rule = sudoers_rule("runner", "/bin/tool", "mac", "/config", "/pins", "install");
        assert!(!rule.contains(['*', '?', '[']));
        let (_, command) = rule.split_once("NOPASSWD: ").unwrap();
        assert!(command.starts_with("/bin/tool "));
        assert!(command.ends_with(" install"));
        assert!(!command.contains([',', '\n']));
    }
}
