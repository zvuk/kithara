use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use kithara_devtools::{
    cargo, lease,
    lock::{FileLock, Wait},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tracing::info;

use super::{current_client_environment, require_success};
use crate::{
    child::{self, Cancel},
    ci::{
        build_dir::{invalidate_settled_record, snapshot_provenance},
        environment::CacheTrust,
    },
    consts,
    digest::file_sha256,
};

struct Snapshot;

impl Snapshot {
    const SCHEMA: &str = "kithara-target-snapshot-v8";
    const PREFIX: &str = "target-snapshots";
    /// Local provenance, established only by restore or successful publication.
    const MARKER: &str = ".kithara-target-snapshot";
    /// Archive stamps stay pending until extraction succeeds.
    const PROVENANCE: &str = "snapshot-sources.pending.tsv";
    /// A target stays untrusted until restore clears this marker.
    const RESTORING: &str = ".kithara-target-snapshot.restoring";

    fn object(fingerprint: &str, checksum: &str) -> String {
        format!("{}/{fingerprint}/{checksum}.tar", Self::PREFIX)
    }
}

/// Dependency sources normally fetched from the internet. Unlike target
/// snapshots, `Cargo.lock` alone keys this layer across toolchains, flags,
/// lanes, checkouts, and platforms. Each scope's default branch publishes it to
/// the scope bucket for branches to read.
struct Sources;

impl Sources {
    const SCHEMA: &str = "kithara-source-snapshot-v3";
    const PREFIX: &str = "source-snapshots";
    /// Records which layer a `CARGO_HOME` already carries, so a job that
    /// already has it neither downloads it again nor unpacks over a live one.
    const MARKER: &str = ".kithara-source-snapshot";
    /// Cargo download and garbage-collection operations take this lock exclusively.
    const LOCK: &str = ".package-cache";
    const REGISTRY_PATHS: [&str; 3] = ["registry/cache", "registry/index", "registry/src"];
    const GIT_PATHS: [&str; 2] = ["git/db", "git/checkouts"];

    fn object(fingerprint: &str, checksum: &str) -> String {
        format!("{}/{fingerprint}/{checksum}.tar", Self::PREFIX)
    }
}

#[derive(Debug, Args)]
pub(super) struct SnapshotArgs {
    #[command(subcommand)]
    command: SnapshotCommand,
}

#[derive(Debug, Subcommand)]
enum SnapshotCommand {
    /// Print the target snapshot key for this lane and toolchain.
    Fingerprint {
        #[arg(long)]
        lane: String,
        #[arg(long)]
        profile: String,
        #[arg(long, default_value = "host")]
        target: String,
    },
    /// Restore an immutable snapshot into an empty private target directory.
    Restore {
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        fingerprint: String,
    },
    /// Publish an immutable target snapshot in this job's cache scope.
    Publish {
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        fingerprint: String,
    },
    /// Publish this checkout's locked sources with supervised cancellation.
    PublishSources {
        #[arg(long)]
        cargo_home: PathBuf,
        #[arg(long)]
        build: PathBuf,
        #[arg(long)]
        rc: PathBuf,
    },
}

pub(super) fn run(args: &SnapshotArgs) -> Result<()> {
    match &args.command {
        SnapshotCommand::Fingerprint {
            lane,
            profile,
            target,
        } => {
            let cargo_home = env::var_os("CARGO_HOME").map_or_else(PathBuf::new, PathBuf::from);
            println!(
                "{}",
                fingerprint(
                    lane,
                    profile,
                    target,
                    Path::new("."),
                    &cargo_home,
                    CacheTrust::from_environment()?,
                )?
            );
            Ok(())
        }
        SnapshotCommand::Restore {
            target,
            fingerprint,
        } => restore(target, fingerprint, Path::new("rc")).map(|_| ()),
        SnapshotCommand::Publish {
            target,
            fingerprint,
        } => publish(target, fingerprint, Path::new("rc"), &env::current_dir()?),
        SnapshotCommand::PublishSources {
            cargo_home,
            build,
            rc,
        } => {
            let cancel = Cancel::install()?;
            publish_sources(&env::current_dir()?, cargo_home, build, rc, &cancel)
        }
    }
}

pub(crate) fn restore_for_lane(
    key: &str,
    target: &Path,
    root: &Path,
    cargo_home: &Path,
    rc: &Path,
) -> Result<Option<String>> {
    ensure!(
        !restore_in_progress(target)?,
        "incomplete target restore needs an acquired lane slot"
    );
    let fingerprint = fingerprint(
        key,
        "cargo",
        "host",
        root,
        cargo_home,
        CacheTrust::from_environment()?,
    )?;
    if target.is_dir() {
        require_target(target, false)?;
        if !target_is_empty(target)? {
            if read_marker(target, Snapshot::MARKER)?.as_deref() != Some(fingerprint.as_str()) {
                match fs::remove_file(target.join(Snapshot::MARKER)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).context("invalidate retained target provenance");
                    }
                }
                info!(path = %target.display(), "retained target has no matching provenance; snapshot publication disabled");
                return Ok(None);
            }
            info!(path = %target.display(), "retained target matches snapshot identity");
            let published = Client::load(rc)?
                .latest(Snapshot::PREFIX, &fingerprint)?
                .is_some();
            return Ok(snapshot_to_publish(fingerprint, published));
        }
    }
    let restored = restore(target, &fingerprint, rc)?;
    Ok(snapshot_to_publish(fingerprint, restored))
}

fn snapshot_to_publish(fingerprint: String, restored: bool) -> Option<String> {
    (!restored).then_some(fingerprint)
}

pub(crate) fn publish_for_lane(
    target: &Path,
    fingerprint: &str,
    rc: &Path,
    checkout: &Path,
) -> Result<()> {
    publish(target, fingerprint, rc, checkout)?;
    write_marker(target, Snapshot::MARKER, fingerprint)
}

/// What a restore found. Three outcomes used to share one warning, making a
/// missing `Cargo.lock` object look like an unreachable cache.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Restored {
    /// The home already carries this fingerprint; nothing to do.
    AlreadyPresent,
    /// No object exists under this key. The ordinary case on a changed
    /// `Cargo.lock`, and not a failure.
    Absent,
    /// The layer was downloaded and unpacked.
    Layer(String),
}

/// Fill `cargo_home` with the dependency sources this `Cargo.lock` names, so
/// the job compiles instead of fetching.
pub(crate) fn restore_sources(
    root: &Path,
    cargo_home: &Path,
    build: &Path,
    rc: &Path,
) -> Result<Restored> {
    let fingerprint = sources_fingerprint(root)?;
    fs::create_dir_all(cargo_home)?;
    {
        let _sources = lock_sources(cargo_home, None)?;
        if read_marker(cargo_home, Sources::MARKER)?.as_deref() == Some(fingerprint.as_str()) {
            return Ok(Restored::AlreadyPresent);
        }
    }
    let client = Client::load(rc)?;
    let Some(object) = client.latest(Sources::PREFIX, &fingerprint)? else {
        return Ok(Restored::Absent);
    };
    let expected = checksum_of(&object)?;
    let archive = staged_archive(build)?;
    client.copy_from(&object, archive.path())?;
    ensure!(
        file_sha256(archive.path())? == expected,
        "source snapshot checksum mismatch"
    );
    verify_archive(archive.path(), ArchiveKind::Sources)?;
    fs::create_dir_all(cargo_home)
        .with_context(|| format!("create cargo home {}", cargo_home.display()))?;
    let _sources = lock_sources(cargo_home, None)?;
    run_command(
        Command::new("tar")
            .args(["--extract", "--zstd", keep_existing()?, "--file"])
            .arg(archive.path())
            .arg("--directory")
            .arg(cargo_home),
        "restore source snapshot",
    )?;
    write_marker(cargo_home, Sources::MARKER, &fingerprint)?;
    info!(%fingerprint, object, "restored dependency sources");
    Ok(Restored::Layer(object))
}

/// Publish all locked dependency sources into this job's own scope's bucket.
fn publish_sources(
    root: &Path,
    cargo_home: &Path,
    build: &Path,
    rc: &Path,
    cancel: &Cancel,
) -> Result<()> {
    child::check(Some(cancel))?;
    let _build = lease::hold(build).context("hold source publication scratch")?;
    let client = Client::load(rc)?;
    let fingerprint = sources_fingerprint(root)?;
    if let Some(object) = client.latest(Sources::PREFIX, &fingerprint)? {
        info!(%fingerprint, object, "dependency sources already published");
        return Ok(());
    }
    let isolated = cargo::isolated_git_home(cargo_home, || {
        child::check(Some(cancel))
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::Interrupted, error))
    })?;
    let fetched = child::output(
        Command::new("cargo")
            .args(["fetch", "--locked", "--manifest-path", "Cargo.toml"])
            .current_dir(root)
            .env("CARGO_HOME", isolated.path())
            .env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never"),
        Some(cancel),
        None,
    )?;
    require_success(&fetched, "fetch locked dependency sources")?;
    isolated.materialize(|command| child::output(command, Some(cancel), None))?;
    let archive = staged_archive(build)?;
    {
        let _sources = lock_sources(cargo_home, Some(cancel))?;
        let present: Vec<&str> = Sources::REGISTRY_PATHS
            .into_iter()
            .filter(|path| cargo_home.join(path).is_dir())
            .collect();
        let git: Vec<&str> = Sources::GIT_PATHS
            .into_iter()
            .filter(|path| isolated.path().join(path).is_dir())
            .collect();
        ensure!(
            !present.is_empty() || !git.is_empty(),
            "cargo home carries no sources to publish"
        );
        let mut command = Command::new("tar");
        command
            .arg("--create")
            .args(zstd_create_args()?)
            .arg("--file")
            .arg(archive.path())
            .arg("-C")
            .arg(cargo_home);
        for path in present {
            command.arg(path);
        }
        command.arg("-C").arg(isolated.path());
        for path in git {
            command.arg(path);
        }
        let archived = child::output(&mut command, Some(cancel), None)?;
        require_success(&archived, "archive source snapshot")?;
    }
    drop(isolated);
    let checksum = file_sha256(archive.path())?;
    let object = Sources::object(&fingerprint, &checksum);
    child::check(Some(cancel))?;
    if client.exists(&object)? {
        info!(%fingerprint, %checksum, "source snapshot already exists");
        return Ok(());
    }
    client.copy(archive.path(), &object)?;
    info!(%fingerprint, %checksum, "published dependency sources");
    Ok(())
}

/// Invalidate local source presence while holding Cargo's download lock.
pub(crate) fn invalidate_sources(cargo_home: &Path) -> Result<()> {
    match fs::remove_file(cargo_home.join(Sources::MARKER)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("invalidate dependency source snapshot marker"),
    }
}

/// Freezes Cargo source mutations while allowing compiler readers to continue.
fn lock_sources(cargo_home: &Path, cancel: Option<&Cancel>) -> Result<FileLock> {
    let path = cargo_home.join(Sources::LOCK);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open Cargo source lock {}", path.display()))?;
    FileLock::exclusive_with_check(
        file,
        &Wait {
            subject: "Cargo dependency source cache",
            holder: "dependency source snapshot",
        },
        || {
            child::check(cancel)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::Interrupted, error))
        },
    )
    .with_context(|| format!("lock Cargo sources at {}", cargo_home.display()))
}

/// The extraction flag that leaves a file already on disk alone.
///
/// Registry entries are content-named, so existing files already hold valid
/// bytes. Keeping them stays safe beside concurrent compilers sharing the
/// locked Cargo home. BSD tar rejects `--skip-old-files`, while GNU tar treats
/// `--keep-old-files` as an error on collisions.
fn is_gnu_tar() -> Result<bool> {
    let version = Command::new("tar")
        .arg("--version")
        .output()
        .context("read tar version")?;
    Ok(version.stdout.starts_with(b"tar (GNU tar)"))
}

fn keep_existing() -> Result<&'static str> {
    Ok(if is_gnu_tar()? {
        "--skip-old-files"
    } else {
        "--keep-old-files"
    })
}

fn zstd_create_args() -> Result<&'static [&'static str]> {
    Ok(zstd_create_args_for(is_gnu_tar()?))
}

const fn zstd_create_args_for(is_gnu: bool) -> &'static [&'static str] {
    if is_gnu {
        &["-I", "zstd -T0 -1"]
    } else {
        &[
            "--zstd",
            "--options",
            "zstd:threads=0,zstd:compression-level=1",
        ]
    }
}

/// The lock file is the whole key. It names every crate version and every git
/// revision the build can reach, and nothing else about the job changes what
/// those bytes are.
fn sources_fingerprint(root: &Path) -> Result<String> {
    let lock = root.join("Cargo.lock");
    let bytes = fs::read(&lock).with_context(|| format!("read {}", lock.display()))?;
    let mut hash = Sha256::new();
    for value in [Sources::SCHEMA.as_bytes(), &bytes] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    Ok(hex::encode(hash.finalize()))
}

fn read_marker(directory: &Path, name: &str) -> Result<Option<String>> {
    let marker = directory.join(name);
    if !marker.is_file() {
        return Ok(None);
    }
    let value = fs::read_to_string(&marker)
        .with_context(|| format!("read {}", marker.display()))?
        .trim()
        .to_owned();
    Ok(Some(value))
}

fn write_marker(directory: &Path, name: &str, fingerprint: &str) -> Result<()> {
    let marker = directory.join(name);
    fs::write(&marker, fingerprint).with_context(|| format!("write {}", marker.display()))
}

/// The object name carries the checksum its bytes must have, which is what
/// makes a published snapshot immutable rather than only named.
fn checksum_of(object: &str) -> Result<&str> {
    object
        .rsplit_once('/')
        .and_then(|(_, name)| name.strip_suffix(".tar"))
        .context("snapshot object has no checksum name")
}

fn fingerprint(
    lane: &str,
    profile: &str,
    target: &str,
    root: &Path,
    cargo_home: &Path,
    trust: CacheTrust,
) -> Result<String> {
    validate_component(lane, "lane")?;
    validate_component(profile, "profile")?;
    validate_component(target, "target")?;
    let rustc = Command::new("rustc")
        .arg("-vV")
        .output()
        .context("read Rust toolchain identity")?;
    require_success(&rustc, "read Rust toolchain identity")?;
    let rustflags = env::var("RUSTFLAGS").unwrap_or_default();
    let encoded_rustflags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let mut hash = Sha256::new();
    for key in [
        "CC",
        "CXX",
        "AR",
        "CFLAGS",
        "CXXFLAGS",
        "CPPFLAGS",
        "LDFLAGS",
        "SDKROOT",
        "MACOSX_DEPLOYMENT_TARGET",
        "IPHONEOS_DEPLOYMENT_TARGET",
        "CARGO_BUILD_TARGET",
    ] {
        let value = env::var_os(key).unwrap_or_default();
        hash.update((key.len() as u64).to_le_bytes());
        hash.update(key.as_bytes());
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_encoded_bytes());
    }
    #[cfg(target_os = "macos")]
    for (program, args, label) in [
        (
            "xcodebuild",
            ["-version"].as_slice(),
            "read Xcode build identity",
        ),
        (
            "xcrun",
            ["--sdk", "macosx", "--show-sdk-build-version"].as_slice(),
            "read Apple SDK build identity",
        ),
        (
            "xcrun",
            ["--sdk", "iphonesimulator", "--show-sdk-build-version"].as_slice(),
            "read iOS Simulator SDK build identity",
        ),
    ] {
        let output = Command::new(program).args(args).output().context(label)?;
        require_success(&output, label)?;
        hash.update((output.stdout.len() as u64).to_le_bytes());
        hash.update(output.stdout);
    }

    for value in [
        Snapshot::SCHEMA.as_bytes(),
        trust.as_str().as_bytes(),
        lane.as_bytes(),
        profile.as_bytes(),
        target.as_bytes(),
        &rustc.stdout,
        rustflags.as_bytes(),
        encoded_rustflags.as_bytes(),
        root.as_os_str().as_encoded_bytes(),
        cargo_home.as_os_str().as_encoded_bytes(),
    ] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    let pins = fs::read_to_string(root.join(".config/ci-pins.toml"))
        .context("read snapshot build pins")?;
    let pins: BTreeMap<String, toml::Value> =
        toml::from_str(&pins).context("parse snapshot build pins")?;
    let build_pins = build_pins(pins)?;
    let bytes = toml::to_string(&build_pins).context("encode snapshot build pins")?;
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes.as_bytes());
    let path = "Cargo.lock";
    let bytes = fs::read(root.join(path)).with_context(|| format!("read snapshot input {path}"))?;
    hash.update((path.len() as u64).to_le_bytes());
    hash.update(path.as_bytes());
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);

    Ok(hex::encode(hash.finalize()))
}

/// Select build inputs within mixed host and tool installation lists.
fn build_pins(pins: BTreeMap<String, toml::Value>) -> Result<BTreeMap<String, toml::Value>> {
    let mut selected = BTreeMap::new();
    for (key, mut value) in pins {
        let keep = match key.as_str() {
            "brew_formulae" => {
                let names: Vec<String> =
                    value.try_into().context("read snapshot build formulae")?;
                let names: Vec<_> = names
                    .into_iter()
                    .filter(|name| {
                        matches!(
                            name.split('@').next(),
                            Some("cmake" | "ffmpeg" | "mac" | "pkg-config" | "node" | "openjdk")
                        )
                    })
                    .collect();
                if names.is_empty() {
                    continue;
                }
                value = toml::Value::try_from(names)?;
                true
            }
            "cargo_tools" => {
                let tools = value.as_table_mut().context("read snapshot build tools")?;
                tools.retain(|name, _| {
                    matches!(
                        name,
                        "cargo-ndk"
                            | "cargo-fuzz"
                            | "cargo-hack"
                            | "cargo-llvm-cov"
                            | "trunk"
                            | "wasm-bindgen-cli"
                            | "wasm-pack"
                            | "wasm-slim"
                    )
                });
                !tools.is_empty()
            }
            _ => build_pin(&key),
        };
        if keep {
            selected.insert(key, value);
        }
    }
    Ok(selected)
}

/// Keep compiler, native dependency, and target SDK identities. Cache clients,
/// runner services, and source scanners cannot change a Cargo build artifact.
fn build_pin(key: &str) -> bool {
    matches!(
        key,
        "nightly_toolchain"
            | "stable_toolchain"
            | "msrv_toolchain"
            | "linux_base_digest"
            | "macos_guest_build"
            | "libdrm_version"
            | "mesa_vulkan_drivers_version"
            | "android_build_tools_version"
            | "android_ndk_version"
            | "android_platform_version"
            | "windows_eval_iso_sha256"
    ) || [
        "llvm_",
        "cmake_",
        "rtsan_",
        "monkeys_audio_",
        "ffmpeg_",
        "binaryen_",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}

fn publish(target: &Path, fingerprint: &str, rc: &Path, checkout: &Path) -> Result<()> {
    validate_fingerprint(fingerprint)?;
    require_target(target, false)?;
    ensure!(
        !restore_in_progress(target)?,
        "cannot publish an incomplete target restore"
    );
    let provenance = tempfile::TempPath::try_from_path(target.join(Snapshot::PROVENANCE))?;
    match fs::remove_file(&provenance) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("remove stale publisher source provenance"),
    }
    snapshot_provenance(checkout, target, &provenance)?;
    let archive = staged_archive(target)?;
    let mut staged = OsString::from("--exclude=");
    staged.push(
        archive
            .path()
            .file_name()
            .context("a staged archive has a file name")?,
    );
    let mut command = Command::new("tar");
    command
        .args(["--create", "--format=pax"])
        .args(zstd_create_args()?)
        .arg("--file")
        .arg(archive.path())
        .arg(staged)
        .arg(format!("--exclude={}", lease::FILE))
        .arg(format!(
            "--exclude={heartbeat}",
            heartbeat = lease::HEARTBEAT
        ))
        .arg(format!("--exclude={}", consts::SOURCES_RECORD))
        .arg(format!("--exclude={}", consts::SNAPSHOT_SOURCES))
        .arg(format!("--exclude={}", consts::IOS_BUILD_RETENTION_MARKER))
        .arg(format!("--exclude={}", consts::CARGO_TIMINGS_DIR))
        .arg(format!("--exclude={}", Snapshot::MARKER))
        .arg(format!("--exclude={}", Snapshot::RESTORING))
        .arg("--directory")
        .arg(target)
        .arg(".");
    run_command(&mut command, "archive target snapshot")?;
    let checksum = file_sha256(archive.path())?;
    let object = Snapshot::object(fingerprint, &checksum);
    let client = Client::load(rc)?;
    if client.exists(&object)? {
        info!(%fingerprint, %checksum, "target snapshot already exists");
        return Ok(());
    }
    client.copy(archive.path(), &object)?;
    info!(%fingerprint, %checksum, "published immutable target snapshot");
    Ok(())
}

fn restore(target: &Path, fingerprint: &str, rc: &Path) -> Result<bool> {
    validate_fingerprint(fingerprint)?;
    require_target(target, true)?;
    let client = Client::load(rc)?;
    let Some(object) = client.latest(Snapshot::PREFIX, fingerprint)? else {
        info!(%fingerprint, "no target snapshot exists");
        return Ok(false);
    };
    let expected = checksum_of(&object)?;
    let archive = staged_archive(target)?;
    client.copy_from(&object, archive.path())?;
    ensure!(
        file_sha256(archive.path())? == expected,
        "target snapshot checksum mismatch"
    );
    verify_archive(archive.path(), ArchiveKind::Target)?;
    start_restore(target, fingerprint)?;
    run_command(
        Command::new("tar")
            .args(["--extract", "--zstd", "--file"])
            .arg(archive.path())
            .arg("--directory")
            .arg(target),
        "restore target snapshot",
    )?;
    let provenance = target.join(Snapshot::PROVENANCE);
    match fs::symlink_metadata(&provenance) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "snapshot source provenance is not a file"
            );
            fs::rename(&provenance, target.join(consts::SNAPSHOT_SOURCES))
                .context("commit restored source provenance")?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read restored source provenance"),
    }
    write_marker(target, Snapshot::MARKER, fingerprint)?;
    fs::remove_file(target.join(Snapshot::RESTORING))
        .context("complete target snapshot restore")?;
    info!(%fingerprint, object, "restored immutable target snapshot");
    Ok(true)
}

/// Check whether a restore left the target incomplete.
///
/// # Errors
///
/// Fails if the marker cannot be read.
pub(crate) fn restore_in_progress(target: &Path) -> Result<bool> {
    match fs::symlink_metadata(target.join(Snapshot::RESTORING)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("read target restore marker"),
    }
}

fn start_restore(target: &Path, fingerprint: &str) -> Result<()> {
    let mut marker = fs::File::create_new(target.join(Snapshot::RESTORING))
        .context("create target restore marker")?;
    marker
        .write_all(fingerprint.as_bytes())
        .context("write target restore marker")?;
    marker.sync_all().context("sync target restore marker")?;
    invalidate_settled_record(target)
}

/// Clear interrupted data in the caller's exclusively held target.
/// The caller keeps its build lease until cleanup ends.
///
/// # Errors
///
/// Fails without a lease, while Cargo holds the target, or when cleanup fails.
pub(crate) fn recover_interrupted(target: &Path) -> Result<()> {
    if !restore_in_progress(target)? {
        return Ok(());
    }
    require_target(target, false)?;
    ensure!(
        fs::symlink_metadata(target.join(Snapshot::RESTORING))?.is_file(),
        "target restore marker is not a file"
    );
    ensure!(
        lease::evict(target)?.is_none(),
        "incomplete target recovery requires a held build lease"
    );
    let _cargo = crate::ci::build_cache::hold_cargo_locks(target)?
        .context("cannot recover an incomplete target while Cargo holds a profile")?;
    invalidate_settled_record(target)?;
    for child in fs::read_dir(target).context("list incomplete target")? {
        let child = child.context("read incomplete target entry")?;
        if matches!(child.file_name().to_str(), Some(name) if [lease::FILE, lease::HEARTBEAT, consts::SOURCES_RECORD, Snapshot::RESTORING].contains(&name))
        {
            continue;
        }
        let path = child.path();
        if child.file_type()?.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        }
        .with_context(|| format!("remove incomplete target entry {}", path.display()))?;
    }
    fs::remove_file(target.join(Snapshot::RESTORING))
        .context("finish incomplete target cleanup")?;
    info!(path = %target.display(), "removed interrupted target snapshot data");
    Ok(())
}

/// Cache archives stage in the build directory scratch path. Job temp dirs can
/// be small memory mounts, while layers reach gigabytes. Build directories sit
/// on the build disk, and entry sweeps stopped-job leftovers.
fn staged_archive(build: &Path) -> Result<NamedTempFile> {
    let scratch = build.join(consts::BUILD_SCRATCH);
    fs::create_dir_all(&scratch)
        .with_context(|| format!("create build scratch {}", scratch.display()))?;
    NamedTempFile::new_in(&scratch)
        .with_context(|| format!("stage a cache archive in {}", scratch.display()))
}

fn require_target(target: &Path, may_create: bool) -> Result<()> {
    ensure!(
        target.is_absolute(),
        "target snapshot directory must be absolute"
    );
    if !target.exists() {
        ensure!(may_create, "target snapshot directory does not exist");
        fs::create_dir_all(target)
            .with_context(|| format!("create target snapshot directory {}", target.display()))?;
    }
    ensure!(target.is_dir(), "target snapshot path is not a directory");
    if may_create {
        ensure!(
            target_is_empty(target)?,
            "target snapshot restore requires an empty private target directory except its live job markers"
        );
    }
    Ok(())
}

fn target_is_empty(target: &Path) -> Result<bool> {
    for entry in fs::read_dir(target)? {
        let entry = entry?;
        if !matches!(
            entry.file_name().to_str(),
            Some(name) if name == lease::FILE || name == lease::HEARTBEAT || name == consts::SOURCES_RECORD
        ) || !entry.file_type()?.is_file()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validate_fingerprint(value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
        "target snapshot fingerprint must be a lowercase SHA-256"
    );
    Ok(())
}

fn validate_component(value: &str, label: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
        "target snapshot {label} contains unsafe characters"
    );
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ArchiveKind {
    Sources,
    Target,
}

fn verify_archive(archive: &Path, kind: ArchiveKind) -> Result<()> {
    let output = Command::new("tar")
        .args(["--list", "--zstd", "--file"])
        .arg(archive)
        .output()
        .context("list target snapshot archive")?;
    require_success(&output, "list target snapshot archive")?;
    for path in String::from_utf8(output.stdout)
        .context("target snapshot archive paths are not UTF-8")?
        .lines()
    {
        let path = Path::new(path);
        ensure!(
            !path.is_absolute()
                && path
                    .components()
                    .all(|component| matches!(component, Component::CurDir | Component::Normal(_))),
            "target snapshot archive contains unsafe path {}",
            path.display()
        );
        let relative: PathBuf = path
            .components()
            .filter(|part| *part != Component::CurDir)
            .collect();
        ensure!(
            ![
                lease::FILE,
                lease::HEARTBEAT,
                consts::SOURCES_RECORD,
                consts::SNAPSHOT_SOURCES,
                consts::IOS_BUILD_RETENTION_MARKER,
                Snapshot::MARKER,
                Snapshot::RESTORING,
            ]
            .iter()
            .any(|name| relative == Path::new(name)),
            "snapshot archive contains live build ownership metadata"
        );
        ensure!(
            kind != ArchiveKind::Target
                || !relative
                    .components()
                    .any(|part| part.as_os_str() == consts::CARGO_TIMINGS_DIR),
            "target snapshot archive contains job timing evidence"
        );
    }
    Ok(())
}

fn run_command(command: &mut Command, what: &str) -> Result<()> {
    let output = command.output().with_context(|| format!("start {what}"))?;
    require_success(&output, what)
}

/// What `rc --json object list` prints: one entry per object or common
/// prefix, each key relative to the bucket. A prefix ends in `/`, so the
/// `.tar` filter already leaves it out.
#[derive(Deserialize)]
struct Listing {
    items: Vec<ListedObject>,
}

#[derive(Deserialize)]
struct ListedObject {
    key: String,
}

struct Client {
    bucket: String,
    endpoint: String,
    environment: BTreeMap<String, String>,
    program: PathBuf,
    configuration: tempfile::TempDir,
}

impl Client {
    /// The exit status `rc` gives an object that does not exist.
    const NOT_FOUND: i32 = 5;

    fn load(program: &Path) -> Result<Self> {
        let environment = current_client_environment()?;
        let endpoint = environment
            .get("SCCACHE_ENDPOINT")
            .cloned()
            .context("cache environment has no endpoint")?;
        let bucket = environment
            .get("SCCACHE_BUCKET")
            .cloned()
            .context("cache environment has no bucket")?;
        Ok(Self {
            bucket,
            endpoint,
            environment,
            program: program.to_owned(),
            configuration: tempfile::tempdir().context("create snapshot client configuration")?,
        })
    }

    fn command(&self) -> Result<Command> {
        let key = self
            .environment
            .get("AWS_ACCESS_KEY_ID")
            .context("cache key missing")?;
        let secret = self
            .environment
            .get("AWS_SECRET_ACCESS_KEY")
            .context("cache secret missing")?;
        let command = || {
            let mut command = Command::new(&self.program);
            command
                .env("HOME", self.configuration.path())
                .env("XDG_CONFIG_HOME", self.configuration.path())
                .env("APPDATA", self.configuration.path());
            command
        };
        let output = command()
            .args(["alias", "set", "snapshot", &self.endpoint, key, secret])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("configure snapshot storage client")?;
        require_success(&output, "configure snapshot storage client")?;
        Ok(command())
    }

    /// Only an object that is not there reads as absent. A lookup the store
    /// refused or never answered is a failure, not a reason to upload.
    fn exists(&self, object: &str) -> Result<bool> {
        let mut command = self.command()?;
        let output = command
            .args(["object", "stat"])
            .arg(self.remote(object))
            .output()
            .context("start snapshot lookup")?;
        if output.status.code() == Some(Self::NOT_FOUND) {
            return Ok(false);
        }
        require_success(&output, "look up snapshot")?;
        Ok(true)
    }

    fn latest(&self, prefix: &str, fingerprint: &str) -> Result<Option<String>> {
        let mut command = self.command()?;
        let output = command
            .args(["--json", "object", "list"])
            .arg(self.remote(&format!("{prefix}/{fingerprint}/")))
            .output()
            .context("start snapshot listing")?;
        require_success(&output, "list snapshots")?;
        let listing: Listing =
            serde_json::from_slice(&output.stdout).context("read snapshot storage listing")?;
        let mut objects = listing
            .items
            .into_iter()
            .map(|item| item.key)
            .filter(|key| key.ends_with(".tar"))
            .collect::<Vec<_>>();
        objects.sort();
        Ok(objects.pop())
    }

    fn copy(&self, source: &Path, object: &str) -> Result<()> {
        let mut command = self.command()?;
        run_command(
            command.arg("put").arg(source).arg(self.remote(object)),
            "upload snapshot",
        )
    }

    fn copy_from(&self, object: &str, destination: &Path) -> Result<()> {
        let mut command = self.command()?;
        run_command(
            command.arg("get").arg(self.remote(object)).arg(destination),
            "download snapshot",
        )
    }

    /// Addresses an object in this job's own bucket, the only one its
    /// credentials reach.
    fn remote(&self, object: &str) -> String {
        format!("snapshot/{}/{object}", self.bucket)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::OpenOptions, sync::mpsc, thread, time::Duration};

    use fs4::TryLockError;
    use kithara_devtools::lock::FileLock;

    use super::*;

    #[test]
    fn non_build_pins_do_not_invalidate_target_layers() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".config")).unwrap();
        fs::write(root.path().join("Cargo.lock"), "lock").unwrap();
        let pins = root.path().join(".config/ci-pins.toml");
        let key = || {
            fingerprint(
                "linux-lint",
                "cargo",
                "host",
                root.path(),
                &root.path().join("cargo"),
                CacheTrust::Quarantine,
            )
            .unwrap()
        };
        fs::write(&pins, "llvm_version = '23'\n[cargo_tools]\nkache = '2'\n").unwrap();
        let before = key();
        fs::write(&pins, "llvm_version = '23'\nactionlint = '9'\nkache_linux_amd64_sha256 = 'new'\n[cargo_tools]\nkache = '3'\n").unwrap();
        assert_eq!(before, key());
        fs::write(&pins, "llvm_version = '24'\n[cargo_tools]\nkache = '3'\n").unwrap();
        assert_ne!(before, key());
    }

    #[test]
    fn native_abi_identity_changes_the_target_key() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".config")).unwrap();
        fs::write(root.path().join("Cargo.lock"), "lock").unwrap();
        let pins = root.path().join(".config/ci-pins.toml");
        let key = |text: &str| {
            fs::write(&pins, text).unwrap();
            fingerprint(
                "apple-test",
                "cargo",
                "host",
                root.path(),
                root.path(),
                CacheTrust::Quarantine,
            )
            .unwrap()
        };
        let original = key(
            "brew_formulae = ['ffmpeg@first', 'mac']\nmonkeys_audio_version = 'first'\n[cargo_tools]\nwasm-bindgen-cli = 'first'\n",
        );
        assert_eq!(
            original,
            key(
                "brew_formulae = ['ffmpeg@first', 'mac', 'gh']\nmonkeys_audio_version = 'first'\nactionlint = 'later'\n[cargo_tools]\nwasm-bindgen-cli = 'first'\nkache = 'later'\n"
            )
        );
        assert_ne!(
            original,
            key(
                "brew_formulae = ['ffmpeg@second', 'mac']\nmonkeys_audio_version = 'first'\n[cargo_tools]\nwasm-bindgen-cli = 'first'\n"
            )
        );
        assert_ne!(
            original,
            key(
                "brew_formulae = ['ffmpeg@first', 'mac@next']\nmonkeys_audio_version = 'first'\n[cargo_tools]\nwasm-bindgen-cli = 'first'\n"
            )
        );
        assert_ne!(
            original,
            key(
                "brew_formulae = ['ffmpeg@first', 'mac']\nmonkeys_audio_version = 'second'\n[cargo_tools]\nwasm-bindgen-cli = 'first'\n"
            )
        );
        assert_ne!(
            original,
            key(
                "brew_formulae = ['ffmpeg@first', 'mac']\nmonkeys_audio_version = 'first'\n[cargo_tools]\nwasm-bindgen-cli = 'second'\n"
            )
        );
    }

    #[test]
    fn snapshots_reject_job_timing_evidence_at_every_target_depth() {
        let root = tempfile::tempdir().unwrap();
        for path in [
            "cargo-timings/old.html",
            "wasm32-unknown-unknown/cargo-timings/old.html",
        ] {
            let report = root.path().join(path);
            fs::create_dir_all(report.parent().unwrap()).unwrap();
            fs::write(&report, "another job").unwrap();
            let archive = root.path().join("snapshot.tar");
            run_command(
                Command::new("tar")
                    .args(["--create", "--zstd", "--file"])
                    .arg(&archive)
                    .arg("-C")
                    .arg(root.path())
                    .arg(path),
                "archive foreign timing evidence",
            )
            .unwrap();
            assert!(
                verify_archive(&archive, ArchiveKind::Target).is_err(),
                "{path}"
            );
            assert!(
                verify_archive(&archive, ArchiveKind::Sources).is_ok(),
                "source paths are not job evidence"
            );
        }
    }

    #[test]
    fn target_snapshot_names_are_unambiguous_and_safe() {
        assert_eq!(
            Snapshot::object(&"a".repeat(64), &"b".repeat(64)),
            format!(
                "{}/{}/{}.tar",
                Snapshot::PREFIX,
                "a".repeat(64),
                "b".repeat(64)
            )
        );
        assert!(validate_fingerprint(&"a".repeat(64)).is_ok());
        assert!(validate_fingerprint("../trusted").is_err());
        assert!(validate_component("audio", "lane").is_ok());
        assert!(validate_component("audio/../trusted", "lane").is_err());
    }

    /// The lock file is the entire key. Varying the fingerprint by lane,
    /// profile, or toolchain would miss byte-identical sources. Restores share
    /// Cargo home with concurrent compilers, so they must not overwrite open
    /// files. Both tars support this differently; the wrong flag fails or
    /// overwrites.
    #[test]
    fn a_restore_never_overwrites_what_the_cargo_home_already_holds() {
        let flag = keep_existing().unwrap();
        assert!(matches!(flag, "--skip-old-files" | "--keep-old-files"));
        let archive = NamedTempFile::new().unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("kept"), b"original").unwrap();
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("kept"), b"replacement").unwrap();
        run_command(
            Command::new("tar")
                .args(["--create", "--file"])
                .arg(archive.path())
                .arg("--directory")
                .arg(source.path())
                .arg("kept"),
            "archive",
        )
        .unwrap();
        run_command(
            Command::new("tar")
                .args(["--extract", flag, "--file"])
                .arg(archive.path())
                .arg("--directory")
                .arg(home.path()),
            "extract",
        )
        .unwrap();
        assert_eq!(fs::read(home.path().join("kept")).unwrap(), b"original");
    }

    #[test]
    fn the_source_key_follows_the_lock_file_alone() {
        let first = tempfile::tempdir().expect("a temporary root");
        let second = tempfile::tempdir().expect("a temporary root");
        fs::write(first.path().join("Cargo.lock"), b"version = 4").expect("a lock file");
        fs::write(second.path().join("Cargo.lock"), b"version = 4").expect("a lock file");

        assert_eq!(
            sources_fingerprint(first.path()).expect("a fingerprint"),
            sources_fingerprint(second.path()).expect("a fingerprint"),
            "the same lock in a different checkout names the same sources"
        );

        fs::write(second.path().join("Cargo.lock"), b"version = 5").expect("a lock file");
        assert_ne!(
            sources_fingerprint(first.path()).expect("a fingerprint"),
            sources_fingerprint(second.path()).expect("a fingerprint"),
            "a changed lock must not serve the previous sources"
        );
    }

    #[test]
    fn a_source_layer_is_recognised_by_its_marker() {
        let home = tempfile::tempdir().expect("a temporary cargo home");

        assert_eq!(
            read_marker(home.path(), Sources::MARKER).expect("a marker read"),
            None
        );
        write_marker(home.path(), Sources::MARKER, "fingerprint").expect("a marker write");
        assert_eq!(
            read_marker(home.path(), Sources::MARKER).expect("a marker read"),
            Some("fingerprint".to_owned())
        );
    }

    #[test]
    fn cargo_source_lock_excludes_another_mutation() {
        let home = tempfile::tempdir().unwrap();
        let held = lock_sources(home.path(), None).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.path().join(Sources::LOCK))
            .unwrap();
        assert!(matches!(
            FileLock::try_exclusive(file),
            Err(TryLockError::WouldBlock)
        ));
        drop(held);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.path().join(Sources::LOCK))
            .unwrap();
        assert!(FileLock::try_exclusive(file).is_ok());
    }

    #[test]
    fn restore_sources_waits_for_the_cargo_source_lock() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("Cargo.lock"), "version = 4\n").unwrap();
        let home = root.path().join("cargo");
        fs::create_dir_all(&home).unwrap();
        let fingerprint = sources_fingerprint(root.path()).unwrap();
        write_marker(&home, Sources::MARKER, &fingerprint).unwrap();
        let held = lock_sources(&home, None).unwrap();
        let root_path = root.path().to_path_buf();
        let home_path = home.clone();
        let (send, receive) = mpsc::channel();
        let waiter = thread::spawn(move || {
            send.send(restore_sources(
                &root_path,
                &home_path,
                &root_path.join("build"),
                Path::new("no-client"),
            ))
            .unwrap();
        });
        assert!(
            receive.recv_timeout(Duration::from_millis(300)).is_err(),
            "restore must wait for the Cargo source lock"
        );
        drop(held);
        assert_eq!(
            receive.recv_timeout(consts::GRACE).unwrap().unwrap(),
            Restored::AlreadyPresent
        );
        waiter.join().unwrap();
    }

    #[test]
    fn a_snapshot_object_names_the_checksum_its_bytes_must_have() {
        assert_eq!(
            checksum_of("source-snapshots/key/abc.tar").expect("a checksum"),
            "abc"
        );
        assert!(checksum_of("source-snapshots/key/abc").is_err());
    }

    #[test]
    fn target_snapshots_stay_in_the_compiler_cache_scope() {
        let client = Client {
            bucket: "kithara-review".to_owned(),
            endpoint: String::new(),
            environment: BTreeMap::new(),
            program: PathBuf::from("rc"),
            configuration: tempfile::tempdir().expect("private snapshot client configuration"),
        };

        assert_eq!(
            client.remote("target-snapshots/fingerprint/archive.tar"),
            "snapshot/kithara-review/target-snapshots/fingerprint/archive.tar"
        );
    }

    #[test]
    fn a_restored_snapshot_is_not_published_again() {
        assert_eq!(snapshot_to_publish("hit".to_owned(), true), None);
        assert_eq!(
            snapshot_to_publish("miss".to_owned(), false),
            Some("miss".to_owned())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fingerprint_changes_when_xcode_identity_changes() {
        if let Some(root) = env::var_os("KITHARA_XCODE_FINGERPRINT_TEST_ROOT") {
            let root = Path::new(&root);
            let key = fingerprint(
                "apple-lint",
                "cargo",
                "host",
                root,
                &root.join("cargo"),
                CacheTrust::Quarantine,
            )
            .unwrap();
            fs::write(
                env::var_os("KITHARA_XCODE_FINGERPRINT_TEST_OUTPUT").unwrap(),
                key,
            )
            .unwrap();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".config")).unwrap();
        fs::write(root.path().join("Cargo.lock"), "lock").unwrap();
        fs::write(
            root.path().join(".config/ci-pins.toml"),
            "llvm_version = 'first'",
        )
        .unwrap();
        let bin = root.path().join("bin");
        crate::testing::install_double(&bin, "xcodebuild");
        let path = env::join_paths(
            std::iter::once(bin).chain(env::split_paths(&env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let keys: Vec<String> = ["Xcode identity A", "Xcode identity B"]
            .iter()
            .enumerate()
            .map(|(index, version)| {
                let output = root.path().join(format!("key-{index}"));
                let status = Command::new(env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "ci::cache::snapshot::tests::fingerprint_changes_when_xcode_identity_changes",
                    ])
                    .env("KITHARA_XCODE_FINGERPRINT_TEST_ROOT", root.path())
                    .env("KITHARA_XCODE_FINGERPRINT_TEST_OUTPUT", &output)
                    .env("KITHARA_TEST_STDOUT", version)
                    .env("PATH", &path)
                    .status()
                    .unwrap();
                assert!(status.success());
                fs::read_to_string(output).unwrap()
            })
            .collect();
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn fingerprint_changes_when_the_lockfile_changes() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".config")).unwrap();
        fs::write(root.path().join("Cargo.lock"), "first").unwrap();
        fs::write(
            root.path().join(".config/ci-pins.toml"),
            "llvm_version = '23'",
        )
        .unwrap();
        let cargo_home = root.path().join("cargo");
        let first = fingerprint(
            "audio",
            "test-release",
            "host",
            root.path(),
            &cargo_home,
            CacheTrust::Quarantine,
        )
        .unwrap();
        fs::write(root.path().join("Cargo.lock"), "second").unwrap();
        let second = fingerprint(
            "audio",
            "test-release",
            "host",
            root.path(),
            &cargo_home,
            CacheTrust::Quarantine,
        )
        .unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn fingerprint_separates_non_portable_paths() {
        let first_root = tempfile::tempdir().unwrap();
        let second_root = tempfile::tempdir().unwrap();
        for root in [&first_root, &second_root] {
            fs::create_dir_all(root.path().join(".config")).unwrap();
            fs::write(root.path().join("Cargo.lock"), "lock").unwrap();
            fs::write(
                root.path().join(".config/ci-pins.toml"),
                "llvm_version = '23'",
            )
            .unwrap();
        }

        let first = fingerprint(
            "audio",
            "test-release",
            "host",
            first_root.path(),
            Path::new("/cache/review/cargo"),
            CacheTrust::Review,
        )
        .unwrap();
        let second = fingerprint(
            "audio",
            "test-release",
            "host",
            first_root.path(),
            Path::new("/cache/quarantine/cargo"),
            CacheTrust::Review,
        )
        .unwrap();
        let third = fingerprint(
            "audio",
            "test-release",
            "host",
            second_root.path(),
            Path::new("/cache/review/cargo"),
            CacheTrust::Review,
        )
        .unwrap();

        assert_ne!(first, second);
        assert_ne!(first, third);
    }

    #[test]
    fn fingerprint_separates_resolved_cache_trust() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".config")).unwrap();
        fs::write(root.path().join("Cargo.lock"), "lock").unwrap();
        fs::write(
            root.path().join(".config/ci-pins.toml"),
            "llvm_version = '23'",
        )
        .unwrap();
        let cargo_home = root.path().join("cargo");
        let key = |trust| {
            fingerprint(
                "audio",
                "test-release",
                "host",
                root.path(),
                &cargo_home,
                trust,
            )
            .unwrap()
        };

        let quarantine = key(CacheTrust::Quarantine);
        assert_eq!(quarantine, key(CacheTrust::Quarantine));
        assert_ne!(quarantine, key(CacheTrust::Review));
        assert_ne!(quarantine, key(CacheTrust::Trusted));
        assert_ne!(key(CacheTrust::Review), key(CacheTrust::Trusted));
    }

    #[test]
    fn restore_refuses_a_target_with_build_artifacts() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        require_target(&target, true).unwrap();
        fs::write(target.join("artifact"), "compiled").unwrap();
        assert!(require_target(&target, true).is_err());
    }

    #[test]
    fn restore_accepts_the_live_job_markers() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        require_target(&target, true).unwrap();
        fs::write(target.join(lease::FILE), "held").unwrap();
        fs::write(target.join(lease::HEARTBEAT), "alive").unwrap();
        fs::write(target.join(consts::SOURCES_RECORD), "live claim").unwrap();

        assert!(require_target(&target, true).is_ok());
    }

    #[test]
    fn retained_outputs_do_not_prove_a_snapshot_identity() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("artifact"), "warm").unwrap();

        assert!(
            restore_for_lane(
                "lint",
                &target,
                directory.path(),
                directory.path(),
                Path::new("no-client")
            )
            .is_err(),
            "retained artifacts cannot bypass build identity validation"
        );
        assert_eq!(fs::read(target.join("artifact")).unwrap(), b"warm");
    }

    #[test]
    fn an_archive_cannot_replace_live_build_ownership() {
        let directory = tempfile::tempdir().unwrap();
        for name in [
            lease::FILE,
            lease::HEARTBEAT,
            consts::SOURCES_RECORD,
            consts::SNAPSHOT_SOURCES,
            consts::IOS_BUILD_RETENTION_MARKER,
            Snapshot::MARKER,
            Snapshot::RESTORING,
        ] {
            fs::write(directory.path().join(name), "foreign owner").unwrap();
            let archive = directory.path().join("snapshot.tar");
            let status = Command::new("tar")
                .args(["--create", "--zstd", "--file"])
                .arg(&archive)
                .arg("--directory")
                .arg(directory.path())
                .arg(name)
                .status()
                .unwrap();
            assert!(status.success());
            assert!(
                verify_archive(&archive, ArchiveKind::Target).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn an_archive_path_cannot_escape_the_target() {
        assert!(
            Path::new("./debug/libx.rlib")
                .components()
                .all(|component| matches!(component, Component::CurDir | Component::Normal(_)))
        );
        assert!(
            !Path::new("../trusted")
                .components()
                .all(|component| matches!(component, Component::CurDir | Component::Normal(_)))
        );
    }
}

#[cfg(all(test, unix))]
#[path = "../../../tests/support/cache_snapshot.rs"]
mod client_tests;
