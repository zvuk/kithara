//! Reclaim stale Xcode `DerivedData`.
//!
//! Host storage reports `CoreSimulator` device and system runtime size.
//! Cleanup keeps those trees on disk.

use std::{fs, path::Path, time::Instant};

use anyhow::{Context, Result};
use tracing::warn;

use super::owner::{HostStorage, is_unlinked_dir};
use crate::consts;

/// Reclaim stale project `DerivedData`.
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
    prune_derived_data(storage, developer_root, is_idle)
}

fn prune_derived_data(
    storage: &HostStorage<'_>,
    developer_root: &Path,
    is_idle: &dyn Fn(&Path, Instant) -> bool,
) -> Result<()> {
    let derived = developer_root.join("Xcode/DerivedData");
    super::super::checkouts::reject_symlinks_under(developer_root, &derived)?;
    if !is_unlinked_dir(&derived)? {
        return Ok(());
    }
    for entry in fs::read_dir(&derived)
        .with_context(|| format!("reading DerivedData {}", derived.display()))?
    {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !owned_derived_entry(name) {
            continue;
        }
        if !is_unlinked_dir(&path)? {
            continue;
        }
        storage.retire_stale_tree(&derived, &path, HostStorage::DAY, is_idle, &|retired| {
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

fn owned_derived_entry(name: &str) -> bool {
    let name = name.strip_prefix(".retiring-").unwrap_or(name);
    name.strip_prefix(consts::APPLE_DERIVED_DATA_PREFIX)
        .is_some_and(|suffix| !suffix.is_empty() && !suffix.contains('/'))
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, FileTimes},
        path::Path,
        time::SystemTime,
    };

    use super::{cleanup_with, owned_derived_entry};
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

    fn write_device(path: &Path) {
        fs::create_dir_all(path.join("data")).unwrap();
        fs::write(path.join("data/container"), b"device").unwrap();
    }

    fn invoked_simctl(process: Process) -> bool {
        process.recorded().unwrap().steps().iter().any(|step| {
            step.program.ends_with("simctl") || step.args.iter().any(|arg| arg == "simctl")
        })
    }

    #[test]
    fn derived_data_names_stay_inside_proven_owners() {
        assert!(owned_derived_entry("KitharaDemo-abc123"));
        assert!(owned_derived_entry(".retiring-KitharaDemo-abc123"));
        assert!(!owned_derived_entry("KitharaDemo"));
        assert!(!owned_derived_entry("OtherApp-abc123"));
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
        age_tree(&stale, SystemTime::now() - 2 * HostStorage::DAY);
        age_tree(&retired, SystemTime::now() - 2 * HostStorage::DAY);
        age_tree(&foreign, SystemTime::now() - 2 * HostStorage::DAY);

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert!(!stale.exists());
        assert!(!retired.exists());
        assert!(fresh.join("Build/artifact").is_file());
        assert!(foreign.join("Build/artifact").is_file());
        assert!(!invoked_simctl(process));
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
        age_tree(&leased, SystemTime::now() - 2 * HostStorage::DAY);
        age_tree(&busy, SystemTime::now() - 2 * HostStorage::DAY);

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
            .set_times(FileTimes::new().set_modified(SystemTime::now() - 2 * HostStorage::DAY))
            .unwrap();

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"not a tree");
    }

    #[test]
    fn stale_shutdown_and_booted_ci_simulator_data_stays_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let developer = directory.path().join("developer");
        let stale_derived = developer.join("Xcode/DerivedData/KitharaDemo-stalehash");
        let stale = developer.join("CoreSimulator/Devices").join(STALE_UUID);
        let slot = developer.join("CoreSimulator/Devices").join(SLOT_UUID);
        let booted = developer.join("CoreSimulator/Devices").join(BOOTED_UUID);
        let foreign = developer.join("CoreSimulator/Devices").join(FOREIGN_UUID);
        let fresh = developer.join("CoreSimulator/Devices").join(FRESH_UUID);
        let leased = developer.join("CoreSimulator/Devices").join(LEASED_UUID);
        let runtime = developer.join("CoreSimulator/Runtimes/iOS.simruntime");
        write_tree(&stale_derived);
        age_tree(&stale_derived, SystemTime::now() - 2 * HostStorage::DAY);
        for path in [&stale, &slot, &booted, &foreign, &fresh, &leased] {
            write_device(path);
        }
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("runtime"), b"system").unwrap();
        for path in [&stale, &slot, &booted, &foreign, &leased] {
            age_tree(path, SystemTime::now() - 2 * HostStorage::DAY);
        }
        let _lease = kithara_devtools::lease::hold(&leased).unwrap();
        let process = Process::recording(
            directory.path(),
            Recording::default()
                .with_reply(&["xcrun", "simctl", "list"], "{}")
                .with_reply(&["xcrun", "simctl", "delete"], ""),
        );
        let storage = HostStorage::for_test(&cfg, &process).unwrap();

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert!(!stale_derived.exists());
        for path in [&stale, &slot, &booted, &foreign, &fresh, &leased] {
            assert_eq!(fs::read(path.join("data/container")).unwrap(), b"device");
        }
        assert_eq!(fs::read(runtime.join("runtime")).unwrap(), b"system");
        assert!(!invoked_simctl(process));
    }

    #[test]
    fn live_process_with_fixture_developer_root_reclaims_derived_data() {
        let directory = tempfile::tempdir().unwrap();
        let cfg = host(directory.path());
        let process = Process::new(directory.path(), std::collections::BTreeMap::new());
        let storage = HostStorage::for_test(&cfg, &process).unwrap();
        let developer = directory.path().join("developer");
        let stale = developer.join("Xcode/DerivedData/KitharaDemo-stalehash");
        let device = developer.join("CoreSimulator/Devices").join(STALE_UUID);
        write_tree(&stale);
        write_device(&device);
        age_tree(&stale, SystemTime::now() - 2 * HostStorage::DAY);
        age_tree(&device, SystemTime::now() - 2 * HostStorage::DAY);

        cleanup_with(&storage, &developer, &|_, _| true).unwrap();

        assert!(!stale.exists());
        assert_eq!(fs::read(device.join("data/container")).unwrap(), b"device");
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
        assert!(!invoked_simctl(process));
    }
}
