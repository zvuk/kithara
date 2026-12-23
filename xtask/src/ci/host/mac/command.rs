use std::{collections::BTreeMap, ffi::OsString, path::PathBuf, thread, time::Duration};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use tracing::{error, info};

use super::{
    runners::RunnerManager,
    services::ServiceInstaller,
    storage::HostStorage,
    system::SystemSetup,
    toolchain::ToolchainInstaller,
    windows::{Boot, WindowsHost},
};
use crate::{
    ci::{config::CiConfig, host::provision::Provision, process::Process},
    consts,
};

#[derive(Debug, Args)]
pub(crate) struct MacArgs {
    /// Machine profile of this CI host, provisioned outside the repository.
    #[arg(long, env = "KITHARA_CI_HOST_CONFIG")]
    config: PathBuf,
    /// Reviewed build pins tracked in the repository.
    #[arg(long, env = "KITHARA_CI_PINS", default_value = consts::PINS_PATH)]
    pins: PathBuf,
    #[command(subcommand)]
    command: MacCommand,
}

#[derive(Debug, Subcommand)]
enum MacCommand {
    /// Hold a consumer handoff until its lane enters the build or the job expires.
    #[command(hide = true)]
    HoldConsumer,
    /// Create and validate the bounded APFS volume and dedicated CI account.
    Bootstrap,
    /// Configure Xcode and install the root-owned CI service binary.
    Finish,
    /// Install host packages through the existing Homebrew installation.
    InstallHostTools,
    /// Install pinned Rust and Android tools for the CI account.
    InstallUserTools,
    /// Install pinned native `RustFS` and stage its launch agent without starting it.
    InstallCache,
    /// Install the current Rust executable and launchd service definitions.
    InstallServices,
    /// Replace the CI executable control jobs and periodic agents run with
    /// this one.
    ReplaceBinary,
    /// Validate credentials and activate the repository bridge daemon.
    ActivateBridge,
    /// Configure `GitLab` runners from local token files.
    ConfigureRunners,
    /// Load or reload the CI user's launchd services.
    Activate,
    /// Prepare a throwaway macOS guest before `GitLab` Runner starts.
    GuestPrepare,
    /// Boot the Android emulator and check it reaches a ready state.
    SmokeAndroid,
    /// Serve `GitLab` jobs from throwaway macOS VMs.
    RunMacosRunner,
    /// Start the Windows guest that serves the Windows lane.
    RunWindowsGuest {
        /// Boot the Microsoft media with the answer file instead of the
        /// installed disk.
        #[arg(long)]
        install: bool,
    },
    /// Reject a job before it can fill or damage the CI volume.
    Preflight,
    /// Remove expired job state and bounded cache entries.
    Cleanup,
    /// Emit host storage and runner health as JSON.
    Health,
}

fn host_vars(config: &CiConfig) -> Result<BTreeMap<OsString, OsString>> {
    let mut vars = BTreeMap::new();
    if let Some(tart_home) = config.host.tart_home()? {
        vars.insert(
            OsString::from("TART_HOME"),
            tart_home.as_os_str().to_os_string(),
        );
    }
    Ok(vars)
}

/// Bring this machine up to what the current commit describes.
///
/// Every step is owned by this host and is idempotent. Runner config is
/// rewritten from the profile and agents load installed definitions. Control
/// registration runs first, so an invalid token stops changes early.
pub(in crate::ci::host) fn provision(provision: &Provision<'_>) -> Result<()> {
    let config = CiConfig::load(provision.config, provision.pins)?;
    config.validate_macos_layout()?;
    let process = Process::new(&std::env::current_dir()?, host_vars(&config)?);
    provision_with(provision, &config, &process)
}

fn provision_with(provision: &Provision<'_>, config: &CiConfig, process: &Process) -> Result<()> {
    let runners = RunnerManager::new(config, process);
    let services = ServiceInstaller::new(config, process);
    let toolchain = ToolchainInstaller::new(config, process);
    runners.enrol_runners()?;
    services.replace_binary()?;
    toolchain.install_rust()?;
    toolchain.verify_rust(None)?;
    provision.as_root_executable(&services.replaceable_binary(), "mac", "install-services")?;
    let changed_runners = runners.configure()?;
    runners.activate_provisioned(&changed_runners)?;
    info!(platform = "mac", "host provisioned from this commit");
    Ok(())
}

fn replace_binary_with(
    provision: &Provision<'_>,
    config: &CiConfig,
    process: &Process,
) -> Result<()> {
    ToolchainInstaller::new(config, process)
        .verify_rust(None)
        .context(
            "run `host:provision` (`KITHARA_PROVISION=1`) to install the pinned Rust toolchain \
             before replacing the CI binary and pins",
        )?;
    ServiceInstaller::new(config, process).replace_binary_with_rollback(|binary| {
        provision.as_root_executable(binary, "mac", "install-services")
    })
}

pub(crate) fn run(args: &MacArgs) -> Result<()> {
    let config = CiConfig::load(&args.config, &args.pins)?;
    config.validate_macos_layout()?;
    let root = std::env::current_dir()?;
    let process = Process::new(&root, host_vars(&config)?);
    execute(args, &config, &process)
}

fn execute(args: &MacArgs, config: &CiConfig, process: &Process) -> Result<()> {
    match &args.command {
        MacCommand::HoldConsumer => super::consumer::serve(config, process),
        MacCommand::Bootstrap => SystemSetup::new(config, process).bootstrap(),
        MacCommand::Finish => {
            SystemSetup::new(config, process).finish()?;
            ServiceInstaller::new(config, process).install(&args.config, &args.pins)
        }
        MacCommand::InstallHostTools => {
            ToolchainInstaller::new(config, process).install_host_tools()
        }
        MacCommand::InstallUserTools => {
            ToolchainInstaller::new(config, process).install_user_tools()
        }
        MacCommand::InstallCache => {
            let directory = ToolchainInstaller::new(config, process).install_cache()?;
            ServiceInstaller::new(config, process).install_cache(&directory)
        }
        MacCommand::InstallServices => {
            ServiceInstaller::new(config, process).install(&args.config, &args.pins)
        }
        MacCommand::ReplaceBinary => replace_binary_with(
            &Provision {
                process,
                config: &args.config,
                pins: &args.pins,
            },
            config,
            process,
        ),
        MacCommand::ActivateBridge => ServiceInstaller::new(config, process).activate_bridge(),
        MacCommand::ConfigureRunners => RunnerManager::new(config, process).configure().map(|_| ()),
        MacCommand::Activate => RunnerManager::new(config, process).activate(),
        MacCommand::GuestPrepare => RunnerManager::new(config, process).prepare_guest(),
        MacCommand::SmokeAndroid => RunnerManager::new(config, process).smoke_android(),
        MacCommand::RunMacosRunner => RunnerManager::new(config, process).run_macos_runner(),
        MacCommand::RunWindowsGuest { install } => {
            WindowsHost::new(config, process)?.start(if *install {
                Boot::Install
            } else {
                Boot::Installed
            })
        }
        MacCommand::Preflight | MacCommand::Cleanup => {
            let deadline = config.host.cleanup_deadline();
            end_the_process_after(deadline, move || {
                error!(
                    deadline_seconds = deadline.as_secs(),
                    "cleanup pass outlived its deadline; ending it so the next one can start"
                );
                std::process::exit(1);
            });
            let storage = HostStorage::new(config, process)?;
            if matches!(args.command, MacCommand::Preflight) {
                let mut holder = std::process::Command::new(std::env::current_exe()?);
                holder
                    .args(["ci", "host", "mac", "--config"])
                    .arg(&args.config)
                    .arg("--pins")
                    .arg(&args.pins)
                    .arg("hold-consumer");
                let owner = super::consumer::protect(config, process, &mut holder)?;
                storage.preflight()?;
                if let Some(owner) = owner {
                    owner.detach();
                }
                Ok(())
            } else {
                storage.cleanup()
            }
        }
        MacCommand::Health => HostStorage::new(config, process)?.health(),
    }
}

/// Ends the process once the pass outlives `limit`, from a thread the pass
/// cannot block.
///
/// The cleanup agent once hung for over a day inside `opendir` on a stalled
/// volume. `launchd` skips `StartInterval` while one instance runs, so cleanup
/// stopped silently. A check between steps could not end a stuck thread.
fn end_the_process_after(limit: Duration, expire: impl FnOnce() + Send + 'static) {
    thread::spawn(move || {
        thread::sleep(limit);
        expire();
    });
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::*;

    /// The cleanup agent hung for over a day inside `opendir` on a stalled
    /// volume. A between-steps check cannot stop a stuck thread, so the
    /// deadline must fire independently.
    #[test]
    fn the_deadline_fires_while_the_pass_is_parked() {
        let (expired, waiting) = mpsc::channel();

        end_the_process_after(Duration::from_millis(10), move || {
            let _ = expired.send(());
        });

        waiting
            .recv_timeout(Duration::from_secs(10))
            .expect("the deadline never fired");
    }
}
