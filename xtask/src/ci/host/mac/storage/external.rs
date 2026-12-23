//! Reclaim stale Xcode `DerivedData` and shutdown CI simulators.
//!
//! Keep booted devices, foreign devices, and system runtimes. Delete a
//! simulator only through `simctl`. Never remove `CoreSimulator` device data
//! or runtime files from disk.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Deserialize;
use tracing::{info, warn};

use super::HostStorage;
use crate::ci::process::Process;

/// Xcode names a default `DerivedData` tree `{product}-{hash}`.
const DERIVED_PREFIX: &str = "KitharaDemo-";

/// Lane `apple:ios-test` names its device `{project}-{lane}`.
const SIMULATOR_BASE: &str = "kithara-apple-ios-test";

const DAY: Duration = HostStorage::DAY;

/// Bound a `simctl list --json` inventory. A larger reply is unknown.
const SIMCTL_LIST_LIMIT: usize = 1024 * 1024;

/// Bound a `simctl delete` reply.
const SIMCTL_DELETE_LIMIT: usize = 4096;

/// Reclaim stale project `DerivedData` and idle shutdown CI simulators.
///
/// `developer_root` is `Library/Developer` for this host. Tests pass a fixture
/// root so a recording never sweeps a real home.
pub(super) fn cleanup(storage: &HostStorage<'_>, developer_root: &Path) -> Result<()> {
    cleanup_with(storage, developer_root, &|path, deadline| {
        super::super::checkouts::tree_is_idle(storage.process, path, deadline)
    })
}

fn cleanup_with(
    storage: &HostStorage<'_>,
    developer_root: &Path,
    is_idle: &dyn Fn(&Path, Instant) -> bool,
) -> Result<()> {
    if !developer_root.is_absolute() {
        warn!(
            path = %developer_root.display(),
            "external cleanup needs an absolute developer root"
        );
        return Ok(());
    }
    match fs::symlink_metadata(developer_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() => {
            warn!(
                path = %developer_root.display(),
                "external cleanup keeps a developer root that is not a real directory"
            );
            return Ok(());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            warn!(
                path = %developer_root.display(),
                %error,
                "external cleanup could not inspect the developer root"
            );
            return Ok(());
        }
    }
    prune_derived_data(storage, developer_root, is_idle)?;
    prune_simulators(storage, developer_root, is_idle);
    Ok(())
}

fn prune_derived_data(
    storage: &HostStorage<'_>,
    developer_root: &Path,
    is_idle: &dyn Fn(&Path, Instant) -> bool,
) -> Result<()> {
    let derived = developer_root.join("Xcode/DerivedData");
    super::super::checkouts::reject_symlinks_under(developer_root, &derived)?;
    if !super::is_unlinked_dir(&derived)? {
        return Ok(());
    }
    for entry in fs::read_dir(&derived)
        .with_context(|| format!("reading DerivedData {}", derived.display()))?
    {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(DERIVED_PREFIX) || !owned_derived_entry(name) {
            continue;
        }
        if !super::is_unlinked_dir(&path)? {
            continue;
        }
        storage.retire_stale_tree(&derived, &path, DAY, is_idle, &|retired| {
            remove_owned_derived(developer_root, retired)
        })?;
    }
    Ok(())
}

fn remove_owned_derived(developer_root: &Path, path: &Path) -> Result<()> {
    let derived = developer_root.join("Xcode/DerivedData");
    super::super::checkouts::reject_symlinks_under(developer_root, path)?;
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        anyhow::bail!("refusing to remove unnamed DerivedData");
    };
    if path.parent() != Some(derived.as_path()) || !owned_derived_entry(name) {
        anyhow::bail!("refusing to remove unsafe DerivedData {}", path.display());
    }
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading DerivedData {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        anyhow::bail!(
            "refusing to remove DerivedData that is not a directory {}",
            path.display()
        );
    }
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

fn prune_simulators(
    storage: &HostStorage<'_>,
    developer_root: &Path,
    is_idle: &dyn Fn(&Path, Instant) -> bool,
) {
    if !may_use_simctl(storage.process, developer_root) {
        return;
    }
    let Some(devices) = list_devices(storage.process) else {
        return;
    };
    for device in devices {
        if let Err(error) = retire_simulator(storage, developer_root, &device, is_idle) {
            warn!(
                uuid = %device.udid,
                error = %format_args!("{error:#}"),
                "CI simulator retained after delete failed"
            );
        }
    }
}

fn retire_simulator(
    storage: &HostStorage<'_>,
    developer_root: &Path,
    device: &Device,
    is_idle: &dyn Fn(&Path, Instant) -> bool,
) -> Result<()> {
    if !owned_simulator_name(&device.name) || device.state != "Shutdown" || !is_udid(&device.udid) {
        return Ok(());
    }
    let Some(data) = device_data_path(developer_root, device) else {
        return Ok(());
    };
    if !simulator_data_is_collectable(storage, developer_root, &data, is_idle, true)? {
        return Ok(());
    }
    let Ok(Some(_eviction)) = kithara_devtools::lease::evict(&data) else {
        info!(path = %data.display(), "keeping leased or unfenced simulator data");
        return Ok(());
    };
    if !simulator_data_is_collectable(storage, developer_root, &data, is_idle, false)? {
        return Ok(());
    }
    let Some(current) = list_devices(storage.process).and_then(|devices| {
        devices
            .into_iter()
            .find(|listed| listed.udid == device.udid)
    }) else {
        return Ok(());
    };
    if current.name != device.name || current.state != "Shutdown" {
        info!(uuid = %device.udid, "keeping a CI simulator that changed during cleanup");
        return Ok(());
    }
    if !simulator_data_is_collectable(storage, developer_root, &data, is_idle, false)? {
        return Ok(());
    }
    info!(uuid = %device.udid, name = %device.name, "deleting stale CI simulator");
    storage
        .process
        .capture_bounded(
            "xcrun",
            &["simctl", "delete", &device.udid],
            "delete a stale CI simulator",
            SIMCTL_DELETE_LIMIT,
        )
        .map(drop)
}

fn simulator_data_is_collectable(
    storage: &HostStorage<'_>,
    developer_root: &Path,
    data: &Path,
    is_idle: &dyn Fn(&Path, Instant) -> bool,
    check_root_mtime: bool,
) -> Result<bool> {
    let devices = developer_root.join("CoreSimulator/Devices");
    if data.parent() != Some(devices.as_path()) {
        return Ok(false);
    }
    if super::super::checkouts::reject_symlinks_under(developer_root, data).is_err() {
        return Ok(false);
    }
    if !super::is_unlinked_dir(data)? {
        return Ok(false);
    }
    if storage.stale_tree_is_protected(data, DAY, check_root_mtime) {
        info!(path = %data.display(), "keeping active or retained simulator data");
        return Ok(false);
    }
    Ok(is_idle(data, Instant::now() + Duration::from_secs(15)))
}

fn device_data_path(developer_root: &Path, device: &Device) -> Option<PathBuf> {
    let directory = developer_root
        .join("CoreSimulator/Devices")
        .join(&device.udid);
    let Some(reported) = device.data_path.as_deref().filter(|path| !path.is_empty()) else {
        return Some(directory);
    };
    (Path::new(reported) == directory.join("data")).then_some(directory)
}

fn list_devices(process: &Process) -> Option<Vec<Device>> {
    let json = match process.capture_bounded(
        "xcrun",
        &["simctl", "list", "--json"],
        "list CoreSimulator devices",
        SIMCTL_LIST_LIMIT,
    ) {
        Ok(json) => json,
        Err(error) => {
            warn!(%error, "simulator inventory is unknown; keeping every device");
            return None;
        }
    };
    match serde_json::from_str::<Inventory>(&json) {
        Ok(inventory) => Some(inventory.devices.into_values().flatten().collect()),
        Err(error) => {
            warn!(%error, "simulator inventory did not parse; keeping every device");
            None
        }
    }
}

/// Recordings never run `simctl`. A live process talks to `CoreSimulator` only
/// when `developer_root` is this account's `Library/Developer`.
fn may_use_simctl(process: &Process, developer_root: &Path) -> bool {
    if process.is_recording() {
        return true;
    }
    process
        .environment_path("HOME")
        .is_some_and(|home| developer_root == home.join("Library/Developer"))
}

fn owned_derived_entry(name: &str) -> bool {
    let name = name.strip_prefix(".retiring-").unwrap_or(name);
    name.strip_prefix(DERIVED_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains('/'))
}

fn owned_simulator_name(name: &str) -> bool {
    if name == SIMULATOR_BASE {
        return true;
    }
    let Some(rest) = name.strip_prefix(&format!("{SIMULATOR_BASE}-")) else {
        return false;
    };
    let Some((runner, slot)) = rest.split_once('-') else {
        return false;
    };
    decimal_id(runner) && decimal_id(slot)
}

fn decimal_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_udid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit())
}

#[derive(Deserialize)]
struct Inventory {
    devices: BTreeMap<String, Vec<Device>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    udid: String,
    name: String,
    state: String,
    #[serde(default)]
    data_path: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, FileTimes},
        path::Path,
        time::SystemTime,
    };

    use super::{DAY, cleanup_with, owned_derived_entry, owned_simulator_name};
    use crate::ci::{
        config::fixture,
        host::mac::storage::HostStorage,
        process::{Process, Recording},
    };

    const STALE_UUID: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
    const BOOTED_UUID: &str = "11111111-2222-3333-4444-555555555555";
    const FOREIGN_UUID: &str = "99999999-8888-7777-6666-555555555555";
    const FRESH_UUID: &str = "ABCDEF01-2345-6789-ABCD-EF0123456789";
    const SLOT_UUID: &str = "12345678-1234-1234-1234-1234567890AB";
    const LEASED_UUID: &str = "FEDCBA98-7654-3210-FEDC-BA9876543210";

    fn host(root: &Path) -> crate::ci::config::CiConfig {
        let mut config = fixture();
        config.host.host_root = root.to_path_buf();
        config.host.cache_root_macos = root.join("cache");
        config.host.cache_root_linux = root.join("cache");
        config.host.cache_root_windows = root.join("cache");
        config
    }

    fn age_tree(root: &Path, modified: SystemTime) {
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path.clone());
                }
                fs::File::open(&path)
                    .unwrap()
                    .set_times(FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            fs::File::open(&dir)
                .unwrap()
                .set_times(FileTimes::new().set_modified(modified))
                .unwrap();
        }
    }

    fn write_tree(path: &Path) {
        fs::create_dir_all(path.join("Build")).unwrap();
        fs::write(path.join("Build/artifact"), b"derived").unwrap();
    }

    fn inventory(devices: &[(&str, &str, &str, &Path)]) -> String {
        let listed: Vec<_> = devices
            .iter()
            .map(|(udid, name, state, data)| {
                serde_json::json!({
                    "udid": udid,
                    "name": name,
                    "state": state,
                    "isAvailable": true,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-16",
                    "dataPath": data.join("data"),
                })
            })
            .collect();
        serde_json::json!({
            "runtimes": [{
                "identifier": "com.apple.CoreSimulator.SimRuntime.iOS-26-1",
                "version": "26.1",
                "isAvailable": true
            }],
            "devices": {
                "com.apple.CoreSimulator.SimRuntime.iOS-26-1": listed
            }
        })
        .to_string()
    }

    fn deleted_uuids(process: Process) -> Vec<String> {
        process
            .recorded()
            .unwrap()
            .steps()
            .iter()
            .filter(|step| {
                step.args.first().map(String::as_str) == Some("simctl")
                    && step.args.get(1).map(String::as_str) == Some("delete")
            })
            .map(|step| step.args[2].clone())
            .collect()
    }

    #[test]
    fn derived_data_and_simulator_names_stay_inside_proven_owners() {
        assert!(owned_derived_entry("KitharaDemo-abc123"));
        assert!(owned_derived_entry(".retiring-KitharaDemo-abc123"));
        assert!(!owned_derived_entry("KitharaDemo"));
        assert!(!owned_derived_entry("OtherApp-abc123"));
        assert!(owned_simulator_name("kithara-apple-ios-test"));
        assert!(owned_simulator_name("kithara-apple-ios-test-12-0"));
        assert!(!owned_simulator_name("kithara-apple-ios-test-slot"));
        assert!(!owned_simulator_name("iPhone 16"));
    }

    #[test]
    fn reported_simulator_data_path_must_match_its_uuid() {
        let directory = tempfile::tempdir().unwrap();
        let developer = directory.path().join("developer");
        let device_root = developer.join("CoreSimulator/Devices").join(STALE_UUID);
        for (reported, accepted) in [
            (device_root.join("data"), true),
            (
                developer
                    .join("CoreSimulator/Devices")
                    .join(FOREIGN_UUID)
                    .join("data"),
                false,
            ),
            (directory.path().join("outside/data"), false),
        ] {
            let device = super::Device {
                udid: STALE_UUID.to_owned(),
                name: "kithara-apple-ios-test".to_owned(),
                state: "Shutdown".to_owned(),
                data_path: Some(reported.to_string_lossy().into_owned()),
            };
            assert_eq!(
                super::device_data_path(&developer, &device).is_some(),
                accepted
            );
        }
    }

    #[test]
    fn stale_idle_project_derived_data_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let process = Process::recording(directory.path(), Recording::default());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let developer = directory.path().join("developer");
        let stale = developer.join("Xcode/DerivedData/KitharaDemo-stalehash");
        let retired = developer.join("Xcode/DerivedData/.retiring-KitharaDemo-abandoned");
        let fresh = developer.join("Xcode/DerivedData/KitharaDemo-freshhash");
        let foreign = developer.join("Xcode/DerivedData/OtherApp-stalehash");
        write_tree(&stale);
        write_tree(&retired);
        write_tree(&fresh);
        write_tree(&foreign);
        age_tree(&stale, SystemTime::now() - 2 * DAY);
        age_tree(&retired, SystemTime::now() - 2 * DAY);
        age_tree(&foreign, SystemTime::now() - 2 * DAY);

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert!(!stale.exists());
        assert!(!retired.exists());
        assert!(fresh.join("Build/artifact").is_file());
        assert!(foreign.join("Build/artifact").is_file());
    }

    #[test]
    fn leased_or_busy_derived_data_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let process = Process::recording(directory.path(), Recording::default());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let developer = directory.path().join("developer");
        let leased = developer.join("Xcode/DerivedData/KitharaDemo-leased");
        let busy = developer.join("Xcode/DerivedData/KitharaDemo-busy");
        write_tree(&leased);
        write_tree(&busy);
        let _lease = kithara_devtools::lease::hold(&leased).unwrap();
        age_tree(&leased, SystemTime::now() - 2 * DAY);
        age_tree(&busy, SystemTime::now() - 2 * DAY);

        cleanup_with(&storage, &developer, &|path, _| {
            path.file_name()
                .is_none_or(|name| name != "KitharaDemo-busy")
        })
        .unwrap();

        assert!(leased.join("Build/artifact").is_file());
        assert!(busy.join("Build/artifact").is_file());
    }

    #[test]
    fn derived_data_file_with_a_project_name_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let process = Process::recording(directory.path(), Recording::default());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let developer = directory.path().join("developer");
        let derived = developer.join("Xcode/DerivedData");
        fs::create_dir_all(&derived).unwrap();
        let file = derived.join("KitharaDemo-notadir");
        fs::write(&file, b"not a tree").unwrap();
        fs::File::open(&file)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - 2 * DAY))
            .unwrap();

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"not a tree");
    }

    #[test]
    fn stale_shutdown_ci_simulator_is_deleted_through_simctl() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let developer = directory.path().join("developer");
        let stale = developer.join("CoreSimulator/Devices").join(STALE_UUID);
        let slot = developer.join("CoreSimulator/Devices").join(SLOT_UUID);
        let booted = developer.join("CoreSimulator/Devices").join(BOOTED_UUID);
        let foreign = developer.join("CoreSimulator/Devices").join(FOREIGN_UUID);
        let fresh = developer.join("CoreSimulator/Devices").join(FRESH_UUID);
        let runtime = developer.join("CoreSimulator/Runtimes/iOS.simruntime");
        for path in [&stale, &slot, &booted, &foreign, &fresh] {
            fs::create_dir_all(path.join("data")).unwrap();
            fs::write(path.join("data/container"), b"device").unwrap();
        }
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("runtime"), b"system").unwrap();
        for path in [&stale, &slot, &booted, &foreign] {
            age_tree(path, SystemTime::now() - 2 * DAY);
        }
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["xcrun", "simctl", "list"],
                &inventory(&[
                    (STALE_UUID, "kithara-apple-ios-test", "Shutdown", &stale),
                    (SLOT_UUID, "kithara-apple-ios-test-12-0", "Shutdown", &slot),
                    (BOOTED_UUID, "kithara-apple-ios-test", "Booted", &booted),
                    (FOREIGN_UUID, "iPhone 16", "Shutdown", &foreign),
                    (
                        FRESH_UUID,
                        "kithara-apple-ios-test-12-1",
                        "Shutdown",
                        &fresh,
                    ),
                ]),
            ),
        );
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        let deleted = deleted_uuids(process);
        assert_eq!(deleted, [STALE_UUID, SLOT_UUID]);
        for path in [&stale, &slot, &booted, &foreign, &fresh] {
            assert!(path.join("data/container").is_file());
        }
        assert!(runtime.join("runtime").is_file());
    }

    #[test]
    fn leased_shutdown_simulator_data_is_not_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let developer = directory.path().join("developer");
        let leased = developer.join("CoreSimulator/Devices").join(LEASED_UUID);
        fs::create_dir_all(leased.join("data")).unwrap();
        fs::write(leased.join("data/container"), b"device").unwrap();
        let _lease = kithara_devtools::lease::hold(&leased).unwrap();
        age_tree(&leased, SystemTime::now() - 2 * DAY);
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["xcrun", "simctl", "list"],
                &inventory(&[(
                    LEASED_UUID,
                    "kithara-apple-ios-test-12-0",
                    "Shutdown",
                    &leased,
                )]),
            ),
        );
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert!(deleted_uuids(process).is_empty());
        assert!(leased.join("data/container").is_file());
    }

    #[test]
    fn busy_or_unreadable_simulator_inventory_deletes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let developer = directory.path().join("developer");
        let stale = developer.join("CoreSimulator/Devices").join(STALE_UUID);
        fs::create_dir_all(stale.join("data")).unwrap();
        fs::write(stale.join("data/container"), b"device").unwrap();
        age_tree(&stale, SystemTime::now() - 2 * DAY);
        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(&["xcrun", "simctl", "list"], "not-json"),
        );
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();
        assert!(deleted_uuids(process).is_empty());

        let process = Process::recording(
            directory.path(),
            Recording::default().with_reply(
                &["xcrun", "simctl", "list"],
                &inventory(&[(STALE_UUID, "kithara-apple-ios-test", "Shutdown", &stale)]),
            ),
        );
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        cleanup_with(&storage, &developer, &|_, _| false).unwrap();
        assert!(deleted_uuids(process).is_empty());
        assert!(stale.join("data/container").is_file());
    }

    #[test]
    fn live_process_with_fixture_developer_root_does_not_talk_to_simctl() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let process = Process::new(directory.path(), std::collections::BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let developer = directory.path().join("developer");
        let stale = developer.join("Xcode/DerivedData/KitharaDemo-stalehash");
        write_tree(&stale);
        age_tree(&stale, SystemTime::now() - 2 * DAY);

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert!(!stale.exists());
        assert!(!process.is_recording());
    }

    #[test]
    fn missing_developer_root_is_a_no_op() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let process = Process::recording(directory.path(), Recording::default());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        cleanup_with(
            &storage,
            &directory.path().join("missing-developer"),
            &|_, _| true,
        )
        .unwrap();
        assert!(deleted_uuids(process).is_empty());
    }
}
