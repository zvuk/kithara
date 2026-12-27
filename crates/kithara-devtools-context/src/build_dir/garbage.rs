use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tracing::{info, warn};

use super::BuildTree;
use crate::cargo::CargoLayout;

#[derive(Deserialize)]
struct Fingerprint {
    features: String,
    deps: Vec<(u64, String, bool, u64)>,
}

struct UnitDir {
    package: String,
    hash: String,
    layout: CargoLayout<PathBuf>,
    fingerprint_dir: PathBuf,
}

struct Build {
    unit: usize,
    kind: String,
    features: String,
    fingerprint: String,
    deps: Vec<String>,
    built: SystemTime,
}

struct UnitBuildDir {
    package: String,
    hash: String,
    unit_root: PathBuf,
    fingerprint_dir: PathBuf,
}

fn read_unit_builds(unit: usize, fingerprint_dir: &Path, builds: &mut Vec<Build>) -> Result<()> {
    for file in entries(fingerprint_dir)? {
        let kind = file_name(&file)?;
        let record = fingerprint_dir.join(format!("{kind}.json"));
        if kind.ends_with(".json") || !record.is_file() {
            continue;
        }
        builds.extend(read_build(unit, kind, &file, &record)?);
    }
    Ok(())
}

fn read_build(unit: usize, kind: &str, file: &Path, record: &Path) -> Result<Option<Build>> {
    let Some(fingerprint) = read_optional_string(file)? else {
        return Ok(None);
    };
    if fingerprint.is_empty() {
        return Ok(None);
    }
    let fingerprint = fingerprint.trim().to_owned();
    if !is_hash(&fingerprint, 16) {
        bail!(unknown(file, "a fingerprint of 16 hex digits"));
    }
    let Some(text) = read_optional_string(record)? else {
        return Ok(None);
    };
    let parsed: Fingerprint = serde_json::from_str(&text)
        .with_context(|| unknown(record, "a fingerprint record Cargo writes"))?;
    let built = match fs::metadata(file) {
        Ok(metadata) => metadata
            .modified()
            .with_context(|| format!("reading when {} was built", file.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading when {} was built", file.display()));
        }
    };
    Ok(Some(Build {
        unit,
        kind: kind.to_owned(),
        features: parsed.features,
        fingerprint,
        deps: parsed
            .deps
            .iter()
            .map(|(_, _, _, dep)| fingerprint_hex(*dep))
            .collect(),
        built,
    }))
}

fn read_optional_string(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn live_units(units: &[UnitDir], builds: &[Build], window: Duration) -> BTreeSet<usize> {
    let mut newest: HashMap<Identity<'_>, SystemTime> = HashMap::new();
    for build in builds {
        let latest = newest.entry(identity(units, build)).or_insert(build.built);
        *latest = (*latest).max(build.built);
    }
    let mut by_fingerprint: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, build) in builds.iter().enumerate() {
        by_fingerprint
            .entry(build.fingerprint.as_str())
            .or_default()
            .push(index);
    }
    let mut reached = vec![false; builds.len()];
    let mut pending: Vec<usize> = builds
        .iter()
        .enumerate()
        .filter(|(_, build)| {
            let latest = newest[&identity(units, build)];
            latest
                .checked_sub(window)
                .is_none_or(|cutoff| build.built >= cutoff)
        })
        .map(|(index, _)| index)
        .collect();
    let mut stale_edges = 0_usize;
    while let Some(index) = pending.pop() {
        if std::mem::replace(&mut reached[index], true) {
            continue;
        }
        for dep in &builds[index].deps {
            match by_fingerprint.get(dep.as_str()) {
                Some(found) => pending.extend(found),
                None => stale_edges += 1,
            }
        }
    }
    if stale_edges > 0 {
        info!(
            "{stale_edges} dependency edges name a fingerprint since rebuilt in place; the unit \
             that named it is built again before its next use"
        );
    }
    builds
        .iter()
        .zip(reached)
        .filter(|(_, reached)| *reached)
        .map(|(build, _)| build.unit)
        .collect()
}

type Identity<'a> = (&'a Path, &'a str, &'a str, &'a str);

fn identity<'a>(units: &'a [UnitDir], build: &'a Build) -> Identity<'a> {
    let unit = &units[build.unit];
    (
        unit.layout.profile().as_path(),
        unit.package.as_str(),
        build.kind.as_str(),
        build.features.as_str(),
    )
}

fn fingerprint_hex(fingerprint: u64) -> String {
    fingerprint
        .to_le_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_hash(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn unknown(path: &Path, expected: &str) -> String {
    format!(
        "unknown cargo layout at {}: expected {expected}; update the build directory garbage \
         pass for this toolchain",
        path.display()
    )
}

fn file_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("{} has no UTF-8 name", path.display()))
}

fn remove(path: &Path) -> u64 {
    removed(path).unwrap_or_else(|error| {
        warn!("{error:#}; it stays in the build directory");
        0
    })
}

fn removed(path: &Path) -> Result<u64> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if metadata.is_dir() {
        let bytes = size(path)?;
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
        return Ok(bytes);
    }
    fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    Ok(metadata.len())
}

fn size(dir: &Path) -> Result<u64> {
    let mut bytes = 0_u64;
    for path in entries(dir)? {
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let held = if metadata.is_dir() {
            size(&path)?
        } else {
            metadata.len()
        };
        bytes = bytes.saturating_add(held);
    }
    Ok(bytes)
}

fn root_subdirectories(dir: &Path) -> Result<Vec<PathBuf>> {
    filter_directories(root_entries(dir)?)
}

fn subdirectories(dir: &Path) -> Result<Vec<PathBuf>> {
    filter_directories(entries(dir)?)
}

fn filter_directories(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for path in paths {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => found.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }
    Ok(found)
}

fn root_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let listing = fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))?;
    collect_entries(dir, listing)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("listing {}", dir.display())),
    };
    collect_entries(dir, listing)
}

fn collect_entries(dir: &Path, listing: fs::ReadDir) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in listing {
        match entry {
            Ok(entry) => paths.push(entry.path()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("listing {}", dir.display())),
        }
    }
    Ok(paths)
}

impl BuildTree {
    pub(super) fn built_after(&self, dir: &Path, time: SystemTime) -> Result<bool> {
        for profile in self.profiles(dir)? {
            for unit in self.fingerprint_dirs(&profile)? {
                for file in entries(&unit)? {
                    let written = match fs::symlink_metadata(&file) {
                        Ok(metadata) => metadata
                            .modified()
                            .with_context(|| format!("reading {}", file.display()))?,
                        Err(error) if error.kind() == ErrorKind::NotFound => continue,
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("reading {}", file.display()));
                        }
                    };
                    if written > time {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// # Errors
    /// Returns an error for an unreadable or unknown Cargo layout.
    pub fn collect(&self, dir: &Path, window: Duration) -> Result<()> {
        let Some(_cargo) = self.cache.locks.hold_cargo_locks(dir)? else {
            info!(path = %dir.display(), "keeping build units while Cargo holds a profile");
            return Ok(());
        };
        let started = Instant::now();
        let mut units = Vec::new();
        let mut builds = Vec::new();
        for profile in self.profiles(dir)? {
            self.read_profile(&profile, &mut units, &mut builds)?;
        }
        let live = live_units(&units, &builds, window);
        let mut bytes = self.scratch(dir)?;
        let mut dead: BTreeMap<&Path, BTreeSet<&str>> = BTreeMap::new();
        for (index, unit) in units.iter().enumerate() {
            if !live.contains(&index) {
                bytes = bytes.saturating_add(remove(&unit.fingerprint_dir));
                match &unit.layout {
                    CargoLayout::Legacy { profile_dir } => {
                        dead.entry(profile_dir.as_path())
                            .or_default()
                            .insert(unit.hash.as_str());
                    }
                    CargoLayout::UnitDir { unit_dir, .. } => {
                        bytes = bytes.saturating_add(remove(unit_dir));
                    }
                }
            }
        }
        for (profile, hashes) in &dead {
            for (hash, path) in self.unit_paths(profile)? {
                if hashes.contains(hash.as_str()) {
                    bytes = bytes.saturating_add(remove(&path));
                }
            }
        }
        info!(
            "build directory {}: {} of {} units no build asks for removed, {bytes} bytes freed, {:.1} s",
            dir.display(),
            units.len().saturating_sub(live.len()),
            units.len(),
            started.elapsed().as_secs_f64()
        );
        Ok(())
    }

    fn fingerprint_dirs(&self, profile: &Path) -> Result<Vec<PathBuf>> {
        let mut dirs = entries(&profile.join(".fingerprint"))?;
        for unit_dir in self.unit_build_dirs(profile)? {
            dirs.push(unit_dir.fingerprint_dir);
        }
        Ok(dirs)
    }

    fn has_unit_build_dirs(&self, profile: &Path) -> Result<bool> {
        Ok(!self.unit_build_dirs(profile)?.is_empty())
    }

    fn profiles(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut candidates = vec![dir.to_path_buf()];
        for top in root_subdirectories(dir)? {
            if self.cache.path_evicting(&top) {
                continue;
            }
            for nested in subdirectories(&top)? {
                if !self.cache.path_evicting(&nested) {
                    candidates.push(nested);
                }
            }
            candidates.push(top);
        }
        let mut found = Vec::new();
        for candidate in candidates {
            if candidate.join(".fingerprint").is_dir() || self.has_unit_build_dirs(&candidate)? {
                found.push(candidate);
            }
        }
        Ok(found)
    }

    fn read_profile(
        &self,
        profile: &Path,
        units: &mut Vec<UnitDir>,
        builds: &mut Vec<Build>,
    ) -> Result<()> {
        for directory in entries(&profile.join(".fingerprint"))? {
            let name = file_name(&directory)?;
            let Some((package, hash)) = name
                .rsplit_once('-')
                .filter(|(_, hash)| is_hash(hash, self.hash_len))
            else {
                bail!(unknown(
                    &directory,
                    "a unit directory named <package>-<16 hex digits>"
                ));
            };
            let unit = units.len();
            units.push(UnitDir {
                package: package.to_owned(),
                hash: hash.to_owned(),
                layout: CargoLayout::Legacy {
                    profile_dir: profile.to_owned(),
                },
                fingerprint_dir: directory.clone(),
            });
            read_unit_builds(unit, &directory, builds)?;
        }

        for unit_dir in self.unit_build_dirs(profile)? {
            let unit = units.len();
            units.push(UnitDir {
                package: unit_dir.package,
                hash: unit_dir.hash,
                layout: CargoLayout::UnitDir {
                    profile_dir: profile.to_owned(),
                    unit_dir: unit_dir.unit_root,
                },
                fingerprint_dir: unit_dir.fingerprint_dir.clone(),
            });
            read_unit_builds(unit, &unit_dir.fingerprint_dir, builds)?;
        }
        Ok(())
    }

    fn scratch(&self, dir: &Path) -> Result<u64> {
        let mut bytes = 0_u64;
        for target in self.targets(dir)? {
            let tmp = target.join(self.scratch_dir);
            if tmp.is_dir() {
                bytes = bytes.saturating_add(remove(&tmp));
            }
        }
        Ok(bytes)
    }

    pub(super) fn targets(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut targets: Vec<PathBuf> = root_subdirectories(dir)?
            .into_iter()
            .filter(|path| !self.cache.path_evicting(path))
            .collect();
        targets.push(dir.to_path_buf());
        Ok(targets)
    }

    fn unit_build_dirs(&self, profile: &Path) -> Result<Vec<UnitBuildDir>> {
        let mut found = Vec::new();
        for package_dir in subdirectories(&profile.join("build"))? {
            let package = file_name(&package_dir)?.to_owned();
            for unit_root in subdirectories(&package_dir)? {
                let hash = file_name(&unit_root)?;
                if !is_hash(hash, self.hash_len) {
                    continue;
                }
                let fingerprint_dir = unit_root.join("fingerprint");
                if fingerprint_dir.is_dir() {
                    found.push(UnitBuildDir {
                        package: package.clone(),
                        hash: hash.to_owned(),
                        unit_root,
                        fingerprint_dir,
                    });
                }
            }
        }
        Ok(found)
    }

    fn unit_paths(&self, profile: &Path) -> Result<Vec<(String, PathBuf)>> {
        let mut paths = Vec::new();
        for kind in ["build", "deps", "examples"] {
            for path in entries(&profile.join(kind))? {
                let hash = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.split('.').next())
                    .and_then(|stem| stem.rsplit_once('-'))
                    .map(|(_, hash)| hash)
                    .filter(|hash| is_hash(hash, self.hash_len))
                    .map(str::to_owned);
                if let Some(hash) = hash {
                    paths.push((hash, path));
                }
            }
        }
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{Duration, SystemTime},
    };

    use super::{super::tree::tests::TREE, filter_directories, read_build};

    struct Unit<'a> {
        package: &'a str,
        hash: &'a str,
        fingerprint: u64,
        features: &'a str,
        deps: &'a [u64],
        built: SystemTime,
    }

    impl Unit<'_> {
        fn write(&self, profile: &Path) -> Vec<PathBuf> {
            let crate_name = self.package.replace('-', "_");
            let kind = format!("lib-{crate_name}");
            let directory = profile
                .join(".fingerprint")
                .join(format!("{}-{}", self.package, self.hash));
            fs::create_dir_all(&directory).unwrap();
            let deps = self
                .deps
                .iter()
                .map(|dep| format!("[1,\"dep\",false,{dep}]"))
                .collect::<Vec<_>>()
                .join(",");
            fs::write(
                directory.join(format!("{kind}.json")),
                format!(
                    "{{\"rustc\":1,\"features\":{:?},\"declared_features\":\"\",\"target\":2,\
                     \"profile\":3,\"path\":4,\"deps\":[{deps}],\"local\":[],\"rustflags\":[],\
                     \"config\":0,\"compile_kind\":0}}",
                    self.features
                ),
            )
            .unwrap();
            let hash_file = directory.join(&kind);
            fs::write(&hash_file, hex(self.fingerprint)).unwrap();
            fs::File::options()
                .write(true)
                .open(&hash_file)
                .unwrap()
                .set_modified(self.built)
                .unwrap();
            let library = profile
                .join("deps")
                .join(format!("lib{crate_name}-{}.rlib", self.hash));
            fs::create_dir_all(library.parent().unwrap()).unwrap();
            fs::write(&library, "rlib").unwrap();
            vec![directory, library]
        }
    }

    fn hex(fingerprint: u64) -> String {
        fingerprint
            .to_le_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn at(hours: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + hours * 60 * 60)
    }

    #[test]
    fn collection_keeps_units_while_cargo_holds_the_profile() {
        use crate::lock::FileLock;

        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        fs::create_dir_all(&profile).unwrap();
        let lock = fs::File::create(profile.join(TREE.cache.locks.name)).unwrap();
        let _cargo = FileLock::try_exclusive(lock).unwrap();
        let old = Unit {
            package: "xtask",
            hash: "1111111111111111",
            fingerprint: 1,
            features: "[]",
            deps: &[],
            built: at(0),
        }
        .write(&profile);
        Unit {
            package: "xtask",
            hash: "2222222222222222",
            fingerprint: 2,
            features: "[]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(exist(&old));
    }

    fn exist(paths: &[PathBuf]) -> bool {
        paths.iter().all(|path| path.exists())
    }

    fn gone(paths: &[PathBuf]) -> bool {
        paths.iter().all(|path| !path.exists())
    }

    #[test]
    fn what_only_an_outbuilt_instance_reaches_goes() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let old_dep = Unit {
            package: "serde",
            hash: "00000000000000a1",
            fingerprint: 11,
            features: "[\"std\"]",
            deps: &[],
            built: at(0),
        }
        .write(&profile);
        let old_member = Unit {
            package: "kithara-stream",
            hash: "00000000000000b1",
            fingerprint: 12,
            features: "[]",
            deps: &[11],
            built: at(0),
        }
        .write(&profile);
        let new_dep = Unit {
            package: "serde",
            hash: "00000000000000a2",
            fingerprint: 21,
            features: "[\"std\"]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);
        let new_member = Unit {
            package: "kithara-stream",
            hash: "00000000000000b2",
            fingerprint: 22,
            features: "[]",
            deps: &[21],
            built: at(48),
        }
        .write(&profile);

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(gone(&old_member), "the outbuilt member goes");
        assert!(gone(&old_dep), "a dependency only it reached goes");
        assert!(exist(&new_member) && exist(&new_dep));
    }

    #[test]
    fn instances_built_within_the_window_of_the_newest_stay() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let earlier = Unit {
            package: "kithara-stream",
            hash: "00000000000000b1",
            fingerprint: 12,
            features: "[]",
            deps: &[],
            built: at(30),
        }
        .write(&profile);
        let newest = Unit {
            package: "kithara-stream",
            hash: "00000000000000b2",
            fingerprint: 22,
            features: "[]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(exist(&earlier) && exist(&newest));
    }

    #[test]
    fn a_dependency_a_kept_unit_reaches_stays_however_old() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let older_version = Unit {
            package: "rand",
            hash: "00000000000000c1",
            fingerprint: 31,
            features: "[]",
            deps: &[],
            built: at(0),
        }
        .write(&profile);
        Unit {
            package: "rand",
            hash: "00000000000000c2",
            fingerprint: 32,
            features: "[]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);
        Unit {
            package: "kithara-stream",
            hash: "00000000000000b2",
            fingerprint: 22,
            features: "[]",
            deps: &[31, 32],
            built: at(48),
        }
        .write(&profile);

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(exist(&older_version));
    }

    #[test]
    fn each_feature_set_keeps_its_own_newest_instance() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let flash_off = Unit {
            package: "kithara-stream",
            hash: "00000000000000b1",
            fingerprint: 12,
            features: "[]",
            deps: &[],
            built: at(0),
        }
        .write(&profile);
        let flash = Unit {
            package: "kithara-stream",
            hash: "00000000000000b2",
            fingerprint: 22,
            features: "[\"flash\"]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(exist(&flash_off) && exist(&flash));
    }

    #[test]
    fn an_invalidated_build_does_not_replace_a_completed_build() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let completed = Unit {
            package: "kithara-stream",
            hash: "00000000000000b1",
            fingerprint: 12,
            features: "[]",
            deps: &[],
            built: at(0),
        }
        .write(&profile);
        let invalidated = Unit {
            package: "kithara-stream",
            hash: "00000000000000b2",
            fingerprint: 22,
            features: "[]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);
        fs::write(invalidated[0].join("lib-kithara_stream"), "").unwrap();

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(exist(&completed));
        assert!(gone(&invalidated));
    }

    #[test]
    fn a_malformed_nonempty_fingerprint_removes_nothing() {
        for fingerprint in [" ", "1234", "not-a-cargo-hash"] {
            let dir = tempfile::tempdir().unwrap();
            let profile = dir.path().join("debug");
            let paths = Unit {
                package: "kithara-stream",
                hash: "00000000000000b1",
                fingerprint: 12,
                features: "[]",
                deps: &[],
                built: at(0),
            }
            .write(&profile);
            fs::write(paths[0].join("lib-kithara_stream"), fingerprint).unwrap();
            fs::create_dir_all(dir.path().join("tmp/run")).unwrap();

            let error = TREE
                .collect(dir.path(), Duration::from_secs(86400))
                .unwrap_err();

            assert!(format!("{error:#}").contains("a fingerprint of 16 hex digits"));
            assert!(exist(&paths));
            assert!(dir.path().join("tmp/run").is_dir());
        }
    }

    #[test]
    fn an_unknown_layout_removes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let old = Unit {
            package: "kithara-stream",
            hash: "00000000000000b1",
            fingerprint: 12,
            features: "[]",
            deps: &[],
            built: at(0),
        }
        .write(&profile);
        let new = Unit {
            package: "kithara-stream",
            hash: "00000000000000b2",
            fingerprint: 22,
            features: "[]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);
        fs::write(
            new[0].join("lib-kithara_stream.json"),
            "{\"deps\":\"elsewhere\"}",
        )
        .unwrap();

        let error = TREE
            .collect(dir.path(), Duration::from_secs(86400))
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("lib-kithara_stream.json"),
            "{error:#}"
        );
        assert!(exist(&old) && exist(&new));
    }

    #[test]
    fn unit_dir_layout_collects_superseded_units_and_keeps_live_ones() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        let write_unit = |package: &str, hash: &str, fingerprint: u64, built: SystemTime| {
            let root = profile.join("build").join(package).join(hash);
            let fp_dir = root.join("fingerprint");
            let out_dir = root.join("out");
            fs::create_dir_all(&fp_dir).unwrap();
            fs::create_dir_all(&out_dir).unwrap();
            let crate_name = package.replace('-', "_");
            let fp_file = fp_dir.join(format!("lib-{crate_name}"));
            fs::write(&fp_file, hex(fingerprint)).unwrap();
            fs::write(
                fp_dir.join(format!("lib-{crate_name}.json")),
                r#"{"features":"[]","deps":[]}"#,
            )
            .unwrap();
            fs::File::options()
                .write(true)
                .open(&fp_file)
                .unwrap()
                .set_modified(built)
                .unwrap();
            let artifact = out_dir.join(format!("lib{crate_name}-{hash}.rmeta"));
            fs::write(&artifact, b"rmeta").unwrap();
            (root, artifact)
        };

        let (old_root, old_artifact) = write_unit("target_gc", "00000000000000c1", 11, at(0));
        let (new_root, new_artifact) = write_unit("target_gc", "00000000000000c2", 22, at(48));

        assert!(TREE.built_after(dir.path(), at(24)).unwrap());
        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(!old_root.exists() && !old_artifact.exists());
        assert!(new_root.is_dir() && new_artifact.is_file());
    }

    #[test]
    fn test_scratch_goes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("tmp/run")).unwrap();

        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();

        assert!(!dir.path().join("tmp").exists());
    }

    #[test]
    fn profiles_skips_directories_under_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("debug");
        Unit {
            package: "kithara-stream",
            hash: "00000000000000b1",
            fingerprint: 12,
            features: "[]",
            deps: &[],
            built: at(48),
        }
        .write(&profile);

        let evicting_fp = dir
            .path()
            .join(format!("{}x", TREE.cache.evicting_prefix))
            .join("debug/build/icu_collections/c6de22f6cb7ea110/fingerprint");
        fs::create_dir_all(&evicting_fp).unwrap();
        let evicting_json = evicting_fp.join("a.json");
        fs::write(&evicting_json, "not-valid-json").unwrap();
        fs::write(evicting_fp.join("a"), "not-a-hash").unwrap();

        assert_eq!(TREE.profiles(dir.path()).unwrap(), vec![profile]);
        TREE.collect(dir.path(), Duration::from_secs(86400))
            .unwrap();
        assert!(evicting_json.is_file());
        assert!(TREE.profiles(&dir.path().join("missing-root")).is_err());
    }

    #[test]
    fn scan_ignores_entries_removed_between_readdir_and_read() {
        let dir = tempfile::tempdir().unwrap();
        let fp_dir = dir.path().join("fp");
        fs::create_dir_all(&fp_dir).unwrap();
        let hash_file = fp_dir.join("lib-kithara_stream");
        let record = fp_dir.join("lib-kithara_stream.json");
        fs::write(&hash_file, hex(12)).unwrap();
        fs::write(&record, r#"{"features":"[]","deps":[]}"#).unwrap();

        fs::remove_file(&record).unwrap();
        assert!(
            read_build(0, "lib-kithara_stream", &hash_file, &record)
                .unwrap()
                .is_none()
        );

        fs::remove_file(&hash_file).unwrap();
        assert!(
            read_build(0, "lib-kithara_stream", &hash_file, &record)
                .unwrap()
                .is_none()
        );

        let kept = dir.path().join("kept");
        let vanished = dir.path().join("vanished");
        fs::create_dir_all(&kept).unwrap();
        assert_eq!(
            filter_directories(vec![kept.clone(), vanished]).unwrap(),
            vec![kept]
        );
    }
}
