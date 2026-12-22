use std::{io::Write as _, path::Path};

use anyhow::{Context, Result, bail};
use tracing::info;

use super::{container::Container, profile::LinuxHost};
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
    prepare_sysctls(process, host)?;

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

fn prepare_sysctls(process: &Process, host: &LinuxHost) -> Result<()> {
    prepare_bridge_filtering(process)?;
    if host.bounded_writeback {
        prepare_writeback(process)?;
    }
    Ok(())
}

fn prepare_writeback(process: &Process) -> Result<()> {
    // Ratios precede bytes: each interface clears its paired counterpart.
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
        if Container::uses_scope_bind(host, runner) {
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

/// Hand a cache mount to the user the job runs as.
///
/// Docker copies ownership into a fresh named volume only when the image has
/// that directory. Missing mount points start root-owned, blocking non-root
/// jobs from writing caches. Existing volumes worked only by coincidence.
/// This sets ownership intentionally for every cache mount on bootstrap.
fn give_to_the_job(process: &Process, volume: &str, image: &str) -> Result<()> {
    let mount_type = Container::mount_type(volume);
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

    #[test]
    fn bootstrap_sysctls_only_install_writeback_when_enabled() {
        use crate::ci::process::Recording;

        for enabled in [false, true] {
            let mut host = host_fixture();
            host.bounded_writeback = enabled;
            let process = Process::recording(
                Path::new("."),
                Recording::default()
                    .with_reply(&["sysctl", "-n", "net.bridge.bridge-nf-call-iptables"], "1"),
            );
            prepare_sysctls(&process, &host).unwrap();
            let recorded = process.recorded().unwrap();
            let steps: Vec<_> = recorded
                .steps()
                .iter()
                .filter(|step| {
                    step.args
                        .iter()
                        .any(|arg| arg == consts::LINUX_WRITEBACK_PATH)
                })
                .collect();
            assert_eq!(steps.len(), if enabled { 2 } else { 0 });
            if enabled {
                assert_eq!(steps[0].program, "install");
                assert_eq!(&steps[0].args[..3], ["-D", "-m", "0644"]);
                assert_eq!(steps[1].program, "sysctl");
                assert_eq!(steps[1].args, ["--load", consts::LINUX_WRITEBACK_PATH]);
            }
        }
    }

    #[test]
    fn writeback_ratios_precede_byte_limits() {
        let settings: Vec<_> = consts::LINUX_WRITEBACK_SETTINGS.lines().collect();
        assert_eq!(
            settings,
            [
                "vm.dirty_ratio = 0",
                "vm.dirty_background_ratio = 0",
                "vm.dirty_background_bytes = 536870912",
                "vm.dirty_bytes = 2147483648",
                "vm.dirty_expire_centisecs = 3000",
                "vm.dirty_writeback_centisecs = 500",
            ]
        );
        // Model the paired kernel interfaces: ratio writes clear byte limits.
        let mut bytes = [0_u64; 2];
        for line in settings {
            let (key, value) = line.split_once(" = ").unwrap();
            match key {
                "vm.dirty_ratio" => bytes[0] = 0,
                "vm.dirty_background_ratio" => bytes[1] = 0,
                "vm.dirty_bytes" => bytes[0] = value.parse().unwrap(),
                "vm.dirty_background_bytes" => bytes[1] = value.parse().unwrap(),
                _ => {}
            }
        }
        assert_eq!(bytes, [2_147_483_648, 536_870_912]);
    }

    #[test]
    fn ordinary_gitlab_checks_need_no_virtual_machine_or_gpu_packages() {
        let host = super::super::profile::tests::gitlab_fixture();
        assert_eq!(required_packages(&host), vec!["iptables", "kmod", "procps"]);
        let host = host_fixture();
        assert!(required_packages(&host).contains(&"qemu-system-x86"));
        assert!(!required_packages(&host).contains(&"nvidia-container-toolkit"));
    }

    #[test]
    fn bootstrap_persists_bridge_filtering_before_loading_and_verifying_it() {
        use crate::ci::process::Recording;

        let process = Process::recording(
            Path::new("."),
            Recording::default()
                .with_reply(&["sysctl", "-n", "net.bridge.bridge-nf-call-iptables"], "1"),
        );
        prepare_bridge_filtering(&process).unwrap();
        let recorded = process.recorded().unwrap();
        let steps: Vec<_> = recorded
            .steps()
            .iter()
            .filter(|step| !step.program.starts_with('<'))
            .collect();
        for (step, destination) in steps.iter().zip([
            "/etc/modules-load.d/kithara-ci.conf",
            "/etc/sysctl.d/90-kithara-ci-bridge.conf",
        ]) {
            assert_eq!(step.program, "install");
            assert_eq!(&step.args[..3], ["-D", "-m", "0644"]);
            assert_eq!(step.args.last().unwrap(), destination);
        }
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[2].program, "modprobe");
        assert_eq!(steps[2].args, ["br_netfilter"]);
        assert_eq!(steps[3].program, "sysctl");
        assert_eq!(
            steps[3].args,
            ["--load", "/etc/sysctl.d/90-kithara-ci-bridge.conf"]
        );
        assert_eq!(steps[4].program, "sysctl");
        assert_eq!(steps[4].args, ["-n", "net.bridge.bridge-nf-call-iptables"]);
    }

    /// A machine holds the images its units start from, under the tag the
    /// units name; a pin is what the next image build tags. Handing a mount
    /// over through the pin fails on a machine that serves every job.
    #[test]
    fn every_cache_mount_is_handed_over_through_an_image_a_unit_starts_from() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let started: Vec<String> = host
            .runners
            .iter()
            .map(|runner| container::image(runner, pins).expect("the pins carry tags"))
            .collect();
        let mounts = job_mounts(&host, pins).expect("the pins carry tags");
        assert!(!mounts.is_empty(), "the runners mount caches");
        for (volume, image) in &mounts {
            assert!(
                started.contains(image),
                "{volume} goes through {image}, which no unit starts from: {started:?}"
            );
        }
    }

    /// The archives an operator seeds are not a job's to own: bootstrap must
    /// neither create the directory nor hand it to the job user.
    #[test]
    fn bootstrap_hands_no_seeded_action_archives_to_the_job() {
        let host = host_fixture();
        let mounts = job_mounts(&host, &fixture().pins).expect("the pins carry tags");

        assert!(
            Container::mounts(&host, host.runner("kithara-ci-octocat").expect("runner"))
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
