use std::{io::Write as _, path::Path};

use anyhow::{Context, Result, bail};
use tracing::info;

use super::profile::LinuxHost;
use crate::{
    ci::{config::CiPins, process::Process},
    consts,
};

/// Prepare the machine a runner will live on: its caches, its network, and the
/// packages that cannot live in an image.
pub(super) fn bootstrap(process: &Process, host: &LinuxHost) -> Result<()> {
    require_linux()?;
    // Before the first directory is created or handed over: a seed a job could
    // write is refused rather than repaired.
    super::archives::require_trusted_seed(host)?;
    require_devices(host)?;
    process.require_tools(&["docker"])?;
    prepare_bridge_filtering(process)?;

    std::fs::create_dir_all(&host.cache_root)
        .with_context(|| format!("creating {}", host.cache_root.display()))?;

    // Docker refuses to create a network that exists, and refusing to continue
    // over that would make every later run of this command fail.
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

/// Install only packages required by the declared host resources.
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

    // Only what is missing. Naming a package that is already installed invites
    // apt to upgrade it, and upgrading the GPU stack underneath a machine that
    // is serving other work is not this command's business.
    let missing: Vec<&str> = required_packages(host)
        .into_iter()
        .filter(|package| {
            // A package dpkg cannot describe at all is missing just as surely
            // as one it describes as not installed.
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

/// Every cache mount the runners use, named once with a matching runner image.
/// The host holds that image under its unit tag, while a pin names the next
/// build.
fn job_mounts(host: &LinuxHost, pins: &CiPins) -> Result<Vec<(String, String)>> {
    let mut mounts: Vec<(String, String)> = Vec::new();
    for runner in &host.runners {
        let image = super::container::image(runner, pins)?;
        for mount in super::container::Container::mounts(host, runner) {
            // Content an operator seeds is not a job's to own: bootstrap
            // creates nothing there and hands nothing to the job user.
            if mount.read_only {
                continue;
            }
            if !mounts.iter().any(|(named, _)| *named == mount.source) {
                mounts.push((mount.source, image.clone()));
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

/// Hand a cache mount to the user the job runs as.
///
/// Docker copies ownership into a fresh named volume only when the image has
/// that directory. Missing mount points start root-owned, blocking non-root
/// jobs from writing caches. Existing volumes worked only by coincidence.
/// This sets ownership intentionally for every cache mount on bootstrap.
fn give_to_the_job(process: &Process, volume: &str, image: &str) -> Result<()> {
    let mount_type = super::container::Container::mount_type(volume);
    let mount = format!("type={mount_type},source={volume},target=/volume");
    let owner = format!("chown {user}:{user} /volume", user = consts::JOB_USER);
    process.run(
        "docker",
        &[
            "run",
            "--rm",
            // As root, because the point is to give the directory away, and the
            // image starts as the user being given it.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::{
        config::fixture,
        host::linux::{container, profile::tests::host_fixture},
    };

    /// The archives an operator seeds are not a job's to own: bootstrap must
    /// neither create the directory nor hand it to the job user.
    #[test]
    fn bootstrap_hands_no_seeded_action_archives_to_the_job() {
        let host = host_fixture();
        let mounts = job_mounts(&host, &fixture().pins).expect("the pins carry tags");

        assert!(
            container::Container::mounts(&host, host.runner("kithara-ci-octocat").expect("runner"))
                .iter()
                .any(|mount| mount.source == consts::ACTION_ARCHIVE_ROOT),
            "the runner mounts the archives"
        );
        assert!(
            mounts
                .iter()
                .all(|(volume, _)| volume != consts::ACTION_ARCHIVE_ROOT),
            "{mounts:?}"
        );
    }
}
