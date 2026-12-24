use std::{io::Write as _, path::Path};

use anyhow::{Context, Result, bail};
use tracing::info;

use super::{container::Container, profile::LinuxHost};
use crate::{
    ci::{config::CiPins, process::Process},
    consts,
};

/// Prepare host caches, network and packages that cannot live in an image.
///
/// Reject writable archive seeds before creating or giving away directories.
/// Keep an existing Docker network in place.
pub(super) fn bootstrap(process: &Process, host: &LinuxHost) -> Result<()> {
    require_linux()?;
    super::archives::require_trusted_seed(host)?;
    require_devices(host)?;
    process.require_tools(&["docker"])?;
    prepare_sysctls(process, host)?;

    std::fs::create_dir_all(&host.cache_root)
        .with_context(|| format!("creating {}", host.cache_root.display()))?;

    let existing = process.capture(
        "docker",
        &["network", "ls", "--format", "{{.Name}}"],
        "list Docker networks",
    )?;
    if !existing.lines().any(|name| name == host.network) {
        process.run(
            "docker",
            &["network", "create", "--subnet", &host.subnet, &host.network],
            "create the runner network",
        )?;
    }

    let pins = CiPins::load(Path::new(consts::PINS_PATH))?;
    for (volume, image) in &job_mounts(host, &pins)? {
        if Path::new(volume).is_absolute() {
            std::fs::create_dir_all(volume)
                .with_context(|| format!("creating runner cache directory {volume}"))?;
        } else {
            process.run(
                "docker",
                &["volume", "create", volume],
                "create a runner cache volume",
            )?;
        }
        give_to_the_job(process, volume, image)?;
    }
    info!(network = host.network, "runner machine prepared");
    Ok(())
}

fn prepare_sysctls(process: &Process, host: &LinuxHost) -> Result<()> {
    prepare_bridge_filtering(process)?;
    if host.bounded_writeback {
        prepare_writeback(process)?;
    }
    Ok(())
}

fn prepare_writeback(process: &Process) -> Result<()> {
    process.require_tools(&["install", "sysctl"])?;
    install_configuration(
        process,
        Path::new(consts::LINUX_WRITEBACK_PATH),
        consts::LINUX_WRITEBACK_SETTINGS,
    )?;
    process.run(
        "sysctl",
        &["--load", consts::LINUX_WRITEBACK_PATH],
        "load bounded CI writeback",
    )
}

fn prepare_bridge_filtering(process: &Process) -> Result<()> {
    process.require_tools(&["install", "modprobe", "sysctl"])?;
    let module = "br_netfilter";
    let sysctl = "/etc/sysctl.d/90-kithara-ci-bridge.conf";
    for (path, contents) in [
        ("/etc/modules-load.d/kithara-ci.conf", format!("{module}\n")),
        (sysctl, format!("{}=1\n", consts::HOST_BRIDGE_IPV4_FILTER)),
    ] {
        install_configuration(process, Path::new(path), &contents)?;
    }
    process.run("modprobe", &[module], "load bridge netfilter")?;
    process.run(
        "sysctl",
        &["--load", sysctl],
        "enable IPv4 bridge filtering",
    )?;
    super::firewall::require_bridge_filtering(process)
}

pub(super) fn install_configuration(process: &Process, path: &Path, contents: &str) -> Result<()> {
    let mut input = tempfile::NamedTempFile::new().context("stage native configuration")?;
    input.write_all(contents.as_bytes())?;
    let mut install = process.command("install");
    install
        .args(["-D", "-m", "0644"])
        .arg(input.path())
        .arg(path);
    process.run_command(&mut install, "install native configuration")
}

pub(super) fn require_devices(host: &LinuxHost) -> Result<()> {
    for runner in &host.runners {
        for device in &runner.devices {
            std::fs::metadata(device).with_context(|| {
                format!(
                    "runner {} requires unavailable device {}",
                    runner.name,
                    device.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Install only missing host packages. Do not upgrade installed packages.
/// A failed dpkg query means the package is missing.
pub(super) fn install_tools(process: &Process, host: &LinuxHost) -> Result<()> {
    require_linux()?;

    if host.runners.iter().any(|runner| {
        runner
            .devices
            .iter()
            .any(|path| path.to_string_lossy().starts_with("/dev/nvidia"))
    }) {
        let state = process.capture(
            "dpkg-query",
            &["-W", "-f=${Status}", "nvidia-container-toolkit"],
            "read declared NVIDIA runtime state",
        )?;
        if !state.starts_with("install ok installed") {
            bail!(
                "declared NVIDIA devices require an operator-prepared runtime; provisioning never restarts Docker"
            );
        }
    }

    let missing: Vec<&str> = required_packages(host)
        .into_iter()
        .filter(|package| {
            process
                .capture(
                    "dpkg-query",
                    &["-W", "-f=${Status}", package],
                    "read a package's state",
                )
                .ok()
                .is_none_or(|status| !status.starts_with("install ok installed"))
        })
        .collect();
    if missing.is_empty() {
        info!("host packages already present");
        return Ok(());
    }
    info!(packages = missing.join(", "), "installing host packages");

    process.run("apt-get", &["update"], "refresh the package index")?;
    let mut install = process.command("apt-get");
    install
        .args(["install", "-y", "--no-install-recommends"])
        .args(&missing);
    process.run_command(&mut install, "install host packages")?;

    Ok(())
}

fn required_packages(host: &LinuxHost) -> Vec<&'static str> {
    let mut packages = consts::HOST_PACKAGES.to_vec();
    if host.windows.is_some() {
        packages.extend(consts::HOST_VM_PACKAGES);
    }
    packages
}

/// Every writable cache directory, named once with a matching runner image.
/// The host holds that image under its unit tag, while a pin names the next
/// build.
fn job_mounts(host: &LinuxHost, pins: &CiPins) -> Result<Vec<(String, String)>> {
    let mut mounts: Vec<(String, String)> = Vec::new();
    for runner in &host.runners {
        let image = super::container::image(runner, pins)?;
        let mut sources: Vec<_> = Container::mounts(host, runner)
            .into_iter()
            .filter(|mount| !mount.read_only)
            .map(|mount| mount.source)
            .collect();
        if Container::uses_scope_bind(runner) {
            sources.extend(
                [
                    Container::kache(host, runner),
                    Container::build_slots(host, runner),
                ]
                .map(|path| path.to_string_lossy().into_owned()),
            );
        }
        for source in sources {
            if !mounts.iter().any(|(named, _)| *named == source) {
                mounts.push((source, image.clone()));
            }
        }
    }
    mounts.sort();
    Ok(mounts)
}

pub(super) fn require_linux() -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!("this command provisions a Linux CI machine and must run on one");
    }
    Ok(())
}

/// Give the cache directory to the image's job user.
/// Run the ownership command as root because job images start unprivileged.
fn give_to_the_job(process: &Process, volume: &str, image: &str) -> Result<()> {
    let mount_type = Container::mount_type(volume);
    let mount = format!("type={mount_type},source={volume},target=/volume");
    let owner = format!("chown {user}:{user} /volume", user = consts::JOB_USER);
    process.run(
        "docker",
        &[
            "run",
            "--rm",
            "--user",
            "0:0",
            "--mount",
            &mount,
            "--entrypoint",
            "sh",
            image,
            "-c",
            &owner,
        ],
        "give a cache volume to the job user",
    )
}
