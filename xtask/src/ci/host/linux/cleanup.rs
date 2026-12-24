use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use tracing::info;

use super::{container::Container, profile::LinuxHost};
use crate::{
    ci::{build_cache, process::Process},
    consts,
};

/// Reclaim only owned project leftovers.
///
/// Keep fleet images named by the caller; an empty keep list is rejected.
/// Keep Cargo home, fixture volumes and declared volumes. Do not prune
/// unrelated Docker data. Check discovered build roots before reclamation.
/// Hold the build budget first, then process each other store independently.
/// Report failures without skipping later stores.
pub(super) fn run(process: &Process, host: &LinuxHost, keep: &[String]) -> Result<()> {
    host.validate()?;
    let image = keep
        .first()
        .context("cleanup was given no image to keep; reinstall the services to name them")?;
    let target_dirs = budgeted_target_dirs(host)?;

    every_step([
        (
            "hold the build caches to their budget",
            hold_build_caches(host, &target_dirs),
        ),
        (
            "prune stale runner temp trees",
            reclaim_stale_runner_temps(host),
        ),
        (
            "remove superseded project images",
            reclaim_images(process, keep),
        ),
        (
            "remove dead project volumes",
            reclaim_volumes(process, host),
        ),
        (
            "collect the local compiler stores",
            reclaim_compiler_stores(process, host, image),
        ),
    ])
    .context("cleanup left work undone")
}

/// Immediately reclaim superseded project images, untagged owned images,
/// orphaned volumes, and old `BuildKit` cache. Runs after `ci host provision`
/// builds new images, without waiting for the cleanup timer.
pub(super) fn reclaim_docker_after_provision(
    process: &Process,
    host: &LinuxHost,
    keep: &[String],
) -> Result<()> {
    every_step([
        (
            "remove superseded project images",
            reclaim_images(process, keep),
        ),
        (
            "remove dead project volumes",
            reclaim_volumes(process, host),
        ),
    ])
    .context("post-provision Docker reclaim left work undone")
}

/// Every step's outcome, failing with each step that left work undone.
fn every_step<S: Display>(steps: impl IntoIterator<Item = (S, Result<()>)>) -> Result<()> {
    let failures: Vec<String> = steps
        .into_iter()
        .filter_map(|(step, outcome)| outcome.err().map(|error| format!("{step}: {error:#}")))
        .collect();
    if failures.is_empty() {
        return Ok(());
    }
    bail!("{}", failures.join("; "))
}

struct DockerImage {
    id: String,
    repo_tags: Vec<String>,
    labels: BTreeMap<String, String>,
}

struct ContainerReference {
    image_id: String,
    image_ref: Option<String>,
}

struct ImageInventory {
    images: Vec<DockerImage>,
    containers: Vec<ContainerReference>,
}

#[derive(Default)]
enum RawRepoTags {
    #[default]
    Missing,
    Present(Option<Vec<String>>),
}

impl<'de> Deserialize<'de> for RawRepoTags {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Option::<Vec<String>>::deserialize(deserializer).map(Self::Present)
    }
}

#[derive(Deserialize)]
struct RawDockerImage {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "RepoTags", default)]
    repo_tags: RawRepoTags,
    #[serde(rename = "Config", default)]
    config: Option<RawImageConfig>,
}

#[derive(Deserialize)]
struct RawImageConfig {
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct RawDockerContainer {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "Image", default)]
    image: Option<String>,
    #[serde(rename = "Config", default)]
    config: Option<RawContainerConfig>,
}

#[derive(Deserialize)]
struct RawContainerConfig {
    #[serde(rename = "Image", default)]
    image: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ownership {
    Project,
    Foreign,
    Unknown,
}

fn reclaim_images(process: &Process, keep: &[String]) -> Result<()> {
    let inventory = load_image_inventory(process)?;
    let removals = select_removals(&inventory, keep);
    for target in &removals {
        process.best_effort(
            "docker",
            &["rmi", target.as_str()],
            "remove a superseded image",
        );
    }
    info!(
        removed = removals.len(),
        kept = keep.len(),
        "superseded project images removed"
    );
    Ok(())
}

fn load_image_inventory(process: &Process) -> Result<ImageInventory> {
    let listed = process
        .capture(
            "docker",
            &["image", "ls", "--no-trunc", "--quiet"],
            "list local Docker image IDs",
        )
        .context("incomplete Docker image inventory: failed to list image IDs")?;
    let image_ids = listed_ids(&listed);
    let images = if image_ids.is_empty() {
        Vec::new()
    } else {
        let inspected =
            capture_inspect(process, "image", &image_ids, "inspect local Docker images")
                .context("incomplete Docker image inventory: failed to inspect images")?;
        let raw: Vec<RawDockerImage> = deserialize_inspect(&inspected, "image")?;
        let mut images = BTreeMap::new();
        for entry in raw {
            let id = required_metadata(entry.id.as_deref(), "an inspected image")?;
            let repo_tags = match entry.repo_tags {
                RawRepoTags::Missing => {
                    bail!("incomplete Docker image inventory: missing RepoTags for image {id}");
                }
                RawRepoTags::Present(tags) => normalized_repo_tags(tags, &id)?,
            };
            let labels = entry
                .config
                .and_then(|config| config.labels)
                .unwrap_or_default();
            images.insert(
                id.clone(),
                DockerImage {
                    id,
                    repo_tags,
                    labels,
                },
            );
        }
        for id in &image_ids {
            if !images.contains_key(id) {
                bail!("incomplete Docker image inventory: missing metadata for image {id}");
            }
        }
        images.into_values().collect()
    };

    let listed = process
        .capture(
            "docker",
            &["container", "ls", "--all", "--no-trunc", "--quiet"],
            "list local Docker container IDs",
        )
        .context("incomplete Docker image inventory: failed to list containers")?;
    let container_ids = listed_ids(&listed);
    let containers = if container_ids.is_empty() {
        Vec::new()
    } else {
        let inspected = capture_inspect(
            process,
            "container",
            &container_ids,
            "inspect local Docker containers",
        )
        .context("incomplete Docker image inventory: failed to inspect containers")?;
        let raw: Vec<RawDockerContainer> = deserialize_inspect(&inspected, "container")?;
        let mut containers = BTreeMap::new();
        for entry in raw {
            let id = required_metadata(entry.id.as_deref(), "an inspected container")?;
            let image_id = required_metadata(entry.image.as_deref(), &format!("container {id}"))?;
            let image_ref = entry
                .config
                .and_then(|config| config.image)
                .map(|image| image.trim().to_owned())
                .filter(|image| !image.is_empty());
            containers.insert(
                id,
                ContainerReference {
                    image_id,
                    image_ref,
                },
            );
        }
        for id in &container_ids {
            if !containers.contains_key(id) {
                bail!("incomplete Docker image inventory: missing metadata for container {id}");
            }
        }
        containers.into_values().collect()
    };

    Ok(ImageInventory { images, containers })
}

fn select_removals(inventory: &ImageInventory, keep: &[String]) -> Vec<String> {
    let (key, value) = consts::DOCKER_PROJECT_LABEL
        .split_once('=')
        .unwrap_or(("", ""));
    let mut protected_refs: BTreeSet<&str> = keep
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    protected_refs.insert(consts::CACHE_SERVICE_IMAGE);
    let mut protected_image_ids: BTreeSet<&str> = inventory
        .containers
        .iter()
        .map(|container| container.image_id.as_str())
        .collect();
    let used_image_refs: BTreeSet<&str> = inventory
        .containers
        .iter()
        .filter_map(|container| container.image_ref.as_deref())
        .filter(|image_ref| !image_ref.is_empty())
        .collect();
    for image in &inventory.images {
        let protected = protected_refs.contains(image.id.as_str())
            || image.repo_tags.iter().any(|tag| {
                protected_refs.contains(tag.as_str()) || used_image_refs.contains(tag.as_str())
            });
        if protected {
            protected_image_ids.insert(image.id.as_str());
        }
    }

    let mut removals = Vec::new();
    for image in &inventory.images {
        if protected_image_ids.contains(image.id.as_str()) {
            continue;
        }
        let ownership = label_ownership(&image.labels, key, value);
        if image.repo_tags.is_empty() {
            if ownership == Ownership::Project {
                removals.push(image.id.clone());
            }
            continue;
        }
        if ownership == Ownership::Foreign {
            continue;
        }
        if image
            .repo_tags
            .iter()
            .all(|tag| is_project_image(tag) && !tag.contains("<none>"))
        {
            removals.extend(image.repo_tags.iter().cloned());
        }
    }
    removals
}

fn listed_ids(listed: &str) -> BTreeSet<String> {
    listed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn capture_inspect(
    process: &Process,
    kind: &str,
    ids: &BTreeSet<String>,
    label: &str,
) -> Result<String> {
    let mut args = Vec::with_capacity(2 + ids.len());
    args.push(kind);
    args.push("inspect");
    args.extend(ids.iter().map(String::as_str));
    process.capture("docker", &args, label)
}

fn deserialize_inspect<T: serde::de::DeserializeOwned>(text: &str, kind: &str) -> Result<Vec<T>> {
    serde_json::from_str(text).map_err(|error| {
        anyhow!("incomplete Docker image inventory: malformed {kind} inspect output: {error}")
    })
}

fn required_metadata(value: Option<&str>, what: &str) -> Result<String> {
    let token = value.unwrap_or("").trim();
    ensure!(
        !token.is_empty(),
        "incomplete Docker image inventory: missing metadata for {what}"
    );
    Ok(token.to_owned())
}

fn normalized_repo_tags(tags: Option<Vec<String>>, id: &str) -> Result<Vec<String>> {
    let mut normalized = Vec::new();
    for tag in tags.into_iter().flatten() {
        let trimmed = tag.trim();
        ensure!(
            !trimmed.is_empty(),
            "incomplete Docker image inventory: blank RepoTags entry for image {id}"
        );
        if trimmed != "<none>:<none>" {
            normalized.push(trimmed.to_owned());
        }
    }
    Ok(normalized)
}

fn label_ownership(labels: &BTreeMap<String, String>, key: &str, value: &str) -> Ownership {
    match labels.get(key).map(String::as_str) {
        Some(found) if found == value => Ownership::Project,
        Some(_) => Ownership::Foreign,
        None => Ownership::Unknown,
    }
}

/// Remove runner `_temp` entries older than 24 hours. This prevents large
/// one-off artifacts (such as nightly stress outputs) from sitting on disk
/// until the next job starts.
///
/// Refuses to traverse symlinked ancestors or symlinked `_temp` directories,
/// and checks canonical containment under `workspaces` before deleting.
fn reclaim_stale_runner_temps(host: &LinuxHost) -> Result<()> {
    const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
    let now = SystemTime::now();
    let workspaces_root = host.cache_root.join("workspaces");
    if !is_real_directory(&workspaces_root)? {
        return Ok(());
    }
    let canonical_workspaces = workspaces_root
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", workspaces_root.display()))?;
    for runner in &host.runners {
        let runner_dir = workspaces_root.join(&runner.name);
        if !is_real_directory(&runner_dir)? {
            continue;
        }
        let temp_dir = runner_dir.join("_temp");
        if !is_real_directory(&temp_dir)? {
            continue;
        }
        let canonical_temp = temp_dir
            .canonicalize()
            .with_context(|| format!("canonicalizing {}", temp_dir.display()))?;
        if !canonical_temp.starts_with(&canonical_workspaces) {
            tracing::warn!(
                path = %temp_dir.display(),
                "skipping runner temp directory outside workspaces root"
            );
            continue;
        }
        for entry in fs::read_dir(&temp_dir)
            .with_context(|| format!("reading runner temp directory {}", temp_dir.display()))?
        {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            let modified = metadata.modified().context("reading modification time")?;
            if now.duration_since(modified).unwrap_or_default() <= MAX_AGE {
                continue;
            }
            info!(path = %path.display(), "removing stale runner temp entry");
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
            } else {
                fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn is_real_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            tracing::warn!(path = %path.display(), "refusing to traverse symlinked CI directory");
            Ok(false)
        }
        Ok(metadata) => Ok(metadata.file_type().is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

/// The volumes no container holds, and Docker's old build cache.
fn reclaim_volumes(process: &Process, host: &LinuxHost) -> Result<()> {
    let dangling = process.capture(
        "docker",
        &[
            "volume",
            "ls",
            "--filter",
            "name=kithara-ci",
            "--filter",
            "dangling=true",
            "--format",
            "{{.Name}}",
        ],
        "list this project's unattached volumes",
    )?;
    let orphans = orphaned_volumes(&dangling, host);
    for volume in &orphans {
        process.best_effort("docker", &["volume", "rm", volume], "remove a dead volume");
    }
    info!(removed = orphans.len(), "dead project volumes removed");

    process.best_effort(
        "docker",
        &[
            "builder",
            "prune",
            "--force",
            "--filter",
            &format!(
                "until={BUILD_CACHE_AGE}",
                BUILD_CACHE_AGE = consts::BUILD_CACHE_AGE
            ),
        ],
        "prune the build cache",
    );
    Ok(())
}

fn hold_build_caches(host: &LinuxHost, target_dirs: &[PathBuf]) -> Result<()> {
    let mounts: Vec<PathBuf> = host
        .runners
        .iter()
        .flat_map(|runner| Container::mounts(host, runner))
        .filter(|mount| !mount.read_only)
        .map(|mount| PathBuf::from(mount.source))
        .filter(|source| source.is_absolute())
        .collect();
    build_cache::enforce_budget_preserving(target_dirs, host.build_cache_budget_bytes()?, &mounts)?;
    Ok(())
}

/// Directories cleanup holds to the build budget, after the store check.
///
/// Discovery follows aliases that configured path checks never see. If a
/// discovered root overlaps a compiler store, refuse before reclamation.
fn budgeted_target_dirs(host: &LinuxHost) -> Result<Vec<PathBuf>> {
    let dirs = target_dirs(host)?;
    Container::validate_eviction_roots(host, &dirs)?;
    Ok(dirs)
}

/// Collect idle compiler stores independently with the pinned image's CLI.
/// A store that fails does not stop collection of the other stores.
fn reclaim_compiler_stores(process: &Process, host: &LinuxHost, image: &str) -> Result<()> {
    every_step(compiler_stores(host)?.into_iter().map(|store| {
        let outcome = store_has_live_kache(process, &store).and_then(|live| {
            if live {
                info!(path = %store.display(), "compiler store collection deferred while kache is running");
                Ok(())
            } else {
                collect_compiler_store(process, host, image, &store)
            }
        });
        (store.display().to_string(), outcome)
    }))
}

#[derive(Deserialize)]
struct StoreMount {
    #[serde(rename = "Source")]
    source: PathBuf,
}

/// Defer maintenance while a container sharing this store runs kache.
///
/// This observation is conservative, not an admission lock: a new wrapper can
/// start after it. `SQLite` remains the final writer boundary.
fn store_has_live_kache(process: &Process, store: &Path) -> Result<bool> {
    let listed = process.capture(
        "docker",
        &["container", "ls", "--quiet", "--no-trunc"],
        "list running containers before compiler-store collection",
    )?;
    for id in listed.split_whitespace() {
        let mounts = process.capture(
            "docker",
            &["container", "inspect", "--format", "{{json .Mounts}}", id],
            "read running container cache mounts",
        )?;
        let mounts: Vec<StoreMount> =
            serde_json::from_str(&mounts).context("read compiler-store mount sources")?;
        if !mounts.iter().any(|mount| store.starts_with(&mount.source)) {
            continue;
        }
        if container_runs_kache(process, id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Read one container process table and report whether kache is running.
///
/// Request UID, PID, and COMMAND so Docker can map host `ps` rows.
/// Find COMMAND in the header. A missing header or column is an error.
fn container_runs_kache(process: &Process, id: &str) -> Result<bool> {
    let table = process.capture(
        "docker",
        &["top", id, "-eo", "uid,pid,comm"],
        "check running compiler-store clients",
    )?;
    let mut rows = table.lines().map(str::trim).filter(|line| !line.is_empty());
    let header = rows
        .next()
        .context("compiler-store client table has no header")?;
    let command = header
        .split_whitespace()
        .position(|title| title == "COMMAND")
        .context("compiler-store client table has no COMMAND column")?;
    for row in rows {
        let name = row
            .split_whitespace()
            .nth(command)
            .context("compiler-store client table row is missing the COMMAND column")?;
        if name == "kache" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_compiler_store(
    process: &Process,
    host: &LinuxHost,
    image: &str,
    store: &Path,
) -> Result<()> {
    let report = process.capture(
        "docker",
        &[
            "run",
            "--rm",
            "--init",
            "--pull=never",
            "--network=none",
            &format!("--user={user}:{user}", user = consts::JOB_USER),
            "--read-only",
            "--tmpfs=/tmp:rw,nosuid,nodev",
            "--volume",
            &format!("{}:/store:rw", store.display()),
            "--env=HOME=/tmp",
            "--env=KACHE_CONFIG=/dev/null",
            "--env=KACHE_HOST_CONFIG=/dev/null",
            "--env=KACHE_LOCAL_ONLY=1",
            "--env=KACHE_CACHE_DIR=/store",
            "--env=KACHE_RUNTIME_DIR=/tmp/kache",
            "--env=KACHE_PREFETCH_ENABLED=false",
            "--env=KACHE_AUTO_GC=0",
            "--env=KACHE_INDEX_AUTO_COMPACT=0",
            &format!("--env=KACHE_MAX_SIZE={}", host.compiler_cache_size),
            "--entrypoint=/usr/bin/ionice",
            image,
            "-c",
            "3",
            "/usr/bin/nice",
            "-n",
            "15",
            "kache",
            "gc",
        ],
        "collect the local compiler store",
    )?;
    info!(path = %store.display(), %report, "local compiler store collected");
    Ok(())
}

fn compiler_stores(host: &LinuxHost) -> Result<BTreeSet<PathBuf>> {
    let mut stores = BTreeSet::new();
    let compiler_root = host.compiler_cache_root();
    if !compiler_root.is_dir() {
        return Ok(stores);
    }
    ensure!(
        !compiler_root.is_symlink(),
        "compiler store root is a symlink: {}",
        compiler_root.display()
    );
    let root = compiler_root.canonicalize()?;
    for runner in &host.runners {
        for store in Container::compiler_store_roots(host, runner)? {
            let index = store.join("index.db");
            ensure!(
                !store.is_symlink() && !index.is_symlink(),
                "compiler store contains a symlink: {}",
                store.display()
            );
            if !index.is_file() {
                continue;
            }
            let store = store.canonicalize()?;
            ensure!(
                store.starts_with(&root),
                "compiler store is outside its owned compiler root: {}",
                store.display()
            );
            stores.insert(store);
        }
    }
    Ok(stores)
}

fn is_project_image(image: &str) -> bool {
    let repo = image.split_once(':').map_or(image, |(repo, _)| repo);
    consts::PROJECT_IMAGE_REPOSITORIES.contains(&repo)
}

/// Unattached project volumes that the current host no longer declares.
fn orphaned_volumes<'a>(listed: &'a str, host: &LinuxHost) -> Vec<&'a str> {
    let declared = host
        .runners
        .iter()
        .flat_map(|runner| Container::mounts(host, runner))
        .filter_map(|mount| {
            (Container::mount_type(&mount.source) == "volume").then_some(mount.source)
        })
        .collect::<BTreeSet<_>>();
    listed
        .lines()
        .map(str::trim)
        .filter(|volume| !volume.is_empty() && !declared.contains(*volume))
        .collect()
}

/// Locations of live build caches held to a single budget. Includes runner
/// build roots (xtask bootstrap and job builds) and scope lane slots. Also
/// includes `production/main` lane directories, target slots, bootstraps,
/// and workspace build roots until replaced. One budget keeps both layouts
/// inside one ceiling.
fn target_dirs(host: &LinuxHost) -> Result<Vec<PathBuf>> {
    let lanes = host.cache_root.join(consts::PREVIOUS_LANES);
    let mut dirs: Vec<PathBuf> = host
        .runners
        .iter()
        .flat_map(|runner| Container::configured_build_roots(host, runner))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    dirs.extend(build_cache::previous_build_roots(
        &lanes.join(consts::PREVIOUS_CACHE_ROOT),
    )?);
    dirs.extend(build_cache::build_roots(
        &host.cache_root.join("workspaces"),
    )?);
    dirs.push(lanes);
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::{fs, path::Path};

    use super::*;
    use crate::ci::process::Recording;
    #[cfg(unix)]
    use crate::ci::process::Step;

    #[test]
    fn slot_volume_trial_keeps_old_roots_in_the_budget() {
        let mut host = crate::ci::host::linux::profile::tests::host_fixture();
        let cache = tempfile::tempdir().unwrap();
        host.cache_root = cache.path().to_path_buf();
        let before = target_dirs(&host).unwrap();
        host.runners[3].build_slots_root = Some("/lane-slots".into());
        let after = target_dirs(&host).unwrap();
        assert!(before.iter().all(|root| after.contains(root)));
        assert_eq!(after.len(), before.len() + 1);
        assert!(after.contains(&Container::build_slots(&host, &host.runners[3])));
        assert!(after.contains(&Container::default_build_slots(&host, &host.runners[3])));
        assert!(after.contains(&Container::legacy_build_slots(&host, &host.runners[3])));
        for runner in &host.runners {
            let scope = Container::kache(&host, runner);
            assert!(!after.contains(&scope));
            assert!(!after.contains(&scope.join(consts::KACHE_STORE)));
        }
        host.validate().expect("separate slot volume");
        host.compiler_cache_root = Some(host.cache_root.clone());
        host.runners[3].build_slots_root = Some(host.cache_root.join("scope"));
        "target".clone_into(&mut host.runners[3].cache_scope);
        let exposed = target_dirs(&host).unwrap();
        let store = Container::compiler_store(&host, &host.runners[3]);
        assert!(exposed.iter().any(|root| store.starts_with(root)));
        assert!(host.validate().is_err());
    }

    fn keep(images: &[&str]) -> Vec<String> {
        images.iter().map(|image| (*image).to_owned()).collect()
    }

    fn project_labels() -> BTreeMap<String, String> {
        BTreeMap::from([("kithara.project".to_owned(), "kithara".to_owned())])
    }

    fn foreign_labels() -> BTreeMap<String, String> {
        BTreeMap::from([("kithara.project".to_owned(), "other".to_owned())])
    }

    fn image(id: &str, tags: &[&str], labels: BTreeMap<String, String>) -> DockerImage {
        DockerImage {
            id: id.to_owned(),
            repo_tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            labels,
        }
    }

    fn inventory_from_listed(listed: &str) -> ImageInventory {
        let images = listed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .enumerate()
            .map(|(index, tag)| DockerImage {
                id: format!("sha256:{index:04}"),
                repo_tags: vec![tag.to_owned()],
                labels: BTreeMap::new(),
            })
            .collect();
        ImageInventory {
            images,
            containers: Vec::new(),
        }
    }

    type ImageLabel<'a> = (&'a str, &'a str);
    type ImageInspectFixture<'a> = (&'a str, &'a [&'a str], &'a [ImageLabel<'a>]);

    fn image_inspect_json(images: &[ImageInspectFixture<'_>]) -> String {
        let value = images
            .iter()
            .map(|(id, tags, labels)| {
                serde_json::json!({
                    "Id": id,
                    "RepoTags": tags,
                    "Config": {
                        "Labels": labels.iter().copied().collect::<BTreeMap<_, _>>(),
                    },
                })
            })
            .collect::<Vec<_>>();
        serde_json::to_string(&value).expect("image inspect fixture")
    }

    fn rmi_targets(recorded: &Recording) -> BTreeSet<String> {
        recorded
            .steps()
            .iter()
            .filter(|step| {
                step.program == "docker" && step.args.first().is_some_and(|arg| arg == "rmi")
            })
            .map(|step| {
                assert!(
                    step.args.iter().all(|arg| arg != "-f" && arg != "--force"),
                    "docker rmi must not be forced: {:?}",
                    step.args
                );
                assert_eq!(
                    step.args.len(),
                    2,
                    "docker rmi takes only its target: {:?}",
                    step.args
                );
                step.args[1].clone()
            })
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn compiler_collection_covers_shared_stores_once_without_the_network() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        host.compiler_cache_size = "3G".into();
        let mut expected = BTreeSet::new();
        for runner in &host.runners {
            let store = Container::kache(&host, runner).join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
            expected.insert(store);
        }
        crate::testing::install_script(
            &directory.path().join("docker"),
            "#!/bin/sh\nif [ \"$1 $2\" = 'container ls' ]; then exit 0; fi\n\
             printf '%s\\n' \"$*\" >> \"$KITHARA_TEST_TRACE\"\n\
             printf '%s' '{\"success\":true}'\n",
        );
        let trace = directory.path().join("calls");
        let paths = std::env::join_paths(std::iter::once(directory.path().to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let process = Process::new(
            directory.path(),
            BTreeMap::from([
                ("PATH".into(), paths),
                ("KITHARA_TEST_TRACE".into(), trace.clone().into_os_string()),
                ("KITHARA_TEST_STDOUT".into(), "{\"success\":true}".into()),
            ]),
        );
        reclaim_compiler_stores(&process, &host, "installed:reviewed").unwrap();
        let calls = fs::read_to_string(trace).unwrap();
        assert_eq!(calls.lines().count(), expected.len());
        for store in &expected {
            assert!(calls.contains(&format!("{}:/store:rw", store.display())));
        }
        for call in calls.lines() {
            assert!(call.contains("--network=none"));
            assert!(call.contains("--pull=never"));
            assert!(call.contains("--env=KACHE_MAX_SIZE=3G"));
            assert!(call.contains("--env=KACHE_LOCAL_ONLY=1"));
            assert!(call.contains("--user=1000:1000"));
            assert!(call.contains("installed:reviewed"));
            assert!(call.ends_with("kache gc"));
            assert!(!call.contains("AWS_"));
        }

        // Docker maps each host `ps` row back to the container through a PID
        // column. A container that shares a store and runs kache defers it.
        let stores = expected
            .iter()
            .map(|store| store.canonicalize().unwrap())
            .collect::<BTreeSet<_>>();
        let live = stores.first().unwrap();
        let mounts = format!(r#"[{{"Source":"{}"}}]"#, live.display());
        let others = stores
            .iter()
            .filter(|store| *store != live)
            .map(PathBuf::from)
            .collect::<BTreeSet<PathBuf>>();
        let collected = |steps: &[Step]| -> BTreeSet<PathBuf> {
            steps
                .iter()
                .filter(|step| {
                    step.program == "docker" && step.args.first().is_some_and(|arg| arg == "run")
                })
                .filter_map(|step| {
                    step.args
                        .iter()
                        .find(|arg| arg.ends_with(":/store:rw"))
                        .map(|arg| PathBuf::from(arg.trim_end_matches(":/store:rw")))
                })
                .collect()
        };
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_reply(&["docker", "container", "ls"], "busy\nidle\n")
                .with_reply(&["docker", "container", "inspect"], &mounts)
                .with_reply(
                    &["docker", "top", "busy"],
                    "UID PID COMMAND\n0 4242 kache\n",
                )
                .with_reply(&["docker", "top", "idle"], "UID PID COMMAND\n0 4243 sh\n"),
        );
        reclaim_compiler_stores(&process, &host, "installed:reviewed").unwrap();
        let recorded = process.recorded().unwrap();
        let tops = recorded
            .steps()
            .iter()
            .filter(|step| {
                step.program == "docker" && step.args.first().is_some_and(|arg| arg == "top")
            })
            .collect::<Vec<_>>();
        assert_eq!(tops.len(), 1, "the first live client ends the search");
        assert_eq!(
            tops[0].args.iter().map(String::as_str).collect::<Vec<_>>(),
            ["top", "busy", "-eo", "uid,pid,comm"]
        );
        assert_eq!(
            collected(recorded.steps()),
            others,
            "a live kache defers its store"
        );

        // A table without a header or without a COMMAND column keeps the store.
        for (table, reason) in [
            ("", "client table has no header"),
            ("UID PID\n0 4242\n", "client table has no COMMAND column"),
        ] {
            let process = Process::recording(
                directory.path(),
                Recording::default()
                    .with_reply(&["docker", "container", "ls"], "busy\n")
                    .with_reply(&["docker", "container", "inspect"], &mounts)
                    .with_reply(&["docker", "top", "busy"], table),
            );
            let error = reclaim_compiler_stores(&process, &host, "installed:reviewed")
                .expect_err("an unreadable client table keeps the store");
            let text = format!("{error:#}");
            assert!(
                text.contains(reason) && text.contains(&live.display().to_string()),
                "{text}"
            );
            let recorded = process.recorded().unwrap();
            assert_eq!(collected(recorded.steps()), others, "{text}");
        }
    }

    /// Job room depends on the build-cache budget. A kache store that cannot be
    /// collected must not leave builds unheld, and the tick still reports it.
    /// A removed eviction leftover shows that the build-budget pass ran.
    #[cfg(unix)]
    #[test]
    fn a_compiler_store_that_fails_to_collect_leaves_the_builds_held_to_their_budget() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        for runner in &host.runners {
            fs::create_dir_all(Container::build_root(&host, runner)).unwrap();
            fs::create_dir_all(Container::build_slots(&host, runner)).unwrap();
            let store = Container::kache(&host, runner).join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
        }
        fs::create_dir_all(host.cache_root.join(consts::PREVIOUS_LANES)).unwrap();
        let leftover = Container::build_root(&host, &host.runners[0])
            .join(format!("{}lane", consts::EVICTING_PREFIX));
        fs::create_dir_all(&leftover).unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        crate::testing::install_script(
            &bin.join("docker"),
            "#!/bin/sh\nif [ \"$1\" = run ]; then exit 1; fi\n",
        );
        let paths = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let process = Process::new(directory.path(), BTreeMap::from([("PATH".into(), paths)]));

        let error = run(&process, &host, &keep(&["installed:reviewed"]))
            .expect_err("a store kache could not collect fails the tick");

        assert!(
            !leftover.exists(),
            "the builds are held to their budget after the compiler collection failed"
        );
        assert!(
            format!("{error:#}").contains("collect the local compiler stores"),
            "the failure names the step that left work undone: {error:#}"
        );
    }

    /// Each scope's store is its own: one kache cannot collect must not leave
    /// the others uncollected.
    #[cfg(unix)]
    #[test]
    fn a_store_kache_cannot_collect_leaves_the_other_stores_collected() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let stores: BTreeSet<PathBuf> = host
            .runners
            .iter()
            .map(|runner| Container::kache(&host, runner).join(consts::KACHE_STORE))
            .collect();
        assert!(stores.len() > 1, "the fixture has more than one scope");
        for store in &stores {
            fs::create_dir_all(store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
        }
        let mut stores = stores.into_iter();
        let broken = stores.next().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let trace = directory.path().join("collected");
        crate::testing::install_script(
            &bin.join("docker"),
            &format!(
                "#!/bin/sh\ncase \"$*\" in *'{}:'*) exit 1 ;; esac\nprintf '%s\\n' \"$*\" >> '{}'\n",
                broken.display(),
                trace.display()
            ),
        );
        let paths = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let process = Process::new(directory.path(), BTreeMap::from([("PATH".into(), paths)]));

        let error = reclaim_compiler_stores(&process, &host, "installed:reviewed")
            .expect_err("a store kache could not collect fails the step");

        let collected = fs::read_to_string(&trace).unwrap_or_default();
        for store in stores {
            assert!(
                collected.contains(&format!("{}:/store:rw", store.display())),
                "{} is collected after {} failed",
                store.display(),
                broken.display()
            );
        }
        assert!(
            format!("{error:#}").contains(&broken.display().to_string()),
            "the failure names the store left uncollected: {error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn compiler_collection_refuses_a_store_outside_its_cache_root() {
        let assert_refused = |directory: &Path, host: &LinuxHost, store: &Path, expected: &[u8]| {
            let process = Process::recording(directory, Recording::default());
            let error = run(&process, host, &keep(&["installed:reviewed"]))
                .expect_err("cleanup must preserve the compiler store");
            assert!(
                error.to_string().contains("overlaps build eviction root"),
                "{error:#}"
            );
            assert_eq!(
                fs::read(store.join("index.db")).unwrap().as_slice(),
                expected
            );
            assert!(process.recorded().unwrap().steps().is_empty());
        };
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        fs::create_dir_all(&host.cache_root).unwrap();
        symlink(outside.path(), host.cache_root.join(consts::KACHE_DIR)).unwrap();
        let store = Container::kache(&host, &host.runners[0]).join(consts::KACHE_STORE);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index.db"), []).unwrap();
        assert!(compiler_stores(&host).is_err());

        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let legacy = host.cache_root.join(consts::BUILD_SLOTS_DIR);
        fs::create_dir_all(&legacy).unwrap();
        let alias = directory.path().join("compiler-alias");
        symlink(&legacy, &alias).unwrap();
        host.compiler_cache_root = Some(alias);
        let store = Container::compiler_store(&host, &host.runners[0]);
        assert!(!store.exists());
        let error = host
            .validate()
            .expect_err("an ancestor alias exposes the store");
        assert!(error.to_string().contains("overlaps build eviction root"));

        let directory = tempfile::tempdir().unwrap();
        let other = directory.path().join("other");
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("ci");
        host.compiler_cache_root = Some(other.join(consts::PREVIOUS_TARGET_SLOTS));
        let store = Container::compiler_store(&host, &host.runners[0]);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index.db"), b"compiler-index").unwrap();
        fs::create_dir_all(host.cache_root.join(consts::PREVIOUS_LANES)).unwrap();
        let previous = host
            .cache_root
            .join(consts::PREVIOUS_LANES)
            .join(consts::PREVIOUS_CACHE_ROOT);
        symlink(&other, &previous).unwrap();
        let slots = previous.join(consts::PREVIOUS_TARGET_SLOTS);
        assert!(
            fs::symlink_metadata(&previous)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(slots.is_dir());
        assert!(
            !fs::symlink_metadata(&slots)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        host.validate()
            .expect("configured roots stay disjoint from the aliased store");
        assert!(
            build_cache::previous_build_roots(&previous)
                .unwrap()
                .contains(&slots)
        );
        assert!(target_dirs(&host).unwrap().contains(&slots));
        assert_refused(directory.path(), &host, &store, b"compiler-index");

        let directory = tempfile::tempdir().unwrap();
        let other = directory.path().join("other");
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("ci");
        host.compiler_cache_root = Some(other.join(consts::PREVIOUS_BOOTSTRAP));
        let store = Container::compiler_store(&host, &host.runners[0]);
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("index.db"), b"bootstrap-index").unwrap();
        fs::create_dir_all(
            other
                .join(consts::PREVIOUS_BOOTSTRAP)
                .join(&host.runners[0].cache_scope),
        )
        .unwrap();
        fs::create_dir_all(host.cache_root.join(consts::PREVIOUS_LANES)).unwrap();
        let previous = host
            .cache_root
            .join(consts::PREVIOUS_LANES)
            .join(consts::PREVIOUS_CACHE_ROOT);
        symlink(&other, &previous).unwrap();
        let bootstrap = previous
            .join(consts::PREVIOUS_BOOTSTRAP)
            .join(&host.runners[0].cache_scope);
        host.validate()
            .expect("configured roots stay disjoint from the aliased bootstrap store");
        assert!(
            build_cache::previous_build_roots(&previous)
                .unwrap()
                .contains(&bootstrap)
        );
        assert!(target_dirs(&host).unwrap().contains(&bootstrap));
        assert_refused(directory.path(), &host, &store, b"bootstrap-index");

        for aliased in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let mut host = super::super::profile::tests::host_fixture();
            host.cache_root = directory.path().join("ci");
            fs::create_dir_all(&host.cache_root).unwrap();
            host.compiler_cache_root = Some(host.cache_root.clone());
            host.runners[0].build_slots_root = Some(host.cache_root.clone());
            "main".clone_into(&mut host.runners[0].cache_scope);
            host.validate().expect("no previous explicit-slot store");
            budgeted_target_dirs(&host).expect("healthy slots without a retained store");

            let scope = host.cache_root.join("main");
            if aliased {
                let retained = directory.path().join("retained");
                fs::create_dir_all(&retained).unwrap();
                symlink(&retained, &scope).unwrap();
            }
            let store = scope.join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), b"previous-explicit-index").unwrap();
            assert!(
                Container::compiler_store_roots(&host, &host.runners[0])
                    .unwrap()
                    .contains(&store)
            );
            host.validate()
                .expect_err("retained explicit-slot store overlaps the build root");
            assert_refused(directory.path(), &host, &store, b"previous-explicit-index");
        }
    }

    #[test]
    fn collection_uses_the_declared_compiler_volume_without_a_build_cache() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("build-cache");
        host.compiler_cache_root = Some(directory.path().join("compiler-cache"));
        let mut expected = BTreeSet::new();
        for runner in &host.runners {
            let store = Container::kache(&host, runner).join(consts::KACHE_STORE);
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("index.db"), []).unwrap();
            expected.insert(store.canonicalize().unwrap());
        }

        assert_eq!(compiler_stores(&host).unwrap(), expected);
        assert!(!host.cache_root.exists());
    }

    #[test]
    fn an_idle_native_worker_keeps_declared_fixtures_and_reclaims_only_undeclared_orphans() {
        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::gitlab_fixture();
        host.cache_root = directory.path().join("cache");
        host.compiler_cache_root = Some(directory.path().join("compiler"));
        assert!(host.runners.iter().all(|runner| matches!(
            runner.target,
            super::super::profile::RunnerTarget::Gitlab { .. }
        )));
        assert!(host.runners.iter().all(|runner| {
            Container::mounts(&host, runner).iter().any(|mount| {
                mount.source == "kithara-ci-fixtures" && mount.target == "/cache/fixtures"
            })
        }));
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["docker", "volume", "ls"],
                "kithara-ci-fixtures\nkithara-ci-target-obsolete\n",
            ),
        );
        run(&process, &host, &keep(&["installed:reviewed"])).unwrap();
        host.compiler_cache_root = Some(host.cache_root.clone());
        host.runners[0].build_slots_root = Some(host.cache_root.join("scope"));
        "target".clone_into(&mut host.runners[0].cache_scope);
        let error = run(&process, &host, &keep(&["installed:reviewed"]))
            .expect_err("cleanup refuses a compiler store under build eviction");
        assert!(
            format!("{error:#}").contains("overlaps build eviction root"),
            "{error:#}"
        );
        let recorded = process.recorded().unwrap();
        let removed = recorded
            .steps()
            .iter()
            .filter(|step| {
                step.program == "docker"
                    && step.args.first().is_some_and(|arg| arg == "volume")
                    && step.args.get(1).is_some_and(|arg| arg == "rm")
            })
            .map(|step| step.args[2].as_str())
            .collect::<Vec<_>>();
        assert_eq!(removed, ["kithara-ci-target-obsolete"]);
    }

    #[test]
    fn an_undeclared_volume_no_container_holds_is_reclaimed() {
        let dangling = "kithara-ci-target\n\nkithara-ci-target-gerasim13-99\n";
        assert_eq!(
            orphaned_volumes(dangling, &super::super::profile::tests::host_fixture()),
            ["kithara-ci-target", "kithara-ci-target-gerasim13-99"],
            "unattached undeclared project volumes are named for removal"
        );
    }

    #[test]
    fn nothing_is_removed_when_every_volume_is_attached() {
        assert!(
            orphaned_volumes("", &super::super::profile::tests::host_fixture()).is_empty(),
            "an empty dangling list must not name a single volume"
        );
        assert!(
            orphaned_volumes("   \n\n", &super::super::profile::tests::host_fixture()).is_empty(),
            "whitespace is not a volume name"
        );
    }

    /// The budget covers every build directory in either layout and nothing
    /// else. It excludes Cargo and Gradle homes (downloads), checkouts, and
    /// kache's directory (its own budget). It includes previous-layout xtask
    /// bootstraps under the cache root.
    #[test]
    fn the_budget_covers_every_directory_a_job_builds_in() {
        use std::collections::BTreeSet;

        use super::super::container::tests::{mounted_at, told};
        use crate::ci::previous_layout::previous_layout;

        let mut host = crate::ci::host::linux::profile::tests::host_fixture();
        let cache = tempfile::tempdir().expect("a cache root");
        host.cache_root = cache.path().to_path_buf();
        host.runners[3].build_slots_root = Some(cache.path().join("trial-slots"));
        let layout = previous_layout().linux;
        let mut expected = BTreeSet::new();
        for runner in &host.runners {
            let slots = told(&host, runner, consts::BUILD_SLOTS_ENV);
            expected.insert(PathBuf::from(mounted_at(&host, runner, &slots)));
            let mut defaults = runner.clone();
            defaults.build_slots_root = None;
            let old_default = told(&host, &defaults, consts::BUILD_SLOTS_ENV);
            expected.insert(PathBuf::from(mounted_at(&host, &defaults, &old_default)));
            expected.insert(
                host.cache_root
                    .join(consts::BUILD_SLOTS_DIR)
                    .join(&runner.cache_scope),
            );
            let home = told(&host, runner, "CARGO_HOME");
            let checkouts = told(&host, runner, "SCCACHE_BASEDIRS");
            for mount in Container::mounts(&host, runner) {
                if mount.read_only {
                    continue;
                }
                let source = PathBuf::from(mount.source);
                let at = Path::new(mount.target);
                if source.is_absolute()
                    && at != home
                    && at != Path::new(consts::GRADLE_HOME_MOUNT)
                    && at != Path::new(consts::KACHE_MOUNT)
                    && !checkouts.starts_with(at)
                {
                    expected.insert(source.clone());
                }
                if let Ok(below) = layout.named.cache_root.strip_prefix(at) {
                    for trust in ["review", "trusted"] {
                        let bootstrap = source.join(below).join("bootstrap").join(trust);
                        fs::create_dir_all(&bootstrap).expect("a bootstrap directory");
                        expected.insert(bootstrap);
                    }
                }
            }
        }

        let checkout = host.cache_root.join("workspaces/stress/subject");
        let target = checkout.join("target-stress");
        fs::create_dir_all(&target).unwrap();
        fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        fs::write(target.join(kithara_devtools::lease::FILE), "").unwrap();
        expected.insert(target);

        let budgeted: BTreeSet<PathBuf> = target_dirs(&host)
            .expect("the budget's directories are listed")
            .into_iter()
            .collect();
        assert_eq!(budgeted, expected);
    }

    #[test]
    fn a_generation_the_fleet_no_longer_runs_is_superseded() {
        let kept = keep(&[
            "kithara-ci:linux-20260806d",
            "kithara-ci-runner:linux-20260806d",
            "kithara-ci-android:linux-20260806c",
            "kithara-ci-android-runner:linux-20260806c",
        ]);
        assert_eq!(
            select_removals(&inventory_from_listed(consts::LISTED), &kept),
            ["kithara-ci:linux-20260729"]
        );
    }

    /// The emulator lane runs its own image generation. Keeping only one tag
    /// would delete the image used by half the fleet.
    #[test]
    fn a_lane_on_an_older_tag_than_the_others_keeps_its_image() {
        let kept = keep(&[
            "kithara-ci:linux-20260806d",
            "kithara-ci-runner:linux-20260806d",
            "kithara-ci-android:linux-20260806c",
            "kithara-ci-android-runner:linux-20260806c",
        ]);
        assert!(
            !select_removals(&inventory_from_listed(consts::LISTED), &kept)
                .iter()
                .any(|image| image == "kithara-ci-android:linux-20260806c")
        );
    }

    /// The pins move with the repository and the timer does not, so cleanup is
    /// told what is installed. Were it told only what is pinned, the newer
    /// tag would name the running fleet's image as superseded.
    #[test]
    fn an_image_the_fleet_runs_survives_a_pin_it_has_not_been_given() {
        let bumped = keep(&[
            "kithara-ci:linux-20260810a",
            "kithara-ci-runner:linux-20260810a",
        ]);
        assert!(
            select_removals(&inventory_from_listed(consts::LISTED), &bumped)
                .iter()
                .any(|image| image == "kithara-ci-runner:linux-20260806d")
        );

        let installed = keep(&["kithara-ci-runner:linux-20260806d"]);
        assert!(
            !select_removals(&inventory_from_listed(consts::LISTED), &installed)
                .iter()
                .any(|image| image == "kithara-ci-runner:linux-20260806d")
        );
    }

    #[test]
    fn post_provision_reclaim_removes_superseded_and_owned_untagged_images_without_prune() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let images = [
            (
                "sha256:old",
                &["kithara-ci:linux-old"][..],
                &[("kithara.project", "kithara")][..],
            ),
            (
                "sha256:new",
                &["kithara-ci:linux-new"][..],
                &[("kithara.project", "kithara")][..],
            ),
            (
                "sha256:cache",
                &[consts::CACHE_SERVICE_IMAGE][..],
                &[("kithara.project", "kithara")][..],
            ),
            (
                "sha256:foreign",
                &["comfyui:0.46.0"][..],
                &[("kithara.project", "other")][..],
            ),
            (
                "sha256:owned-untagged",
                &[][..],
                &[("kithara.project", "kithara")][..],
            ),
            ("sha256:unknown-untagged", &["<none>:<none>"][..], &[][..]),
        ];
        let ids = images
            .iter()
            .map(|(id, _, _)| *id)
            .collect::<Vec<_>>()
            .join("\n");
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_reply(&["docker", "image", "ls"], &format!("{ids}\n"))
                .with_reply(
                    &["docker", "image", "inspect"],
                    &image_inspect_json(&images),
                )
                .with_reply(&["docker", "container", "ls"], "")
                .with_reply(&["docker", "container", "inspect"], "[]"),
        );

        reclaim_docker_after_provision(&process, &host, &keep(&["kithara-ci:linux-new"])).unwrap();

        let recorded = process.recorded().unwrap();
        let removed = rmi_targets(&recorded);
        assert_eq!(
            removed,
            BTreeSet::from([
                "kithara-ci:linux-old".to_owned(),
                "sha256:owned-untagged".to_owned(),
            ])
        );
        for kept in [
            "kithara-ci:linux-new",
            consts::CACHE_SERVICE_IMAGE,
            "comfyui:0.46.0",
            "sha256:unknown-untagged",
        ] {
            assert!(!removed.contains(kept), "{kept} was removed");
        }
        assert!(!recorded.steps().iter().any(|step| {
            step.program == "docker"
                && step.args.first().is_some_and(|arg| arg == "image")
                && step.args.get(1).is_some_and(|arg| arg == "prune")
        }));
        assert!(recorded.steps().iter().any(|step| {
            step.program == "docker"
                && step.args.first().is_some_and(|arg| arg == "builder")
                && step.args.get(1).is_some_and(|arg| arg == "prune")
        }));
    }

    #[test]
    fn idle_cache_service_image_is_retained_without_containers() {
        let alias = "kithara-ci-cache:alias";
        let superseded = "kithara-ci:linux-old";
        let inventory = ImageInventory {
            images: vec![
                image(
                    "sha256:cache",
                    &[consts::CACHE_SERVICE_IMAGE, alias],
                    project_labels(),
                ),
                image("sha256:old", &[superseded], project_labels()),
            ],
            containers: Vec::new(),
        };
        for kept in [keep(&[]), keep(&[consts::CACHE_SERVICE_IMAGE])] {
            assert_eq!(select_removals(&inventory, &kept), [superseded]);
        }
    }

    #[test]
    fn unused_untagged_project_image_is_selected_for_reclamation() {
        let inventory = ImageInventory {
            images: vec![
                image("sha256:owned-untagged", &[], project_labels()),
                image("sha256:unknown-untagged", &[], BTreeMap::new()),
                image("sha256:foreign-untagged", &[], foreign_labels()),
            ],
            containers: Vec::new(),
        };
        assert_eq!(select_removals(&inventory, &[]), ["sha256:owned-untagged"]);
    }

    #[test]
    fn foreign_used_ambiguous_and_retained_identical_images_are_preserved() {
        let inventory = ImageInventory {
            images: vec![
                image("sha256:foreign-untagged", &[], foreign_labels()),
                image("sha256:unknown-untagged", &[], BTreeMap::new()),
                image("sha256:owned-untagged-used", &[], project_labels()),
                image(
                    "sha256:tagged-by-id",
                    &["kithara-ci:by-id"],
                    project_labels(),
                ),
                image(
                    "sha256:tagged-by-ref",
                    &["kithara-ci:by-ref"],
                    project_labels(),
                ),
                image(
                    "sha256:retained",
                    &["kithara-ci:linux-old", "kithara-ci:linux-latest"],
                    project_labels(),
                ),
                image(
                    "sha256:ambiguous",
                    &["kithara-ci:linux-old", "other-stack:1.0"],
                    project_labels(),
                ),
                image(
                    "sha256:foreign-tagged",
                    &["kithara-ci:labeled-foreign"],
                    foreign_labels(),
                ),
                image(
                    "sha256:third-party-prefix",
                    &["kithara-ci-tools/vendor:latest"],
                    BTreeMap::new(),
                ),
                image(
                    "sha256:stale",
                    &["kithara-ci:linux-stale"],
                    project_labels(),
                ),
            ],
            containers: vec![
                ContainerReference {
                    image_id: "sha256:owned-untagged-used".to_owned(),
                    image_ref: None,
                },
                ContainerReference {
                    image_id: "sha256:tagged-by-id".to_owned(),
                    image_ref: None,
                },
                ContainerReference {
                    image_id: "sha256:not-the-image".to_owned(),
                    image_ref: Some("kithara-ci:by-ref".to_owned()),
                },
            ],
        };
        assert_eq!(
            select_removals(&inventory, &keep(&["kithara-ci:linux-latest"])),
            ["kithara-ci:linux-stale"]
        );
    }

    #[test]
    fn incomplete_inventory_fails_distinctly_and_issues_no_removals() {
        let directory = tempfile::tempdir().unwrap();
        let cases = [
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "sha256:one\n")
                    .with_reply(&["docker", "image", "inspect"], "not-json"),
                "malformed image inspect output",
            ),
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "sha256:missing\n")
                    .with_reply(
                        &["docker", "image", "inspect"],
                        r#"[{"Id":"sha256:other","RepoTags":[],"Config":{"Labels":{}}}]"#,
                    ),
                "missing metadata for image sha256:missing",
            ),
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "sha256:missing-tags\n")
                    .with_reply(
                        &["docker", "image", "inspect"],
                        r#"[{"Id":"sha256:missing-tags","Config":{"Labels":{"kithara.project":"kithara"}}}]"#,
                    ),
                "missing RepoTags for image sha256:missing-tags",
            ),
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "sha256:bad-tags\n")
                    .with_reply(
                        &["docker", "image", "inspect"],
                        r#"[{"Id":"sha256:bad-tags","RepoTags":"not-an-array","Config":{"Labels":{"kithara.project":"kithara"}}}]"#,
                    ),
                "malformed image inspect output",
            ),
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "sha256:blank-tag\n")
                    .with_reply(
                        &["docker", "image", "inspect"],
                        r#"[{"Id":"sha256:blank-tag","RepoTags":[""],"Config":{"Labels":{"kithara.project":"kithara"}}}]"#,
                    ),
                "blank RepoTags entry for image sha256:blank-tag",
            ),
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "")
                    .with_reply(&["docker", "container", "ls"], "cid\n")
                    .with_reply(&["docker", "container", "inspect"], "not-json"),
                "malformed container inspect output",
            ),
            (
                Recording::default()
                    .with_reply(&["docker", "image", "ls"], "")
                    .with_reply(&["docker", "container", "ls"], "cid-missing\n")
                    .with_reply(
                        &["docker", "container", "inspect"],
                        r#"[{"Id":"other","Image":"sha256:img","Config":{"Image":"kithara-ci:linux"}}]"#,
                    ),
                "missing metadata for container cid-missing",
            ),
        ];
        for (recording, detail) in cases {
            let process = Process::recording(directory.path(), recording);
            let error = reclaim_images(&process, &keep(&[])).expect_err(detail);
            let message = format!("{error:#}");
            assert!(
                message.contains("incomplete Docker image inventory"),
                "{message}"
            );
            assert!(message.contains(detail), "{message}");
            assert!(
                rmi_targets(&process.recorded().expect("recording")).is_empty(),
                "{detail} issued removals"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_runner_temp_is_rejected_without_deleting_target() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let runner_name = host.runners[0].name.clone();
        let runner_dir = host.cache_root.join("workspaces").join(&runner_name);
        fs::create_dir_all(&runner_dir).unwrap();

        let outside_target = directory.path().join("outside-target");
        fs::create_dir_all(&outside_target).unwrap();
        let outside_file = outside_target.join("keep-me.txt");
        fs::write(&outside_file, "important").unwrap();
        let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        fs::File::open(&outside_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_days_ago))
            .unwrap();

        symlink(&outside_target, runner_dir.join("_temp")).unwrap();

        reclaim_stale_runner_temps(&host).unwrap();

        assert!(outside_file.exists());
    }

    #[test]
    fn stale_runner_temp_entries_older_than_a_day_are_reclaimed() {
        let directory = tempfile::tempdir().unwrap();
        let mut host = super::super::profile::tests::host_fixture();
        host.cache_root = directory.path().join("cache");
        let runner_name = host.runners[0].name.clone();
        let temp_dir = host
            .cache_root
            .join("workspaces")
            .join(&runner_name)
            .join("_temp");
        let stale_dir = temp_dir.join("kithara-stress");
        let fresh_dir = temp_dir.join("active-job");
        let stale_file = temp_dir.join("stale.sh");
        fs::create_dir_all(&stale_dir).unwrap();
        fs::create_dir_all(&fresh_dir).unwrap();
        fs::write(&stale_file, "").unwrap();

        let two_days_ago = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        fs::File::open(&stale_dir)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_days_ago))
            .unwrap();
        fs::File::open(&stale_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(two_days_ago))
            .unwrap();

        reclaim_stale_runner_temps(&host).unwrap();

        assert!(!stale_dir.exists());
        assert!(!stale_file.exists());
        assert!(fresh_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn unforced_removal_lets_docker_veto_newly_used_image_and_failed_inventory_stops_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let paths = std::env::join_paths(std::iter::once(bin.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();

        let failed = directory.path().join("failed-inventory");
        crate::testing::install_script(
            &bin.join("docker"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = container ] && [ \"$2\" = ls ]; then exit 1; fi\nexit 0\n",
                failed.display()
            ),
        );
        let process = Process::new(
            directory.path(),
            BTreeMap::from([("PATH".into(), paths.clone())]),
        );
        let error = reclaim_images(&process, &keep(&[])).expect_err("container listing failed");
        let message = format!("{error:#}");
        assert!(
            message.contains("incomplete Docker image inventory"),
            "{message}"
        );
        let traced = fs::read_to_string(&failed).unwrap_or_default();
        assert!(
            !traced
                .lines()
                .any(|line| line.split_whitespace().next() == Some("rmi")),
            "failed inventory recorded removals: {traced}"
        );

        let veto = directory.path().join("veto");
        let inspect = directory.path().join("inspect.json");
        fs::write(
            &inspect,
            r#"[{"Id":"sha256:old","RepoTags":["kithara-ci:linux-old"],"Config":{"Labels":{"kithara.project":"kithara"}}}]"#,
        )
        .unwrap();
        crate::testing::install_script(
            &bin.join("docker"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$1:$2\" in\n  image:ls)\n    printf '%s\\n' 'sha256:old'\n    ;;\n  image:inspect)\n    cat '{}'\n    ;;\n  rmi:*)\n    exit 1\n    ;;\nesac\nexit 0\n",
                veto.display(),
                inspect.display()
            ),
        );
        let process = Process::new(directory.path(), BTreeMap::from([("PATH".into(), paths)]));
        reclaim_images(&process, &keep(&[])).expect("docker may refuse rmi without forcing it");
        let traced = fs::read_to_string(&veto).unwrap();
        let rmi: Vec<_> = traced
            .lines()
            .filter(|line| line.split_whitespace().next() == Some("rmi"))
            .collect();
        assert_eq!(rmi, ["rmi kithara-ci:linux-old"]);
        assert!(rmi.iter().all(|line| {
            !line
                .split_whitespace()
                .any(|arg| arg == "-f" || arg == "--force")
        }));
    }

    #[test]
    fn explicit_null_repo_tags_reclaims_only_proven_owned_untagged_images() {
        let directory = tempfile::tempdir().unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_reply(
                    &["docker", "image", "ls"],
                    "sha256:owned-null\nsha256:unknown-null\n",
                )
                .with_reply(
                    &["docker", "image", "inspect"],
                    r#"[{"Id":"sha256:owned-null","RepoTags":null,"Config":{"Labels":{"kithara.project":"kithara"}}},{"Id":"sha256:unknown-null","RepoTags":null,"Config":{"Labels":{}}}]"#,
                )
                .with_reply(&["docker", "container", "ls"], ""),
        );

        reclaim_images(&process, &keep(&[])).unwrap();

        let recorded = process.recorded().unwrap();
        assert_eq!(
            rmi_targets(&recorded),
            BTreeSet::from(["sha256:owned-null".to_owned()])
        );
    }
}
