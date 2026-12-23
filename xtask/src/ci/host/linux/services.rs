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
