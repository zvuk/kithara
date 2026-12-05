use std::{
    fs::{self, File, OpenOptions},
    io::{self, Error, ErrorKind, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    sync::OnceLock,
};

use fs4::FileExt;
use kithara_platform::time::{Duration, SystemTime};
use serde::Serialize;
use sha2::{Digest, Sha256};

mod consts {
    /// Leading digest bytes kept in an asset id. 128 bits: short enough to read in
    /// a path, wide enough that the build script's collision check never fires.
    pub(super) const ASSET_ID_BYTES: usize = 16;

    /// Seconds from the epoch to the instant every entry is dated to:
    /// 2000-01-01T00:00:00Z.
    pub(super) const WRITTEN_AT_SECS: u64 = 946_684_800;
}

/// Absolute store root, required at build time and optional as a runtime override.
pub const STORE_ENV: &str = "KITHARA_FIXTURE_CACHE";

/// Explicit fixture cache revision, shared by build-time and integration assets.
pub const CACHE_VERSION: &str = include_str!("../cache-version");

/// Entries this build refuses to reuse, whatever the cache already holds.
pub const REFRESH_ENV: &str = "KITHARA_FIXTURE_REFRESH";

/// The prepared entries a build discards before materializing.
///
/// Reuse is the default: a prepared entry is never rebuilt, because nothing
/// about a source or dependency edit changes an asset id. This is the lever
/// that rebuilds one anyway, without retiring the whole cache revision.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum Refresh {
    /// Reuse every prepared entry.
    #[default]
    Nothing,
    /// Rebuild the whole revision.
    Everything,
    /// Rebuild these names: an accessor `{func}_{case}`, or a producing
    /// function `{func}`, which stands for every case it registers.
    Named(Vec<String>),
}

impl Refresh {
    #[must_use]
    fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if raw.is_empty() {
            return Self::Nothing;
        }
        if raw.eq_ignore_ascii_case("all") {
            return Self::Everything;
        }
        Self::Named(
            raw.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    }

    /// The selection [`REFRESH_ENV`] asks this build for.
    ///
    /// An unset or blank parameter reuses everything, `all` rebuilds the whole
    /// revision, and anything else is a comma-separated list of accessor names
    /// and producing function names.
    #[must_use]
    pub fn requested() -> Self {
        let raw = std::env::var(REFRESH_ENV).unwrap_or_default();
        Self::parse(&raw)
    }

    /// Whether the entry `func` registers as `name` must be produced again.
    ///
    /// A producing function names its whole family: a format its assets are
    /// written in has one version for all of them, so its cases go stale
    /// together.
    #[must_use]
    pub fn selects(&self, func: &str, name: &str) -> bool {
        match self {
            Self::Nothing => false,
            Self::Everything => true,
            Self::Named(names) => names
                .iter()
                .any(|selected| selected == name || selected == func),
        }
    }
}

/// Stable identity of one asset case: `sha2-256(func || 0x00 || case)`.
///
/// The pair is unique by construction — every accessor lands in one flat
/// module, so two cases sharing both halves could not coexist there.
#[must_use]
pub fn asset_id(func: &str, case: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(func.as_bytes());
    hasher.update([0u8]);
    hasher.update(case.as_bytes());
    hex::encode(&hasher.finalize()[..consts::ASSET_ID_BYTES])
}

/// Identity of a case stored in an output format:
/// `sha2-256(func || 0x00 || case || 0x00 || format)`.
///
/// `format` is a sample the current code writes in that format. A format
/// change alters the sample and so re-addresses every case, while a build
/// still on the old format keeps reading its own entries.
#[must_use]
pub fn formatted_asset_id(func: &str, case: &str, format: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(func.as_bytes());
    hasher.update([0u8]);
    hasher.update(case.as_bytes());
    hasher.update([0u8]);
    hasher.update(format);
    hex::encode(&hasher.finalize()[..consts::ASSET_ID_BYTES])
}

/// Reads the explicitly configured persistent store root.
///
/// # Errors
///
/// Returns an error when the parameter is missing or is not an absolute path.
pub fn root_from_env() -> io::Result<PathBuf> {
    let root = std::env::var_os(STORE_ENV).map(PathBuf::from);
    root.filter(|path| path.is_absolute()).ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("set {STORE_ENV} to an absolute persistent directory shared by worktrees"),
        )
    })
}

/// Select the runtime store once, using the build root when no override is set.
///
/// # Errors
/// Returns an error if an explicit override is not an absolute path.
pub fn runtime_root() -> io::Result<&'static Path> {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    if let Some(root) = ROOT.get() {
        return Ok(root);
    }
    let root = if std::env::var_os(STORE_ENV).is_some() {
        root_from_env()?
    } else {
        PathBuf::from(env!("KITHARA_FIXTURE_CACHE"))
    };
    Ok(ROOT.get_or_init(|| root))
}

/// Exact store files selected for relocation to another executor.
#[derive(Debug, Serialize)]
pub struct StoreManifest {
    /// Explicit revision containing the selected files.
    pub revision: &'static str,
    /// Absolute runtime store root selected by this process.
    pub root: PathBuf,
    /// Sorted files, excluding producer locks and temporary writes.
    pub files: Vec<StoreFile>,
}

/// One immutable file's content identity and root-relative location.
#[derive(Debug, Serialize)]
pub struct StoreFile {
    /// Path relative to `StoreManifest::root`, including its revision.
    pub path: PathBuf,
    /// Lowercase SHA-256 digest of the complete file.
    pub sha256: String,
    /// Number of bytes covered by the digest.
    pub bytes: u64,
}

/// Inventory the current namespace, including nested HLS resources.
///
/// # Errors
/// Returns an error for unreadable files, symlinks, non-file entries or traversal.
pub fn manifest() -> io::Result<StoreManifest> {
    manifest_at(runtime_root()?)
}

fn manifest_at(root: &Path) -> io::Result<StoreManifest> {
    if !root.is_absolute()
        || root
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "fixture root must be absolute without traversal",
        ));
    }
    let revision = CACHE_VERSION.trim();
    let revision_path = Path::new(revision);
    if revision_path.components().count() != 1
        || !matches!(
            revision_path.components().next(),
            Some(Component::Normal(_))
        )
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "fixture revision must be one path component",
        ));
    }
    let namespace = namespace(root, revision);
    for directory in [root, namespace.as_path()] {
        if !fs::symlink_metadata(directory)?.file_type().is_dir() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "fixture directory is not a real directory: {}",
                    directory.display()
                ),
            ));
        }
    }
    let mut files = Vec::new();
    collect_files(root, &namespace, &mut files)?;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(StoreManifest {
        revision,
        files,
        root: root.to_path_buf(),
    })
}

fn collect_files(root: &Path, directory: &Path, files: &mut Vec<StoreFile>) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(root, &path, files)?;
        } else if kind.is_file() {
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, "fixture filename is not UTF-8")
            })?;
            if name.ends_with(".lock") || name.contains(".tmp.") {
                continue;
            }
            let relative = path.strip_prefix(root).map_err(Error::other)?;
            if !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "fixture path escapes its store",
                ));
            }
            let mut input = File::open(&path)?;
            let mut digest = Sha256::new();
            let mut bytes = 0_u64;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
                bytes += count as u64;
            }
            files.push(StoreFile {
                bytes,
                path: relative.to_path_buf(),
                sha256: hex::encode(digest.finalize()),
            });
        } else {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!(
                    "fixture entry is not a regular file or directory: {}",
                    path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Directory holding every entry of one explicit cache revision.
#[must_use]
pub fn namespace(root: &Path, fingerprint: &str) -> PathBuf {
    root.join(fingerprint)
}

/// Path of one single-file entry inside a namespace.
#[must_use]
pub fn entry_path(namespace: &Path, id: &str, ext: &str) -> PathBuf {
    namespace.join(format!("{id}.{ext}"))
}

/// Whether a complete entry is already present without reading its contents.
#[must_use]
pub fn has_entry(namespace: &Path, id: &str, ext: &str) -> bool {
    fs::metadata(entry_path(namespace, id, ext))
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() != 0)
}

/// Reads one entry. An empty file counts as absent — a half-written entry must
/// never be served.
#[must_use]
pub fn read_entry(namespace: &Path, id: &str, ext: &str) -> Option<Vec<u8>> {
    let bytes = fs::read(entry_path(namespace, id, ext)).ok()?;
    if bytes.is_empty() { None } else { Some(bytes) }
}

/// Writes one entry atomically: temporary file, `sync_all`, rename.
///
/// Every entry is dated to one fixed instant, so a build script that watches
/// it reads only its absence as a change, never a refill.
///
/// # Errors
///
/// Returns the underlying error when the namespace cannot be created or the
/// bytes cannot be written, dated, synced, or renamed into place.
pub fn write_entry(namespace: &Path, id: &str, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    fs::create_dir_all(namespace)?;
    let tmp_path = namespace.join(format!("{id}.{ext}.tmp.{}", std::process::id()));
    let write = (|| -> io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.set_modified(written_at())?;
        file.sync_all()
    })();
    if let Err(error) = write {
        drop(fs::remove_file(&tmp_path));
        return Err(error);
    }
    let final_path = entry_path(namespace, id, ext);
    fs::rename(&tmp_path, &final_path)?;
    Ok(final_path)
}

/// The instant every entry and stamp is dated to.
fn written_at() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(consts::WRITTEN_AT_SECS)
}

/// Writes the namespace's stamp unless it already holds `fingerprint`, dated
/// like an entry, and returns its path. A build script watches it to notice
/// the namespace's removal.
///
/// # Errors
///
/// Returns the underlying error when the stamp cannot be written or dated.
pub fn write_stamp(namespace: &Path, fingerprint: &str) -> io::Result<PathBuf> {
    let stamp = namespace.join(".stamp");
    if fs::read(&stamp).ok().as_deref() != Some(fingerprint.as_bytes()) {
        let mut file = File::create(&stamp)?;
        file.write_all(fingerprint.as_bytes())?;
        file.set_modified(written_at())?;
    }
    Ok(stamp)
}

/// Held while one entry is produced; serializes producers across processes.
#[must_use = "the lock must be held while the entry is produced"]
pub struct EntryLock {
    _file: File,
}

/// Takes the exclusive lock for one entry, creating the namespace if needed.
///
/// Callers must re-check the entry after acquiring the lock: a second producer
/// may have finished it while this one waited.
///
/// # Errors
///
/// Returns the underlying error when the namespace or the lock file cannot be
/// created, or when the lock cannot be taken.
pub fn lock_entry(namespace: &Path, id: &str) -> io::Result<EntryLock> {
    fs::create_dir_all(namespace)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(namespace.join(format!("{id}.lock")))?;
    FileExt::lock(&file)?;
    Ok(EntryLock { _file: file })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use tempfile::TempDir;

    use super::*;

    #[kithara::test(native)]
    fn a_blank_refresh_reuses_every_prepared_entry() {
        assert_eq!(Refresh::parse(""), Refresh::Nothing);
        assert_eq!(Refresh::parse("   "), Refresh::Nothing);
        assert!(!Refresh::parse("").selects("sine_wav", "sine_wav_a440_6s"));
    }

    #[kithara::test(native)]
    fn refresh_selects_all_or_the_named_accessors() {
        assert_eq!(Refresh::parse("ALL"), Refresh::Everything);
        assert!(Refresh::parse("all").selects("anything", "anything_at_all"));

        let named = Refresh::parse(" sine_wav_a440_6s , rhythm_wav_steady ,");
        assert_eq!(
            named,
            Refresh::Named(vec![
                String::from("sine_wav_a440_6s"),
                String::from("rhythm_wav_steady"),
            ])
        );
        assert!(named.selects("rhythm_wav", "rhythm_wav_steady"));
        assert!(!named.selects("sine_wav", "sine_wav_a440_2s"));

        let family = Refresh::parse("sine_wav");
        assert!(family.selects("sine_wav", "sine_wav_a440_6s"));
        assert!(family.selects("sine_wav", "sine_wav_a440_2s"));
        assert!(!family.selects("sine_mp3", "sine_mp3_a440_6s"));
    }

    #[kithara::test(native)]
    fn id_is_stable_and_separates_case_from_function() {
        let a = asset_id("sine_wav", "a440_6s");
        let same = asset_id("sine_wav", "a440_6s");
        let other_case = asset_id("sine_wav", "a440_2s");
        let other_func = asset_id("sine_mp3", "a440_6s");
        let swapped = asset_id("a440_6s", "sine_wav");

        assert_eq!(a, same);
        assert_ne!(a, other_case);
        assert_ne!(a, other_func);
        assert_ne!(a, swapped, "the separator must keep the halves apart");
        assert_eq!(a.len(), consts::ASSET_ID_BYTES * 2);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[kithara::test(native)]
    fn a_format_change_re_addresses_the_case() {
        let plain = asset_id("rhythm_expected_analysis", "house_124_aligned");
        let v6 = formatted_asset_id("rhythm_expected_analysis", "house_124_aligned", b"KA\x06");
        let v7 = formatted_asset_id("rhythm_expected_analysis", "house_124_aligned", b"KA\x07");

        assert_ne!(v6, v7, "a new format must not reuse the old entry");
        assert_eq!(
            v7,
            formatted_asset_id("rhythm_expected_analysis", "house_124_aligned", b"KA\x07"),
        );
        assert_ne!(plain, v7);
        assert_ne!(
            formatted_asset_id("rhythm_expected_analysis", "house_124_aligned", b""),
            plain,
            "an empty sample still separates from an unformatted id",
        );
        assert_eq!(v7.len(), consts::ASSET_ID_BYTES * 2);
    }

    #[kithara::test(native)]
    fn entry_path_lives_under_the_fingerprint_namespace() {
        let root = Path::new("root");
        let namespace = namespace(root, "0123456789abcdef");
        let path = entry_path(&namespace, "deadbeef", "wav");

        assert!(path.starts_with(root.join("0123456789abcdef")));
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("deadbeef.wav"),
        );
    }

    #[kithara::test(native)]
    fn roundtrip_write_then_read() {
        let dir = TempDir::new().expect("temp dir");
        let namespace = dir.path().join("fingerprint");

        assert!(read_entry(&namespace, "id", "wav").is_none());
        let written = write_entry(&namespace, "id", "wav", b"payload").expect("write entry");
        assert_eq!(written, entry_path(&namespace, "id", "wav"));
        assert!(has_entry(&namespace, "id", "wav"));
        assert_eq!(
            read_entry(&namespace, "id", "wav").as_deref(),
            Some(b"payload".as_slice()),
        );
    }

    #[kithara::test(native)]
    fn empty_entry_is_a_miss() {
        let dir = TempDir::new().expect("temp dir");
        let namespace = dir.path().join("fingerprint");
        write_entry(&namespace, "id", "wav", b"").expect("write empty entry");

        assert!(!has_entry(&namespace, "id", "wav"));
        assert!(read_entry(&namespace, "id", "wav").is_none());
    }

    #[kithara::test(native)]
    fn write_leaves_no_temporary_behind() {
        let dir = TempDir::new().expect("temp dir");
        let namespace = dir.path().join("fingerprint");
        write_entry(&namespace, "id", "wav", b"payload").expect("write entry");

        let leftovers: Vec<_> = fs::read_dir(&namespace)
            .expect("read namespace")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();

        assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
    }

    /// A build script watches entries and the stamp by date, and a date its
    /// own run wrote would read as a change on the next build, so every write
    /// dates them to one instant and a rewrite changes only their bytes.
    #[kithara::test(native)]
    fn entries_and_the_stamp_keep_one_date_across_rewrites() {
        let dir = TempDir::new().expect("temp dir");
        let namespace = dir.path().join("fingerprint");
        let date = |path: &Path| {
            fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .expect("read the date")
        };
        let entry = write_entry(&namespace, "id", "wav", b"one").expect("write entry");
        let stamp = write_stamp(&namespace, "v1").expect("write stamp");

        assert_eq!(date(&entry), written_at());
        assert_eq!(date(&stamp), written_at());

        write_entry(&namespace, "id", "wav", b"two").expect("rewrite entry");
        write_stamp(&namespace, "v2").expect("rewrite stamp");

        assert_eq!(date(&entry), written_at());
        assert_eq!(date(&stamp), written_at());
        assert_eq!(fs::read(&entry).expect("read entry"), b"two");
        assert_eq!(fs::read(&stamp).expect("read stamp"), b"v2");
    }

    #[kithara::test(native)]
    fn entry_lock_is_exclusive_and_released_on_drop() {
        let dir = TempDir::new().expect("temp dir");
        let namespace = dir.path().join("fingerprint");
        let held = lock_entry(&namespace, "id").expect("take entry lock");
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(namespace.join("id.lock"))
            .expect("open the lock file a second time");

        assert!(
            matches!(
                FileExt::try_lock(&contender),
                Err(fs4::TryLockError::WouldBlock)
            ),
            "the entry lock must exclude a second producer",
        );

        drop(held);
        FileExt::try_lock(&contender).expect("the entry lock must release with its file handle");
    }

    #[kithara::test(native)]
    fn configured_root_is_absolute() {
        let root = root_from_env().expect("configured persistent fixture root");
        assert!(root.is_absolute());
        assert_eq!(Some(root.into_os_string()), std::env::var_os(STORE_ENV));
    }

    #[kithara::test(native)]
    fn manifest_covers_nested_payloads_and_rejects_unsafe_paths() {
        let root = TempDir::new().expect("temporary store");
        let namespace = namespace(root.path(), CACHE_VERSION.trim());
        fs::create_dir_all(namespace.join("hls")).expect("HLS directory");
        fs::write(namespace.join("z.wav"), b"abc").expect("fixture body");
        fs::write(namespace.join("hls/segment.m4s"), b"hello").expect("HLS segment");
        fs::write(namespace.join("z.wav.lock"), b"lock").expect("producer lock");
        fs::write(namespace.join("z.wav.tmp.17"), b"partial").expect("temporary write");

        let manifest = manifest_at(root.path()).expect("store manifest");
        assert_eq!(manifest.root, root.path());
        assert_eq!(manifest.revision, CACHE_VERSION.trim());
        assert_eq!(manifest.files.len(), 2);
        assert_eq!(
            manifest.files[0].path,
            Path::new(CACHE_VERSION.trim()).join("hls/segment.m4s")
        );
        assert_eq!(manifest.files[0].bytes, 5);
        assert_eq!(
            manifest.files[0].sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(
            manifest.files[1].path,
            Path::new(CACHE_VERSION.trim()).join("z.wav")
        );
        assert_eq!(manifest.files[1].bytes, 3);
        assert_eq!(
            manifest.files[1].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(manifest_at(&root.path().join("..")).is_err());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(namespace.join("z.wav"), namespace.join("redirect"))
                .expect("symlink fixture");
            assert!(manifest_at(root.path()).is_err());
        }
    }
}
