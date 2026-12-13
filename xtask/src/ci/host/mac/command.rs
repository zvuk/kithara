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
    /// Boot the Android emulator and verify it reaches a ready state.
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
/// Every step is one this host already owns and every one of them is
/// idempotent: runner configuration is rewritten from the same profile and
/// agents are loaded from the installed definitions. The control registration
/// is issued first, so a token that may not issue it stops the pass before
/// anything on the host has changed.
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
/// The cleanup agent on this host hung for over a day inside `opendir` on a
/// volume that had stopped answering, having done no work. `launchd` starts no
/// second instance while the first is alive, so `StartInterval` stopped meaning
/// anything and cleanup was simply gone with nothing saying so. A check between
/// steps could not have ended it: the thread never reached the next step.
fn end_the_process_after(limit: Duration, expire: impl FnOnce() + Send + 'static) {
    thread::spawn(move || {
        thread::sleep(limit);
        expire();
    });
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use clap::Parser;

    use super::*;
    use crate::Cli;

    /// The pass this replaces a between-steps check for: the cleanup agent on
    /// this host hung for over a day inside `opendir` on a volume that had
    /// stopped answering. A thread that never reaches its next step cannot be
    /// ended by a check placed between steps, so the deadline has to fire from
    /// somewhere the pass does not touch.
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

    fn parse(command: &[&str]) -> Result<Cli, clap::Error> {
        let mut argv = vec![
            "xtask",
            "ci",
            "host",
            "mac",
            "--config",
            "/etc/kithara-ci/mac-host.toml",
        ];
        argv.extend_from_slice(command);
        Cli::try_parse_from(argv)
    }

    #[test]
    fn host_maintenance_commands_are_typed() {
        for command in [
            ["bootstrap"].as_slice(),
            ["finish"].as_slice(),
            ["install-host-tools"].as_slice(),
            ["install-user-tools"].as_slice(),
            ["install-cache"].as_slice(),
            ["install-services"].as_slice(),
            ["activate-bridge"].as_slice(),
            ["configure-runners"].as_slice(),
            ["activate"].as_slice(),
            ["guest-prepare"].as_slice(),
            ["smoke-android"].as_slice(),
            ["run-macos-runner"].as_slice(),
            ["preflight"].as_slice(),
            ["cleanup"].as_slice(),
            ["health"].as_slice(),
        ] {
            assert!(parse(command).is_ok(), "{command:?} must parse");
        }
        assert!(parse(&["rm"]).is_err());
    }

    #[cfg(target_os = "macos")]
    fn fake_gitlab_verify_server() -> reqwest::Url {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind fake GitLab server");
        let url = reqwest::Url::parse(&format!("http://{}", server.server_addr())).unwrap();
        thread::spawn(move || {
            let mut verified = 0;
            for mut request in server.incoming_requests().take(6) {
                let mut body = Vec::new();
                request.as_reader().read_to_end(&mut body).unwrap();
                let answer = match (request.method().as_str(), request.url()) {
                    ("POST", "/api/v4/runners/verify") => {
                        verified += 1;
                        serde_json::json!({"id": verified})
                    }
                    ("GET", "/api/v4/runners/1") => serde_json::json!({
                        "tag_list": [consts::MAC_CONTROL_TAG], "run_untagged": false,
                        "runner_type": "project_type", "projects": [{"id": 42}], "paused": false
                    }),
                    ("GET", "/api/v4/runners/2") => serde_json::json!({
                        "tag_list": [consts::MAC_DEVICE_TAG], "run_untagged": false,
                        "runner_type": "project_type", "projects": [{"id": 42}], "paused": false
                    }),
                    ("GET", "/api/v4/runners/3") => serde_json::json!({
                        "tag_list": [consts::MAC_MEASURE_TAG], "run_untagged": false,
                        "runner_type": "project_type", "projects": [{"id": 42}], "paused": true
                    }),
                    other => panic!("unexpected GitLab request: {other:?}"),
                };
                request
                    .respond(tiny_http::Response::from_string(answer.to_string()))
                    .unwrap();
            }
        });
        url
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn provision_installs_pinned_rust_toolchain_before_installing_services() {
        use std::{fs, os::unix::fs::PermissionsExt};

        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.gitlab_url = fake_gitlab_verify_server();
        config.host.host_root = directory.path().join("host");
        config.host.build_root = Some(directory.path().join("build"));
        config.host.brew_root = directory.path().join("brew");
        let rustup_source = config.host.brew_root.join("opt/rustup/libexec/bin/rustup");
        fs::create_dir_all(rustup_source.parent().unwrap()).unwrap();
        fs::write(&rustup_source, b"#!/bin/sh\n").unwrap();

        let token_dir = config
            .host
            .host_root
            .join("home")
            .join(&config.host.ci_user)
            .join(".config/kithara-ci");
        fs::create_dir_all(&token_dir).unwrap();
        for name in [
            "runner-macos-control.token",
            "runner-apple-device.token",
            "runner-macos-measured.token",
            "runner-macos-1.token",
            "runner-macos-2.token",
            "runner-android.token",
            "runner-release.token",
        ] {
            let path = token_dir.join(name);
            fs::write(&path, "glrt-token\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let stable = config.pins.stable_toolchain.as_str();
        let stable_triple = format!("{stable}-aarch64-apple-darwin");
        let nightly_triple = format!("{}-aarch64-apple-darwin", config.pins.nightly_toolchain);
        let components = consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let targets = super::super::toolchain::stable_targets().join("\n");
        let recording = Recording::default()
            .with_env("CI_PROJECT_ID", "42")
            .with_env("GITLAB_TOKEN", "glpat-fixture")
            .with_reply(&["/usr/bin/id", "-un"], &config.host.ci_user)
            .with_reply(&["/usr/bin/id", "-u"], &config.host.ci_uid.to_string())
            .with_reply(&["id", "-u"], &config.host.ci_uid.to_string())
            .with_reply(&["/bin/launchctl", "print"], "state = running")
            .with_reply(
                &["rustup", "default"],
                &format!("{stable_triple} (default)\n"),
            )
            .with_reply(
                &["rustup", "toolchain", "list"],
                &format!("{stable_triple} (default)\n{nightly_triple}\n"),
            )
            .with_reply(&["rustup", "component", "list"], &components)
            .with_reply(&["rustup", "target", "list"], &targets);
        let process = Process::recording(directory.path(), recording);
        let config_path = directory.path().join("mac-host.toml");
        let pins_path = directory.path().join("pins.toml");
        let provision = Provision {
            process: &process,
            config: &config_path,
            pins: &pins_path,
        };

        // Stop cleanly inside `runners.configure()` after `install-services` so
        // the test never invokes host `launchctl` while verifying provisioning order.
        let error = provision_with(&provision, &config, &process)
            .expect_err("provision should stop inside runners.configure without brew xcodegen");
        let message = format!("{error:#}");
        assert!(
            message.contains("xcodegen"),
            "unexpected failure before runners.configure: {message}"
        );

        let recorded = process.recorded().unwrap();
        let steps = recorded.steps();
        let install_default = steps
            .iter()
            .position(|step| step.args == ["default", stable])
            .expect("provision must set rustup default to pinned stable_toolchain");
        let install_android_target = steps
            .iter()
            .position(|step| {
                step.args
                    == [
                        "target",
                        "add",
                        "aarch64-linux-android",
                        "--toolchain",
                        stable,
                    ]
            })
            .expect("provision must install Android target on pinned stable_toolchain");
        let verify_targets = steps
            .iter()
            .position(|step| {
                step.program == "rustup"
                    && step.args
                        == [
                            "target",
                            "list",
                            "--installed",
                            "--toolchain",
                            &stable_triple,
                        ]
            })
            .expect("provision must verify installed targets using the preflight check");
        let install_services = steps
            .iter()
            .position(|step| {
                step.program == "sudo" && step.args.iter().any(|arg| arg == "install-services")
            })
            .expect("provision must run install-services as root");
        assert!(
            install_default < verify_targets
                && install_android_target < verify_targets
                && verify_targets < install_services,
            "provision must install the pinned toolchain, verify it, and only then publish pins"
        );
    }

    /// Proves the full contract of the `KITHARA_PIPELINE_KIND=provision` waiver:
    /// a drifted host (missing a pinned target) is admitted through preflight
    /// when `KITHARA_PIPELINE_KIND=provision`, runs `install_rust`, and still
    /// fails `verify_rust` before `install-services` if the pin did not land.
    #[cfg(target_os = "macos")]
    #[test]
    fn provision_waives_preflight_on_drift_but_fails_if_pin_still_missing_after_install() {
        use std::{fs, os::unix::fs::PermissionsExt};

        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.gitlab_url = fake_gitlab_verify_server();
        config.host.host_root = directory.path().join("host");
        config.host.build_root = Some(directory.path().join("build"));
        config.host.brew_root = directory.path().join("brew");
        for name in ["cache", "logs", "toolchains", "vm", "workspaces"] {
            fs::create_dir_all(config.host.host_root.join(name)).unwrap();
        }
        fs::create_dir_all(config.host.build_root().join("workspaces")).unwrap();
        let rustup_source = config.host.brew_root.join("opt/rustup/libexec/bin/rustup");
        fs::create_dir_all(rustup_source.parent().unwrap()).unwrap();
        fs::write(&rustup_source, b"#!/bin/sh\n").unwrap();

        let token_dir = config
            .host
            .host_root
            .join("home")
            .join(&config.host.ci_user)
            .join(".config/kithara-ci");
        fs::create_dir_all(&token_dir).unwrap();
        let control_token = token_dir.join("runner-macos-control.token");
        fs::write(&control_token, "glrt-token\n").unwrap();
        fs::set_permissions(&control_token, fs::Permissions::from_mode(0o600)).unwrap();
        let device_token = token_dir.join("runner-apple-device.token");
        fs::write(&device_token, "glrt-token\n").unwrap();
        fs::set_permissions(&device_token, fs::Permissions::from_mode(0o600)).unwrap();
        let measured_token = token_dir.join("runner-macos-measured.token");
        fs::write(&measured_token, "glrt-token\n").unwrap();
        fs::set_permissions(&measured_token, fs::Permissions::from_mode(0o600)).unwrap();

        let stable = config.pins.stable_toolchain.as_str();
        let stable_triple = format!("{stable}-aarch64-apple-darwin");
        let nightly_triple = format!("{}-aarch64-apple-darwin", config.pins.nightly_toolchain);
        let components = consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let targets_missing_android = super::super::toolchain::stable_targets()
            .into_iter()
            .filter(|target| *target != "aarch64-linux-android")
            .collect::<Vec<_>>()
            .join("\n");

        let drifted_recording = || {
            Recording::default()
                .with_env("CI_PROJECT_ID", "42")
                .with_env("GITLAB_TOKEN", "glpat-fixture")
                .with_env("RUSTUP_TOOLCHAIN", "")
                .with_env("KITHARA_PIPELINE_KIND", "provision")
                .with_reply(&["/usr/bin/id", "-un"], &config.host.ci_user)
                .with_reply(&["/usr/bin/id", "-u"], &config.host.ci_uid.to_string())
                .with_reply(&["id", "-u"], &config.host.ci_uid.to_string())
                .with_reply(
                    &["rustup", "default"],
                    &format!("{stable_triple} (default)\n"),
                )
                .with_reply(
                    &["rustup", "toolchain", "list"],
                    &format!("{stable_triple} (default)\n{nightly_triple}\n"),
                )
                .with_reply(&["rustup", "component", "list"], &components)
                .with_reply(&["rustup", "target", "list"], &targets_missing_android)
        };

        // 1. Preflight admits the drifted host when KITHARA_PIPELINE_KIND=provision.
        let preflight_process = Process::recording(directory.path(), drifted_recording());
        let storage = HostStorage::new(&config, &preflight_process).unwrap();
        storage
            .preflight()
            .expect("provision run must pass preflight even while a pinned target is missing");

        // 2. Provision installs the toolchain, then verify_rust fails the run
        // before install-services when the missing target is still not installed.
        let provision_process = Process::recording(directory.path(), drifted_recording());
        let config_path = directory.path().join("mac-host.toml");
        let pins_path = directory.path().join("pins.toml");
        let provision = Provision {
            process: &provision_process,
            config: &config_path,
            pins: &pins_path,
        };
        let error = provision_with(&provision, &config, &provision_process).expect_err(
            "provision must fail if verify_rust still sees a missing pin after install",
        );

        let message = format!("{error:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(message.contains("aarch64-linux-android"), "{message}");

        let recorded = provision_process.recorded().unwrap();
        let steps = recorded.steps();
        assert!(
            steps.iter().any(|step| {
                step.args
                    == [
                        "target",
                        "add",
                        "aarch64-linux-android",
                        "--toolchain",
                        stable,
                    ]
            }),
            "provision must have attempted to install the missing target before failing verify_rust"
        );
        assert!(
            !steps.iter().any(|step| {
                step.program == "sudo" && step.args.iter().any(|arg| arg == "install-services")
            }),
            "provision must not publish pins via install-services when verify_rust fails"
        );
    }

    #[test]
    fn guest_commands_reject_native_only_profile_through_command_run() {
        let root = crate::testing::workspace::root();
        let config = root.join("xtask/tests/fixtures/ci-mac-host.toml");
        let pins = root.join(".config/ci-pins.toml");
        for command in [MacCommand::GuestPrepare, MacCommand::RunMacosRunner] {
            let args = MacArgs {
                config: config.clone(),
                pins: pins.clone(),
                command,
            };
            let error = run(&args).expect_err("native-only profile must refuse guest commands");
            let message = format!("{error:#}");
            assert!(message.contains("[macos_guest]"), "{message}");
        }
    }

    #[cfg(target_os = "macos")]
    fn matching_rustup_recording(config: &CiConfig) -> crate::ci::process::Recording {
        let stable = config.pins.stable_toolchain.as_str();
        let stable_triple = format!("{stable}-aarch64-apple-darwin");
        let nightly_triple = format!("{}-aarch64-apple-darwin", config.pins.nightly_toolchain);
        let components = consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let targets = super::super::toolchain::stable_targets().join("\n");
        crate::ci::process::Recording::default()
            .with_env("RUSTUP_TOOLCHAIN", "")
            .with_reply(&["id", "-u"], &config.host.ci_uid.to_string())
            .with_reply(
                &["rustup", "default"],
                &format!("{stable_triple} (default)\n"),
            )
            .with_reply(
                &["rustup", "toolchain", "list"],
                &format!("{stable_triple} (default)\n{nightly_triple}\n"),
            )
            .with_reply(&["rustup", "component", "list"], &components)
            .with_reply(&["rustup", "target", "list"], &targets)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_binary_reads_repo_pins_over_stale_env_and_publishes_matched_pair() {
        use std::fs;

        let root = crate::testing::workspace::root();
        let directory = tempfile::tempdir().unwrap();
        let repo_pins = root.join(".config/ci-pins.toml");
        let stale_pins = directory.path().join("installed-pins.toml");
        let stale_text: String = fs::read_to_string(&repo_pins)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with("stable_toolchain ="))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&stale_pins, stale_text).unwrap();

        let config_path = root.join("xtask/tests/fixtures/ci-mac-host.toml");
        assert!(
            CiConfig::load(&config_path, &stale_pins).is_err(),
            "stale installed pins missing a newer required key must fail to parse"
        );
        let mut config = CiConfig::load(&config_path, &repo_pins)
            .expect("repository pins matching the new schema must load");
        config.host.host_root = directory.path().join("host");
        config.host.build_root = Some(directory.path().join("build"));

        let process = Process::recording(directory.path(), matching_rustup_recording(&config));
        let args = MacArgs {
            config: PathBuf::from(consts::MAC_CONFIG_PATH),
            pins: PathBuf::from(consts::PINS_PATH),
            command: MacCommand::ReplaceBinary,
        };
        execute(&args, &config, &process).expect("replace-binary must succeed with repo pins");

        let shared_binary = config
            .host
            .host_root
            .join("toolchains/shared-bin/kithara-ci");
        assert!(
            shared_binary.is_file(),
            "replace-binary must update shared-bin/kithara-ci"
        );
        assert!(
            fs::read_dir(shared_binary.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| !entry.file_name().to_string_lossy().contains(".previous")),
            "backup executable must be cleaned up after install-services succeeds"
        );
        let recorded = process.recorded().unwrap();
        let install_step = recorded
            .steps()
            .iter()
            .find(|step| step.program == "sudo")
            .expect(
                "replace-binary must publish matched binary and pins via root install-services",
            );
        assert_eq!(
            install_step.args,
            [
                "-n",
                shared_binary.to_str().unwrap(),
                "ci",
                "host",
                "mac",
                "--config",
                consts::MAC_CONFIG_PATH,
                "--pins",
                consts::PINS_PATH,
                "install-services",
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_binary_refuses_drifted_toolchain_before_writing_anything() {
        use std::fs;

        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().join("host");
        config.host.build_root = Some(directory.path().join("build"));

        let shared_binary = config
            .host
            .host_root
            .join("toolchains/shared-bin/kithara-ci");
        fs::create_dir_all(shared_binary.parent().unwrap()).unwrap();
        fs::write(&shared_binary, b"previous-binary").unwrap();

        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_env("RUSTUP_TOOLCHAIN", "")
                .with_reply(&["id", "-u"], &config.host.ci_uid.to_string())
                .with_reply(
                    &["rustup", "default"],
                    "1.0.0-aarch64-apple-darwin (default)\n",
                )
                .with_reply(
                    &["rustup", "toolchain", "list"],
                    "1.0.0-aarch64-apple-darwin (default)\n",
                ),
        );
        let args = MacArgs {
            config: PathBuf::from(consts::MAC_CONFIG_PATH),
            pins: PathBuf::from(consts::PINS_PATH),
            command: MacCommand::ReplaceBinary,
        };
        let error = execute(&args, &config, &process)
            .expect_err("replace-binary must refuse when host toolchain does not match repo pins");
        let message = format!("{error:#}");
        assert!(message.contains("host:provision"), "{message}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(
            fs::read(&shared_binary).unwrap() == b"previous-binary",
            "existing shared binary must remain untouched on precondition failure"
        );
        assert!(
            !process
                .recorded()
                .unwrap()
                .steps()
                .iter()
                .any(|step| step.program == "sudo"),
            "install-services must not run when verify_rust fails"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_binary_rolls_back_shared_binary_when_install_services_fails() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().join("host");
        config.host.build_root = Some(directory.path().join("build"));
        config.host.brew_root = directory.path().join("brew");

        let shared_binary = config
            .host
            .host_root
            .join("toolchains/shared-bin/kithara-ci");
        fs::create_dir_all(shared_binary.parent().unwrap()).unwrap();
        fs::write(&shared_binary, b"previous-binary").unwrap();

        let stable_triple = format!("{}-aarch64-apple-darwin", config.pins.stable_toolchain);
        let nightly_triple = format!("{}-aarch64-apple-darwin", config.pins.nightly_toolchain);
        let components = consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let targets = super::super::toolchain::stable_targets().join("\n");

        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let write_script = |name: &str, body: &str| {
            let path = bin.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_script("id", &format!("#!/bin/sh\necho {}\n", config.host.ci_uid));
        write_script("sudo", "#!/bin/sh\nexit 1\n");
        write_script(
            "rustup",
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n\
                 default) printf '%s (default)\\n' '{stable_triple}' ;;\n\
                 toolchain) printf '%s (default)\\n%s\\n' '{stable_triple}' '{nightly_triple}' ;;\n\
                 component) printf '%s\\n' '{components}' ;;\n\
                 target) printf '%s\\n' '{targets}' ;;\n\
                 esac\n"
            ),
        );

        let process = Process::new(
            directory.path(),
            BTreeMap::from([
                (OsString::from("PATH"), bin.as_os_str().to_os_string()),
                (OsString::from("RUSTUP_TOOLCHAIN"), OsString::new()),
            ]),
        );
        let args = MacArgs {
            config: PathBuf::from(consts::MAC_CONFIG_PATH),
            pins: PathBuf::from(consts::PINS_PATH),
            command: MacCommand::ReplaceBinary,
        };
        assert!(
            execute(&args, &config, &process).is_err(),
            "replace-binary must fail when install-services fails"
        );
        assert!(
            fs::read(&shared_binary).unwrap() == b"previous-binary",
            "shared-bin/kithara-ci must be restored to the previous binary on install-services failure"
        );
        assert!(
            fs::read_dir(shared_binary.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| !entry.file_name().to_string_lossy().contains(".previous")),
            "backup file must not remain after rollback"
        );
    }
}
