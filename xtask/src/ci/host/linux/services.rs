use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use tracing::info;

use super::{
    container::{Container, container},
    cpu,
    deployment::{self, Deployment},
    gitlab,
    profile::{LinuxHost, LinuxRunner, RunnerFlavor, RunnerTarget},
};
use crate::{
    ci::{cache::client_environment, config::CiPins, image::floating_tag, process::Process},
    consts,
};

/// Write one service per runner and hand them to systemd.
///
/// Each service configures its runner right before start, minting fresh
/// credentials after downtime. Hosts running the Windows guest also get the
/// timer that rebuilds it from `root`.
pub(super) fn install(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
    executable: &str,
    root: &Path,
) -> Result<()> {
    super::system::require_linux()?;
    // Before a unit, a slice or a staged binary is written.
    super::archives::require_trusted_seed(host)?;
    super::system::require_devices(host)?;
    let image_ids = require_pinned_images(process, host, pins)?;
    let cores = std::thread::available_parallelism()
        .context("reading this machine's core count")?
        .get();
    let cpusets = cpu::assignments(host, cores)?;
    let deployment = deployment::stage(host, pins, Path::new(executable))?;
    let mut keep = installed_images(host, pins)?;
    keep.extend(prepare_fleet(process, host, pins, &cpusets)?);

    for (runner, cpuset) in host.runners.iter().zip(&cpusets) {
        if !matches!(runner.target, RunnerTarget::Github { .. }) {
            continue;
        }
        client_environment(&runner.sccache_s3_env_file).with_context(|| {
            format!(
                "validating S3 cache environment for Linux runner {}",
                runner.name
            )
        })?;
        let path = PathBuf::from(consts::SERVICE_SYSTEMD_ROOT).join(runner.service());
        std::fs::write(&path, unit(host, runner, cpuset, pins, &deployment)?)
            .with_context(|| format!("writing {}", path.display()))?;
        info!(
            service = runner.service(),
            cpuset, "runner service installed"
        );
    }
    install_cleanup_timer(host, &keep, &deployment)?;
    install_health_timer(&deployment)?;
    if host.windows.is_some() {
        install_renewal_timer(root, &deployment)?;
    }
    process.run("systemctl", &["daemon-reload"], "reload systemd")?;
    activate_github_runners(process, host, pins, &image_ids)?;
    if let Some(manager) = &host.gitlab {
        process.run(
            "systemctl",
            &["enable", "--now", &manager.service],
            "enable native GitLab manager",
        )?;
    }
    process.run(
        "systemctl",
        &["enable", "--now", consts::SERVICE_CLEANUP_TIMER],
        "enable the cleanup timer",
    )?;
    process.run(
        "systemctl",
        &["enable", "--now", consts::SERVICE_HEALTH_TIMER],
        "enable the health timer",
    )?;
    if host.windows.is_some() {
        process.run(
            "systemctl",
            &["enable", "--now", consts::SERVICE_RENEWAL_TIMER],
            "enable the Windows renewal timer",
        )?;
    }
    Ok(())
}

/// Install the shared fleet budget before native admission can reload systemd.
pub(super) fn prepare_fleet(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
    cpusets: &[String],
) -> Result<Vec<String>> {
    install_slice(process)?;
    if host.gitlab.is_some() {
        super::firewall::apply(process, host)?;
        gitlab::install(process, host, pins, cpusets)
    } else {
        Ok(Vec::new())
    }
}

fn activate_github_runners(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
    image_ids: &BTreeMap<String, String>,
) -> Result<()> {
    for runner in &host.runners {
        if !matches!(runner.target, RunnerTarget::Github { .. }) {
            continue;
        }
        process.run(
            "systemctl",
            &["enable", "--now", &runner.service()],
            "enable runner service",
        )?;
        let tag = super::container::image(runner, pins)?;
        if let Some(expected_image) = image_ids.get(&tag) {
            restart_if_stale_image(process, runner, expected_image)?;
        }
    }
    Ok(())
}

/// Restart an already-running ephemeral runner container whose image digest no
/// longer matches its floating tag. `systemctl enable --now` leaves active
/// services untouched, which otherwise strands idle runners on the previous
/// image until a job lands on them.
fn restart_if_stale_image(
    process: &Process,
    runner: &LinuxRunner,
    expected_image: &str,
) -> Result<()> {
    if expected_image.is_empty() {
        return Ok(());
    }
    let container_name = super::container::name(runner);
    let Ok(running_image) = process.capture(
        "docker",
        &[
            "container",
            "inspect",
            "--format",
            "{{.Image}}",
            &container_name,
        ],
        "read running runner container image",
    ) else {
        return Ok(());
    };
    if running_image.is_empty() || running_image == expected_image {
        return Ok(());
    }
    info!(
        service = runner.service(),
        container = %container_name,
        running_image = %running_image,
        expected_image,
        "restarting runner service onto updated image"
    );
    process.run(
        "systemctl",
        &["restart", &runner.service()],
        "restart runner service onto updated image",
    )
}

/// The toolchain and runner image of every flavour this profile uses, each
/// pair named once. A runner image is built on its toolchain, so a machine
/// serving a lane depends on both.
fn flavor_images<'a>(host: &LinuxHost, pins: &'a CiPins) -> Vec<(&'a str, &'a str)> {
    let mut images = Vec::new();
    for runner in &host.runners {
        let pair = match (&runner.target, runner.flavor) {
            (RunnerTarget::Github { .. }, RunnerFlavor::Plain) => {
                (pins.linux_image.as_str(), pins.linux_runner_image.as_str())
            }
            (RunnerTarget::Github { .. }, RunnerFlavor::Android) => (
                pins.linux_android_image.as_str(),
                pins.linux_android_runner_image.as_str(),
            ),
            (RunnerTarget::Gitlab { .. }, RunnerFlavor::Plain) => {
                (pins.linux_image.as_str(), pins.linux_image.as_str())
            }
            (RunnerTarget::Gitlab { .. }, RunnerFlavor::Android) => (
                pins.linux_android_image.as_str(),
                pins.linux_android_image.as_str(),
            ),
        };
        if !images.contains(&pair) {
            images.push(pair);
        }
    }
    images
}

/// Everything the installed fleet depends on, in the order cleanup is told it.
/// Both spellings of each image are kept: the pin is what a rebuild compares
/// against, and the floating tag is what the running containers hold.
/// The cache service image is kept with them, so cleanup does not treat it as
/// superseded. The collector runs the first tag, so it must be the installed one.
pub(super) fn installed_images(host: &LinuxHost, pins: &CiPins) -> Result<Vec<String>> {
    let mut images = Vec::new();
    for (toolchain, runner) in flavor_images(host, pins) {
        for image in [toolchain, runner] {
            for spelling in [floating_tag(image)?, image.to_owned()] {
                if !images.contains(&spelling) {
                    images.push(spelling);
                }
            }
        }
    }
    if let Some(manager) = &host.gitlab {
        images.push(manager.helper_image.clone());
    }
    if !images
        .iter()
        .any(|image| image == consts::CACHE_SERVICE_IMAGE)
    {
        images.push(consts::CACHE_SERVICE_IMAGE.to_owned());
    }
    Ok(images)
}

/// Refuse to install services the machine cannot run.
///
/// A unit with a missing image loops in `activating (auto-restart)` instead of
/// reporting a missing build. Pins move with the repo while images are built
/// manually, so they drift. This check turns that drift into a clear error.
fn require_pinned_images(
    process: &Process,
    host: &LinuxHost,
    pins: &CiPins,
) -> Result<BTreeMap<String, String>> {
    let mut image_ids = BTreeMap::new();
    let mut missing = Vec::new();
    for (_, pinned) in flavor_images(host, pins) {
        let image = floating_tag(pinned)?;
        match process.capture(
            "docker",
            &["image", "inspect", "--format", "{{.Id}}", image.as_str()],
            "look for a pinned runner image",
        ) {
            Ok(id) => {
                let expected = process.capture(
                    "docker",
                    &["image", "inspect", "--format", "{{.Id}}", pinned],
                    "look for the reviewed runner image",
                )?;
                if id != expected {
                    bail!(
                        "runner image {image} differs from reviewed pin {pinned}; \
                         rebuild the toolchain and runner images before installing services"
                    );
                }
                let version = process.capture(
                    "docker",
                    &[
                        "run",
                        "--rm",
                        "--network",
                        "none",
                        "--entrypoint",
                        "kache",
                        pinned,
                        "--version",
                    ],
                    "read the runner compiler cache version",
                )?;
                let expected_version = format!("kache {}", pins.cargo_tool_version("kache")?);
                if version.trim() != expected_version {
                    bail!(
                        "runner image {pinned} has compiler cache {version:?}, expected {expected_version}; \
                         rebuild the toolchain and runner images before installing services"
                    );
                }
                image_ids.insert(image, id);
            }
            Err(_) => missing.push(image),
        }
    }
    if !missing.is_empty() {
        bail!(
            "this machine has no image for {}; the pins name it but nothing built it here. \
             Run `kithara-ci ci image toolchain` then `runner` (and `android`, \
             `android-runner` for the emulator lane) before installing services",
            missing.join(" or ")
        );
    }
    if let Some(manager) = &host.gitlab {
        process.capture(
            "docker",
            &[
                "image",
                "inspect",
                "--format",
                "{{.Id}}",
                &manager.helper_image,
            ],
            "look for pinned GitLab helper",
        )?;
        for runner in host
            .runners
            .iter()
            .filter(|runner| matches!(runner.target, RunnerTarget::Gitlab { .. }))
        {
            let image = super::container::image(runner, pins)?;
            let user = process.capture(
                "docker",
                &["image", "inspect", "--format", "{{.Config.User}}", &image],
                "read native job image user",
            )?;
            if user != "runner" {
                bail!(
                    "native job image must declare USER runner so the standard Runner owns checkout and temporary files"
                );
            }
        }
    }
    Ok(image_ids)
}

/// The host keeps old image generations because shared hosts forbid blanket
/// prunes. Generations share base layers, so pruning caps image count even when
/// disk savings are modest.
///
/// The unit names installed images to keep instead of reading repo pins. This
/// protects the running fleet when checkout pins advance before a rebuild.
///
/// Oneshot timers skip ticks while a run is starting. A wedged mount or Docker
/// call would stall cleanup permanently. `TimeoutStartSec` bounds each pass so
/// systemd kills it at the deadline and the next tick starts fresh.
fn cleanup_unit(host: &LinuxHost, keep: &[String], deployment: &Deployment) -> String {
    format!(
        "[Unit]\n\
         Description=Kithara CI cleanup\n\
         After=docker.service\n\
         Requires=docker.service\n\n\
         [Service]\n\
         Type=oneshot\n\
         TimeoutStartSec={deadline}\n\
         ExecStart={executable} ci host linux --config {config} --pins {pins} cleanup{keep}\n",
        deadline = host.cleanup_deadline_seconds,
        executable = deployment.binary.display(),
        config = deployment.profile.display(),
        pins = deployment.pins.display(),
        keep = keep
            .iter()
            .map(|image| format!(" --keep {image}"))
            .collect::<String>(),
    )
}

/// Check budgets frequently enough to limit growth between cleanup passes.
/// Active builds retain their leases while idle outputs can be reclaimed.
fn cleanup_timer() -> &'static str {
    "[Unit]\n\
     Description=Kithara CI cleanup\n\n\
     [Timer]\n\
     OnCalendar=*-*-* *:00/10:00\n\
     Persistent=true\n\n\
     [Install]\n\
     WantedBy=timers.target\n"
}

/// Runs health checks on a timer. The journal then records stopped services and
/// lost network access, not only manual runs.
fn health_unit(deployment: &Deployment) -> String {
    format!(
        "[Unit]\n\
         Description=Kithara CI health\n\n\
         [Service]\n\
         Type=oneshot\n\
         TimeoutStartSec=120\n\
         ExecStart={executable} ci host linux --config {config} --pins {pins} health\n",
        executable = deployment.binary.display(),
        config = deployment.profile.display(),
        pins = deployment.pins.display(),
    )
}

/// Often enough that an outage of a few minutes lands between two passes.
fn health_timer() -> &'static str {
    "[Unit]\n\
     Description=Kithara CI health\n\n\
     [Timer]\n\
     OnCalendar=*-*-* *:00/2:00\n\
     Persistent=true\n\n\
     [Install]\n\
     WantedBy=timers.target\n"
}

/// The guest builds from tracked answers, script, and pins, so the unit runs in
/// the install checkout. The command decides whether to rebuild; the timer runs
/// daily.
fn renewal_unit(root: &Path, deployment: &Deployment) -> Result<String> {
    let root = root
        .to_str()
        .with_context(|| format!("the repository path {} is not UTF-8", root.display()))?;
    Ok(format!(
        "[Unit]\n\
         Description=Kithara CI Windows guest renewal\n\
         After=libvirtd.service network-online.target\n\
         Wants=network-online.target\n\n\
         [Service]\n\
         Type=oneshot\n\
         WorkingDirectory={root}\n\
         ExecStart={executable} ci host linux --config {config} --pins {pins} renew-windows\n",
        executable = deployment.binary.display(),
        config = deployment.profile.display(),
        pins = deployment.pins.display(),
    ))
}

/// Runs daily because licences last weeks and rebuilds wait for an idle guest.
/// This gives several tries during the final week.
fn renewal_timer() -> &'static str {
    "[Unit]\n\
     Description=Kithara CI Windows guest renewal\n\n\
     [Timer]\n\
     OnCalendar=daily\n\
     Persistent=true\n\n\
     [Install]\n\
     WantedBy=timers.target\n"
}

/// The budget the whole fleet shares, generated here so that rewriting the
/// units can never again leave them outside it.
///
/// The host livelocked three times when 27 runners totaled 488G on 123G RAM.
/// Individual limits never fired because the sum exhausted swap. `MemoryHigh`
/// throttles inside the slice; `MemoryMax` kills inside the fleet only. Both
/// use shares of RAM to follow hardware. Swap takes no share, so half is named
/// in bytes.
fn slice(meminfo: &str) -> Result<String> {
    let swap = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("SwapTotal:"))
        .and_then(|value| value.trim().strip_suffix("kB"))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .context("reading SwapTotal from /proc/meminfo")?;
    Ok(format!(
        "[Unit]\n\
         Description=Kithara CI runner fleet\n\
         Before=slices.target\n\n\
         [Slice]\n\
         MemoryHigh=65%\n\
         MemoryMax=72%\n\
         MemorySwapMax={half}K\n",
        half = swap / 2,
    ))
}

/// Writes the fleet's memory budget, which every runner container is started
/// under whichever way the fleet is brought up. systemd reads it on its next
/// reload.
pub(super) fn install_slice(process: &Process) -> Result<()> {
    let meminfo = process.capture("cat", &["/proc/meminfo"], "read fleet memory budget")?;
    let path = PathBuf::from(consts::SERVICE_SYSTEMD_ROOT).join(consts::SERVICE_SLICE);
    super::system::install_configuration(process, &path, &slice(&meminfo)?)?;
    info!(
        unit = consts::SERVICE_SLICE,
        "fleet memory budget installed"
    );
    Ok(())
}

fn worker_slice(memory_bytes: u64) -> String {
    format!(
        "[Slice]\nTasksMax={}\nMemoryMax={memory_bytes}\nMemorySwapMax=0\n",
        Container::PIDS_LIMIT
    )
}

pub(super) fn install_worker_slices(process: &Process, host: &LinuxHost) -> Result<()> {
    for runner in host
        .runners
        .iter()
        .filter(|r| matches!(r.target, RunnerTarget::Gitlab { .. }))
    {
        let path =
            PathBuf::from(consts::SERVICE_SYSTEMD_ROOT).join(Container::cgroup_parent(runner));
        super::system::install_configuration(
            process,
            &path,
            &worker_slice(runner.memory_bytes()?),
        )?;
    }
    Ok(())
}

fn install_cleanup_timer(host: &LinuxHost, keep: &[String], deployment: &Deployment) -> Result<()> {
    let service = cleanup_unit(host, keep, deployment);
    for (name, body) in [
        (consts::SERVICE_CLEANUP_UNIT, service.as_str()),
        (consts::SERVICE_CLEANUP_TIMER, cleanup_timer()),
    ] {
        let path = PathBuf::from(consts::SERVICE_SYSTEMD_ROOT).join(name);
        std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        info!(unit = name, "cleanup unit installed");
    }
    Ok(())
}

fn install_health_timer(deployment: &Deployment) -> Result<()> {
    let service = health_unit(deployment);
    for (name, body) in [
        (consts::SERVICE_HEALTH_UNIT, service.as_str()),
        (consts::SERVICE_HEALTH_TIMER, health_timer()),
    ] {
        let path = PathBuf::from(consts::SERVICE_SYSTEMD_ROOT).join(name);
        std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        info!(unit = name, "health unit installed");
    }
    Ok(())
}

fn install_renewal_timer(root: &Path, deployment: &Deployment) -> Result<()> {
    let service = renewal_unit(root, deployment)?;
    for (name, body) in [
        (consts::SERVICE_RENEWAL_UNIT, service.as_str()),
        (consts::SERVICE_RENEWAL_TIMER, renewal_timer()),
    ] {
        let path = PathBuf::from(consts::SERVICE_SYSTEMD_ROOT).join(name);
        std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        info!(unit = name, "Windows renewal unit installed");
    }
    Ok(())
}

/// Each runner takes one job and exits; systemd starts the next. Checkouts keep
/// caches and unchanged build-script input mtimes for Cargo.
///
/// Cargo home is mounted whole so Cargo's lock guards registry and git
/// checkouts together across concurrent jobs.
///
/// `RuntimeDirectoryPreserve=yes` is required. All runners share
/// `RuntimeDirectory=kithara-ci`, and systemd removes it when one unit stops.
/// Without this setting, stopping one runner deletes the directory under active
/// peers and blocks restarts.
fn unit(
    host: &LinuxHost,
    runner: &LinuxRunner,
    cpuset: &str,
    pins: &CiPins,
    deployment: &Deployment,
) -> Result<String> {
    let executable = deployment.binary.display();
    let mut unit = String::new();
    writeln!(
        unit,
        "[Unit]\n\
         Description=Kithara CI runner {name} (GitHub Actions, ephemeral)\n\
         After=docker.service\n\
         Requires=docker.service\n\n\
         [Service]\n\
         Type=simple\n\
         Restart=always\n\
         RestartSec=10\n\
         RuntimeDirectory=kithara-ci\n\
         RuntimeDirectoryMode=0700\n\
         RuntimeDirectoryPreserve=yes\n\n\
         ExecStartPre={executable} ci host linux --config {config} --pins {pins_file} firewall\n\
         ExecStartPre={executable} ci host linux --config {config} --pins {pins_file} configure --runner {name} \
         --env-file {env_file}\n",
        name = runner.name,
        config = deployment.profile.display(),
        pins_file = deployment.pins.display(),
        env_file = env_file(runner),
    )?;

    let job = container(host, runner, cpuset.to_owned(), pins)?;
    write!(
        unit,
        "\nExecStart=/usr/bin/docker run --init --rm --name {name} \
         --network {network} \
         --cpuset-cpus {cpuset} \
         --memory {memory} \
         --cgroup-parent {cgroup_parent} \
         --pids-limit {pids} \
         --ulimit nice={nice}:{nice} \
         --tmpfs {tmpfs} \
         --security-opt no-new-privileges \
         --env-file {env_file}",
        name = job.name,
        network = job.network,
        cpuset = job.cpuset,
        memory = job.memory,
        cgroup_parent = job.cgroup_parent,
        pids = Container::PIDS_LIMIT,
        nice = Container::NICE_LIMIT,
        tmpfs = Container::tmpfs(),
        env_file = job.env_file,
    )?;
    if let Some(quota) = job.cpu_quota {
        write!(unit, " --cpus {quota}")?;
    }
    for entry in Container::environment(host, runner) {
        write!(unit, " --env {entry}")?;
    }
    for mount in &job.mounts {
        let mount_type = Container::mount_type(&mount.source);
        let access = if mount.read_only { ",readonly" } else { "" };
        write!(
            unit,
            " --mount type={mount_type},source={},target={}{access}",
            mount.source, mount.target
        )?;
    }
    for device in job.devices {
        write!(unit, " --device {}", device.display())?;
    }
    for group in job.groups {
        write!(unit, " --group-add {group}")?;
    }
    writeln!(unit, " {}", job.image)?;

    writeln!(
        unit,
        "\nExecStopPost=-/usr/bin/docker rm -f {container_name}\n\n\
         [Install]\n\
         WantedBy=multi-user.target",
        container_name = job.name,
    )?;
    Ok(unit)
}

/// systemd creates the runtime directory before the first `ExecStartPre`, so
/// the configuration lands somewhere that is wiped when the service stops.
pub(super) fn env_file(runner: &LinuxRunner) -> String {
    format!("/run/kithara-ci/{}.env", runner.name)
}

/// Report local runner services and reject stopped or failed lifecycles.
/// Successful ephemeral transitions remain healthy between jobs. Service
/// health alone does not establish GitHub registration readiness. A machine
/// that cannot reach the crate index or the forge is not healthy either.
pub(super) fn health(process: &Process, host: &LinuxHost) -> Result<()> {
    process.require_tools(&["systemctl"])?;
    let mut unavailable = Vec::new();
    for runner in &host.runners {
        if !matches!(runner.target, RunnerTarget::Github { .. }) {
            continue;
        }
        let ServiceState {
            active: state,
            result,
            ..
        } = service_state(process, &runner.service())
            .with_context(|| format!("reading service state for {}", runner.name))?;
        info!(
            runner = runner.name,
            labels = runner.labels(),
            state = state.as_str(),
            last_result = result.as_str(),
            "runner service"
        );
        if result != "success"
            || !matches!(state.as_str(), "active" | "activating" | "deactivating")
        {
            unavailable.push(format!("{} ({state}, {result})", runner.name));
        }
    }
    if let Some(manager) = &host.gitlab {
        let ServiceState {
            active: state,
            result,
            ..
        } = service_state(process, &manager.service).context("reading native manager health")?;
        if state != "active" || result != "success" {
            unavailable.push(format!("{} ({state}, {result})", manager.service));
        }
    }
    super::pressure::report();
    unavailable.extend(super::reach::unreachable(
        process,
        &consts::EXTERNAL_ENDPOINTS,
        consts::EXTERNAL_CONNECT_TIMEOUT,
    ));
    if !unavailable.is_empty() {
        bail!("CI runner is unavailable: {}", unavailable.join(", "));
    }
    Ok(())
}

/// What systemd reports for a service.
pub(super) struct ServiceState {
    pub(super) active: String,
    /// The current run of the service; empty while it has none.
    pub(super) invocation: String,
    pub(super) result: String,
}

pub(super) fn service_state(process: &Process, service: &str) -> Result<ServiceState> {
    let properties = process.capture(
        "systemctl",
        &[
            "show",
            "--property=ActiveState,Result,InvocationID",
            service,
        ],
        "read a service state",
    )?;
    let property = |name: &str| {
        properties
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::to_owned)
    };
    let required = |name: &str| {
        property(name).with_context(|| format!("systemd reported no {name} for {service}"))
    };
    Ok(ServiceState {
        active: required("ActiveState")?,
        invocation: property("InvocationID").unwrap_or_default(),
        result: required("Result")?,
    })
}

#[cfg(test)]
mod tests {
    fn deployment_fixture() -> Deployment {
        Deployment {
            binary: PathBuf::from("/reviewed-deployment/kithara-ci"),
            profile: PathBuf::from(consts::LINUX_CONFIG_PATH),
            pins: PathBuf::from("/etc/kithara-ci/pins.toml"),
        }
    }

    use clap::Parser;

    use super::*;

    #[test]
    fn broadened_affinity_has_a_quota_in_the_generated_unit() {
        let mut host = host_fixture();
        host.runners[0].cpus = 4;
        host.runners[0].cpu_affinity = (8..32).collect();
        let text = unit(
            &host,
            &host.runners[0],
            "8-31",
            &fixture().pins,
            &deployment_fixture(),
        )
        .unwrap();
        assert!(text.contains("--cpuset-cpus 8-31"));
        assert!(text.contains("--cpus 4"));
        assert!(text.contains("--env CARGO_BUILD_JOBS=4"));
    }

    #[test]
    fn native_workers_have_independent_aggregate_pid_slices() {
        let mut host = super::super::profile::tests::gitlab_fixture();
        host.runners[0].name = "worker".into();
        host.runners[1].name = "worker-child".into();
        let parents: Vec<_> = host.runners.iter().map(Container::cgroup_parent).collect();
        assert_ne!(parents[0], parents[1]);
        for parent in &parents {
            assert!(parent.starts_with("kithara-ci-"));
            assert_eq!(parent.matches('-').count(), 2);
        }
        assert_eq!(
            worker_slice(19_327_352_832),
            "[Slice]\nTasksMax=8192\nMemoryMax=19327352832\nMemorySwapMax=0\n"
        );
    }

    use crate::{
        Cli,
        ci::{config::fixture, host::linux::profile::tests::host_fixture, process::Recording},
    };

    #[test]
    fn health_rejects_failed_or_stopped_services() {
        let host = host_fixture();
        for reply in [
            "ActiveState=activating\nResult=exit-code\n",
            "ActiveState=failed\nResult=timeout\n",
            "ActiveState=inactive\nResult=success\n",
            "ActiveState=deactivating\nResult=oom-kill\n",
        ] {
            let process = Process::recording(
                Path::new("/"),
                Recording::default().with_reply(&["systemctl"], reply),
            );
            let error = health(&process, &host).expect_err("unavailable services fail health");
            for runner in &host.runners {
                assert!(
                    error.to_string().contains(&runner.name),
                    "missing {} in {error}",
                    runner.name
                );
            }
        }
    }

    #[test]
    fn health_accepts_successful_ephemeral_transitions() {
        let host = host_fixture();
        for state in ["active", "activating", "deactivating"] {
            let reply = format!("Result=success\nActiveState={state}\n");
            let process = Process::recording(
                Path::new("/"),
                Recording::default().with_reply(&["systemctl"], &reply),
            );
            health(&process, &host).expect("successful ephemeral lifecycle");
        }
    }

    #[test]
    fn health_rejects_missing_service_observations() {
        let host = host_fixture();
        for reply in ["", "ActiveState=active\n", "Result=success\n"] {
            let process = Process::recording(
                Path::new("/"),
                Recording::default().with_reply(&["systemctl"], reply),
            );
            assert!(health(&process, &host).is_err(), "{reply:?}");
        }
    }

    /// A machine serving both lanes needs both images; the emulator image is
    /// listed once regardless of runner count. Units use the floating tag, not
    /// an unbuilt pin.
    #[test]
    fn the_profile_asks_for_every_image_its_runners_start_from() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let images: Vec<String> = flavor_images(&host, pins)
            .into_iter()
            .map(|(_, runner)| floating_tag(runner).expect("the pins carry tags"))
            .collect();
        for pin in [&pins.linux_runner_image, &pins.linux_android_runner_image] {
            let floating = floating_tag(pin).expect("the pin carries a tag");
            assert!(images.contains(&floating), "{floating}: {images:?}");
        }
        assert_eq!(images.len(), 2, "each image is named once: {images:?}");
    }

    /// The timer runs from no particular directory, so its command must be one
    /// this executable accepts as written. This unit spent every night failing
    /// on a repository-relative path systemd gave it no repository to resolve.
    #[test]
    fn the_cleanup_unit_is_a_command_this_executable_accepts() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let text = cleanup_unit(
            &host,
            &installed_images(&host, pins).expect("the pins carry tags"),
            &deployment_fixture(),
        );

        let command = text
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))
            .expect("the unit must start something")
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>();
        let argv = std::iter::once("xtask").chain(command.iter().copied());
        assert!(Cli::try_parse_from(argv).is_ok(), "{command:?}");
    }

    #[test]
    fn cleanup_runs_the_installed_toolchain_tag_when_the_pin_is_retired() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let text = cleanup_unit(
            &host,
            &installed_images(&host, pins).unwrap(),
            &deployment_fixture(),
        );
        let image = text.split_once(" cleanup --keep ").unwrap().1;

        assert_eq!(
            image.split_whitespace().next(),
            Some(floating_tag(&pins.linux_image).unwrap().as_str())
        );
    }

    /// One wedged pass must not end cleanup on the machine, and how long a
    /// pass can take is the profile's to say, not this unit's.
    #[test]
    fn the_cleanup_unit_ends_a_wedged_pass_at_the_profile_deadline() {
        let mut host = host_fixture();
        host.cleanup_deadline_seconds += 45;
        let text = cleanup_unit(
            &host,
            &installed_images(&host, &fixture().pins).expect("the pins carry tags"),
            &deployment_fixture(),
        );

        let deadline = text
            .split_once("[Service]\n")
            .expect("the unit has a service section")
            .1
            .lines()
            .find_map(|line| line.strip_prefix("TimeoutStartSec="))
            .unwrap_or_else(|| {
                panic!("a oneshot without TimeoutStartSec never times out:\n{text}")
            });
        assert_eq!(
            deadline.parse::<u64>().ok(),
            Some(host.cleanup_deadline_seconds),
            "{text}"
        );
    }

    /// The guest builds from tracked files, so the rebuild timer must set its
    /// working directory explicitly. Units have no default directory otherwise.
    #[test]
    fn the_renewal_unit_runs_a_command_this_executable_accepts_in_the_repository() {
        let text = renewal_unit(Path::new("/srv/kithara"), &deployment_fixture())
            .expect("the unit must render");

        assert!(text.contains("WorkingDirectory=/srv/kithara\n"), "{text}");
        let command = text
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))
            .expect("the unit must start something")
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>();
        let argv = std::iter::once("xtask").chain(command.iter().copied());
        assert!(Cli::try_parse_from(argv).is_ok(), "{command:?}");
    }

    /// Frequent passes bound idle cache growth between budget checks.
    #[test]
    fn the_cleanup_timer_outpaces_what_the_fleet_accumulates() {
        assert!(
            cleanup_timer().contains("OnCalendar=*-*-* *:00/10:00"),
            "{}",
            cleanup_timer()
        );
        assert!(
            !cleanup_timer().contains("OnCalendar=daily"),
            "{}",
            cleanup_timer()
        );
    }

    /// Health runs on its own every two minutes against the deployed binary
    /// and profile, bounded so a hung probe cannot pile up passes.
    #[test]
    fn health_records_itself_often_enough_to_date_a_short_outage() {
        let deployment = deployment_fixture();
        let unit = health_unit(&deployment);
        assert!(
            unit.contains(&format!(
                "ExecStart={} ci host linux --config {} --pins {} health\n",
                deployment.binary.display(),
                deployment.profile.display(),
                deployment.pins.display(),
            )),
            "{unit}"
        );
        assert!(unit.contains("TimeoutStartSec=120\n"), "{unit}");
        assert!(
            health_timer().contains("OnCalendar=*-*-* *:00/2:00\n"),
            "{}",
            health_timer()
        );
    }

    /// Both lanes' images, and the toolchain each was built on. Without its
    /// base, a runner rebuilds from scratch. Without its runner, the fleet's
    /// image is deleted.
    #[test]
    fn the_cleanup_unit_names_every_image_the_fleet_runs() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let text = cleanup_unit(
            &host,
            &installed_images(&host, pins).expect("the pins carry tags"),
            &deployment_fixture(),
        );
        for pin in [
            &pins.linux_image,
            &pins.linux_runner_image,
            &pins.linux_android_image,
            &pins.linux_android_runner_image,
        ] {
            // The pin is what a rebuild compares against and the floating tag
            // is what the containers hold; reclaiming either one takes the
            // fleet's image out from under it.
            for image in [
                pin.clone(),
                floating_tag(pin).expect("the pin carries a tag"),
            ] {
                assert!(
                    text.contains(&format!("--keep {image}")),
                    "{image}:\n{text}"
                );
            }
        }
    }

    #[test]
    fn the_cleanup_unit_protects_the_cache_service_image() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let keep = installed_images(&host, pins).expect("the pins carry tags");
        let text = cleanup_unit(&host, &keep, &deployment_fixture());

        assert_eq!(
            keep.first(),
            Some(&floating_tag(&pins.linux_image).unwrap())
        );
        assert!(
            keep.iter()
                .any(|image| image == consts::CACHE_SERVICE_IMAGE)
        );
        assert!(
            text.contains(&format!("--keep {}", consts::CACHE_SERVICE_IMAGE)),
            "{text}"
        );
    }

    /// The cleanup timer runs after checkout pins move. It must keep the
    /// installed images, not the ones the repository names now.
    #[test]
    fn installed_keep_references_survive_checkout_pin_bumps() {
        let host = host_fixture();
        let mut installed_pins = fixture().pins.clone();
        installed_pins.linux_image = "kithara-ci:linux-20260806d".into();
        installed_pins.linux_runner_image = "kithara-ci-runner:linux-20260806d".into();
        installed_pins.linux_android_image = "kithara-ci-android:linux-20260806c".into();
        installed_pins.linux_android_runner_image =
            "kithara-ci-android-runner:linux-20260806c".into();

        let keep = installed_images(&host, &installed_pins).expect("the pins carry tags");
        let text = cleanup_unit(&host, &keep, &deployment_fixture());

        let mut checkout_pins = fixture().pins;
        checkout_pins.linux_image = "kithara-ci:linux-20260999z".into();
        checkout_pins.linux_runner_image = "kithara-ci-runner:linux-20260999z".into();
        checkout_pins.linux_android_image = "kithara-ci-android:linux-20260999z".into();
        checkout_pins.linux_android_runner_image =
            "kithara-ci-android-runner:linux-20260999z".into();

        for image in &keep {
            assert!(
                text.contains(&format!("--keep {image}")),
                "{image}:\n{text}"
            );
        }
        assert!(
            text.contains(&format!("--keep {}", consts::CACHE_SERVICE_IMAGE)),
            "{text}"
        );
        for pin in [
            &checkout_pins.linux_image,
            &checkout_pins.linux_runner_image,
            &checkout_pins.linux_android_image,
            &checkout_pins.linux_android_runner_image,
        ] {
            assert!(!text.contains(pin), "{pin} is not installed:\n{text}");
        }
    }

    /// A mount a job must not write is read-only in the unit docker runs, not
    /// only in the description the unit was rendered from.
    #[test]
    fn a_unit_mounts_seeded_action_archives_read_only() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");
        let text = unit(
            &host,
            runner,
            "0,1,2",
            &fixture().pins,
            &deployment_fixture(),
        )
        .expect("the unit must render");

        assert!(
            text.contains(&format!(
                "--mount type=bind,source={},target={},readonly",
                consts::ACTION_ARCHIVE_ROOT,
                consts::ACTION_ARCHIVE_MOUNT
            )),
            "{text}"
        );
        assert_eq!(
            text.matches(",readonly").count(),
            1,
            "every other mount stays writable:\n{text}"
        );
    }
    /// The same contract as the Compose rendering: a unit that does not name
    /// the wrapper leaves `sccache` installed and unused.
    #[test]
    fn a_unit_is_told_to_use_the_compiler_cache() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let text = unit(
            &host,
            host.runner("kithara-ci-octocat").expect("runner"),
            "0,1,2",
            pins,
            &deployment_fixture(),
        )
        .expect("the unit must render");
        for entry in
            Container::environment(&host, host.runner("kithara-ci-octocat").expect("runner"))
        {
            assert!(text.contains(&format!("--env {entry}")), "{entry}:\n{text}");
        }
        assert!(
            text.contains("--env SCCACHE_BASEDIRS=/runner/_work/kithara/kithara"),
            "{text}"
        );
        assert!(
            text.contains("--env SCCACHE_SERVER_UDS=/tmp/kithara-ci-octocat.sock"),
            "{text}"
        );
        assert!(text.contains("--env RUSTC_WRAPPER=kache"), "{text}");
        assert!(text.contains("--env KACHE_FALLBACK=sccache"), "{text}");
    }

    /// The runner completes the store host file at startup. The unit must not
    /// pass the raw file to Docker, which would omit newly added keys.
    #[test]
    fn a_unit_leaves_the_store_to_the_runtime_environment() {
        let host = host_fixture();
        let runner = host.runner("kithara-ci-octocat").expect("runner");
        let text = unit(
            &host,
            runner,
            "0,1,2",
            &fixture().pins,
            &deployment_fixture(),
        )
        .expect("the unit must render");

        assert!(
            !text.contains(&runner.sccache_s3_env_file.display().to_string()),
            "{text}"
        );
        assert!(
            text.contains(&format!("--env-file {}", env_file(runner))),
            "{text}"
        );
    }

    #[test]
    fn every_runner_reaps_orphaned_job_processes() {
        let host = host_fixture();
        for runner in &host.runners {
            let text = unit(
                &host,
                runner,
                "0,1,2",
                &fixture().pins,
                &deployment_fixture(),
            )
            .expect("the unit must render");
            assert!(text.contains("docker run --init "), "{text}");
        }
    }

    /// No single runner's ceiling ever fired: the host died of the sum of them.
    /// Every runner so lives in the one slice that caps the fleet.
    #[test]
    fn every_runner_draws_on_the_fleet_memory_budget() {
        let host = host_fixture();
        for runner in &host.runners {
            let text = unit(
                &host,
                runner,
                "0,1,2",
                &fixture().pins,
                &deployment_fixture(),
            )
            .expect("the unit must render");
            assert!(
                text.contains(&format!("--cgroup-parent {}", consts::SERVICE_SLICE)),
                "{text}"
            );
        }
    }

    /// The fleet can throttle and then die inside its slice, never take the
    /// memory or the swap the rest of the machine runs on.
    #[test]
    fn the_fleet_slice_leaves_memory_and_swap_to_the_rest_of_the_machine() {
        let text = slice(
            "MemTotal:       128848504 kB\n\
             SwapTotal:       33554428 kB\n",
        )
        .expect("the slice must render");

        let percent = |key: &str| -> u32 {
            let line = text
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap_or_else(|| panic!("{key} missing:\n{text}"));
            line.trim_end_matches('%')
                .parse()
                .unwrap_or_else(|_| panic!("{key} is not a share of memory:\n{text}"))
        };
        let high = percent("MemoryHigh=");
        let max = percent("MemoryMax=");
        assert!(high < max && max < 100, "{text}");
        assert!(
            text.contains(&format!("MemorySwapMax={}K", 33_554_428 / 2)),
            "{text}"
        );
    }

    /// All runners declare one runtime directory, so systemd must preserve it.
    /// Otherwise stopping one runner deletes the directory while peers use it.
    #[test]
    fn the_shared_runtime_directory_outlives_a_single_runner() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let text = unit(
            &host,
            host.runner("kithara-ci-octocat").expect("runner"),
            "0,1,2",
            pins,
            &deployment_fixture(),
        )
        .expect("the unit must render");

        assert!(text.contains("RuntimeDirectoryPreserve=yes"), "{text}");
    }

    /// Each runner owns its build root and workspace. Lane directories sit
    /// behind an alias the job re-points, keyed against that checkout.
    #[test]
    fn every_runner_keeps_its_own_build_root_and_workspace() {
        let host = host_fixture();
        let first = Container::mounts(&host, host.runner("kithara-ci-octocat").expect("runner"));
        let second = Container::mounts(&host, host.runner("kithara-ci-hubot").expect("runner"));

        let mount = |mounts: &[super::super::container::Mount], at: &str| {
            mounts
                .iter()
                .find(|mount| mount.target == at)
                .unwrap_or_else(|| panic!("a mount at {at}"))
                .source
                .clone()
        };
        for at in [consts::BUILD_ROOT_MOUNT, "/runner/_work"] {
            assert_ne!(mount(&first, at), mount(&second, at), "{at}");
        }
        assert_eq!(
            mount(&first, consts::BUILD_ROOT_MOUNT),
            "/var/lib/kithara-ci/target/kithara-ci-octocat"
        );
        assert_eq!(
            mount(&first, "/runner/_work"),
            "/var/lib/kithara-ci/workspaces/kithara-ci-octocat"
        );
    }

    /// A unit is a command line, and one this crate cannot parse fails only
    /// once systemd has already started the service it belongs to.
    #[test]
    fn the_generated_commands_are_ones_this_executable_accepts() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let unit = unit(
            &host,
            host.runner("kithara-ci-octocat").unwrap(),
            "0,1,2,3",
            pins,
            &deployment_fixture(),
        )
        .unwrap();

        let commands = unit
            .lines()
            .filter_map(|line| line.strip_prefix("ExecStartPre="))
            .map(|line| line.split_whitespace().skip(1).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 2, "{unit}");
        for command in commands {
            let argv = std::iter::once("xtask").chain(command.iter().copied());
            assert!(Cli::try_parse_from(argv).is_ok(), "{command:?}");
        }
    }

    #[test]
    fn a_gpu_runner_reaches_the_devices_a_plain_one_does_not() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let plain = unit(
            &host,
            host.runner("kithara-ci-octocat").unwrap(),
            "0,1,2,3",
            pins,
            &deployment_fixture(),
        )
        .unwrap();
        let gpu = unit(
            &host,
            host.runner("kithara-ci-octocat-gpu").unwrap(),
            "0,1,2,3",
            pins,
            &deployment_fixture(),
        )
        .unwrap();

        let android = unit(
            &host,
            host.runner("kithara-ci-octocat-android").unwrap(),
            "0,1,2,3",
            pins,
            &deployment_fixture(),
        )
        .unwrap();

        assert!(!plain.contains("--device"), "{plain}");
        assert!(!plain.contains("--group-add"), "{plain}");
        assert!(gpu.contains("--device /dev/dri"), "{gpu}");
        // A graphics device is useless to a job that may not open it.
        assert!(gpu.contains("--group-add 993"), "{gpu}");
        assert!(android.contains("--device /dev/kvm"), "{android}");
        // Without it the emulator interprets the guest instead of virtualising
        // it, which is the whole reason the lane runs on this machine.
        assert!(android.contains("--group-add 994"), "{android}");
        let emulator =
            floating_tag(&pins.linux_android_runner_image).expect("the pin carries a tag");
        assert!(android.contains(&emulator), "{emulator}: {android}");
        for unit in [&plain, &gpu, &android] {
            assert!(unit.contains("--security-opt no-new-privileges"), "{unit}");
            // The player's audio feed thread asks for nice -16; a job that
            // may not lower a nice value keeps it at the compile jobs' level.
            assert!(unit.contains("--ulimit nice=40:40"), "{unit}");
            assert!(!unit.contains("docker.sock"), "{unit}");
        }
    }

    #[test]
    fn service_installation_rejects_a_stale_floating_image() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let tag = floating_tag(&pins.linux_runner_image).expect("floating tag");
        let recording = Recording::default()
            .with_reply(
                &["docker", "image", "inspect", "--format", "{{.Id}}", &tag],
                "sha256:old",
            )
            .with_reply(
                &[
                    "docker",
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    &pins.linux_runner_image,
                ],
                "sha256:reviewed",
            );
        let process = Process::recording(Path::new("/"), recording);
        let error = require_pinned_images(&process, &host, pins).expect_err("stale image");
        assert!(error.to_string().contains("differs from reviewed pin"));
    }

    #[test]
    fn service_installation_rejects_stale_kache_even_when_image_ids_match() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let tag = floating_tag(&pins.linux_runner_image).expect("floating tag");
        let recording = Recording::default()
            .with_reply(
                &["docker", "image", "inspect", "--format", "{{.Id}}", &tag],
                "sha256:same",
            )
            .with_reply(
                &[
                    "docker",
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    &pins.linux_runner_image,
                ],
                "sha256:same",
            )
            .with_reply(
                &[
                    "docker",
                    "run",
                    "--rm",
                    "--network",
                    "none",
                    "--entrypoint",
                    "kache",
                    &pins.linux_runner_image,
                    "--version",
                ],
                "kache 1.2.1",
            );
        let process = Process::recording(Path::new("/"), recording);
        let error = require_pinned_images(&process, &host, pins).expect_err("stale compiler cache");
        assert!(error.to_string().contains("expected kache 2.5.1"));
    }

    #[test]
    fn activate_github_runners_restarts_only_containers_running_stale_images() {
        let host = host_fixture();
        let pins = &fixture().pins;
        let plain_tag = floating_tag(&pins.linux_runner_image).expect("plain floating tag");
        let android_tag =
            floating_tag(&pins.linux_android_runner_image).expect("android floating tag");

        let fresh_plain = host.runner("kithara-ci-octocat").expect("fresh plain");
        let stale_plain = host.runner("kithara-ci-hubot").expect("stale plain");
        let stale_android = host
            .runner("kithara-ci-octocat-android")
            .expect("stale android");
        let fresh_plain_container = super::super::container::name(fresh_plain);
        let stale_plain_container = super::super::container::name(stale_plain);
        let stale_android_container = super::super::container::name(stale_android);

        let mut recording = Recording::default()
            .with_reply(
                &[
                    "docker",
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    &pins.linux_runner_image,
                ],
                "sha256:new-plain",
            )
            .with_reply(
                &[
                    "docker",
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    &pins.linux_android_runner_image,
                ],
                "sha256:new-android",
            )
            .with_reply(
                &[
                    "docker", "image", "inspect", "--format", "{{.Id}}", &plain_tag,
                ],
                "sha256:new-plain",
            )
            .with_reply(
                &[
                    "docker",
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    &android_tag,
                ],
                "sha256:new-android",
            )
            .with_reply(
                &[
                    "docker",
                    "container",
                    "inspect",
                    "--format",
                    "{{.Image}}",
                    &fresh_plain_container,
                ],
                "sha256:new-plain",
            )
            .with_reply(
                &[
                    "docker",
                    "container",
                    "inspect",
                    "--format",
                    "{{.Image}}",
                    &stale_plain_container,
                ],
                "sha256:old-plain",
            )
            .with_reply(
                &[
                    "docker",
                    "container",
                    "inspect",
                    "--format",
                    "{{.Image}}",
                    &stale_android_container,
                ],
                "sha256:old-android",
            );
        for image in [&pins.linux_runner_image, &pins.linux_android_runner_image] {
            recording = recording.with_reply(
                &[
                    "docker",
                    "run",
                    "--rm",
                    "--network",
                    "none",
                    "--entrypoint",
                    "kache",
                    image,
                    "--version",
                ],
                &format!(
                    "kache {}",
                    pins.cargo_tool_version("kache").expect("kache pin")
                ),
            );
        }
        let process = Process::recording(Path::new("/"), recording);

        let image_ids =
            require_pinned_images(&process, &host, pins).expect("pinned images resolved");
        activate_github_runners(&process, &host, pins, &image_ids)
            .expect("github runners activated");

        let steps = process.recorded().expect("recording").steps().to_vec();
        let enabled: Vec<&str> = steps
            .iter()
            .filter(|step| {
                step.program == "systemctl"
                    && step.args.first().map(String::as_str) == Some("enable")
            })
            .filter_map(|step| step.args.get(2).map(String::as_str))
            .collect();
        let restarted: std::collections::BTreeSet<String> = steps
            .iter()
            .filter(|step| {
                step.program == "systemctl"
                    && step.args.first().map(String::as_str) == Some("restart")
            })
            .filter_map(|step| step.args.get(1).cloned())
            .collect();

        for runner in &host.runners {
            if matches!(runner.target, RunnerTarget::Github { .. }) {
                assert!(
                    enabled.contains(&runner.service().as_str()),
                    "missing enable for {}: {enabled:?}",
                    runner.service()
                );
            }
        }
        assert_eq!(
            restarted,
            std::collections::BTreeSet::from([stale_plain.service(), stale_android.service()]),
            "only stale running containers should be restarted"
        );
    }
}
