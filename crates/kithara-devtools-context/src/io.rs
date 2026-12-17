use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    process,
};

use anyhow::{Context as _, Result, bail, ensure};
use tempfile::NamedTempFile;

use crate::lock::{FileLock, Wait};

/// Reject `path` if it exists as a symbolic link.
///
/// # Errors
///
/// Returns an error if `path` is a symbolic link or its metadata cannot be read.
pub fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("refusing symlinked path {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("inspect metadata for {}", path.display()))
        }
    }
}

fn verify_real_dir(path: &Path, label: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("inspect {label} at {}", path.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlinked {label} at {}",
        path.display()
    );
    ensure!(
        meta.file_type().is_dir(),
        "{label} path is not a directory: {}",
        path.display()
    );
    Ok(())
}

/// Ensure `target` is a real non-symlinked directory located inside `root`,
/// creating missing intermediate directories without removing prior contents.
///
/// # Errors
///
/// Returns an error if `target` escapes `root`, traverses a symlink, or
/// encounters a non-directory path component.
pub fn ensure_real_dir_within(root: &Path, target: &Path, label: &str) -> Result<()> {
    verify_real_dir(root, "workspace root")?;
    let rel = target.strip_prefix(root).with_context(|| {
        format!(
            "{label} path {} must stay inside {}",
            target.display(),
            root.display()
        )
    })?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        let part = match component {
            Component::Normal(part) => part,
            Component::CurDir => continue,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("invalid {label} path component in {}", target.display());
            }
        };
        current.push(part);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                verify_real_dir(&current, label)?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create {label} at {}", current.display()));
            }
        }
    }
    let root_canon =
        fs::canonicalize(root).with_context(|| format!("resolve root {}", root.display()))?;
    let target_canon = fs::canonicalize(&current)
        .with_context(|| format!("resolve {label} at {}", current.display()))?;
    ensure!(
        target_canon.starts_with(&root_canon),
        "resolved {label} {} escapes {}",
        target_canon.display(),
        root_canon.display()
    );
    Ok(())
}

/// Atomically publish `bytes` to `path` via a synced sibling temporary file,
/// rejecting symlinked destination files or parent directories.
///
/// # Errors
///
/// Returns an error if `path` or its parent is a symlink or persistence fails.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .context("atomic write requires a parent directory")?;
    verify_real_dir(parent, "destination directory")?;
    reject_symlink(path)?;
    let mut tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("create temp file in {}", parent.display()))?;
    tmp.write_all(bytes)
        .with_context(|| format!("write temp file for {}", path.display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("sync temp file for {}", path.display()))?;
    tmp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("publish {}", path.display()))?;
    Ok(())
}

/// Append one newline-terminated record to `path` and flush it to disk,
/// rejecting symlinked destination files.
///
/// # Errors
///
/// Returns an error if `path` is a symlink or opening, writing, or syncing fails.
pub fn append_line_synced(path: &Path, line: &str) -> Result<()> {
    reject_symlink(path)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("open ledger {}", path.display()))?;
    writeln!(file, "{line}").with_context(|| format!("append ledger {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("sync ledger {}", path.display()))
}

/// Acquire an exclusive advisory lock inside `directory`, rejecting symlinks.
///
/// # Errors
///
/// Returns an error if `directory` or the lock file is a symlink or locking fails.
pub fn lock_publication(directory: &Path, lock_name: &str, subject: &str) -> Result<FileLock> {
    verify_real_dir(directory, "publication directory")?;
    let lock_path = directory.join(lock_name);
    reject_symlink(&lock_path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open publication lock {}", lock_path.display()))?;
    let holder = format!("pid={}", process::id());
    FileLock::exclusive(
        file,
        &Wait {
            subject,
            holder: &holder,
        },
    )
    .with_context(|| format!("acquire publication lock {}", lock_path.display()))
}

/// Resolves `.` and `..` lexically without touching the filesystem.
///
/// `Component::RootDir` and `Prefix` are kept as ordinary components so a path
/// that climbs within an absolute root stays absolute, while a leading relative
/// `..` with nothing to pop is dropped.
#[must_use]
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Workspace-relative display path using forward slashes.
///
/// Paths outside `root` are returned unchanged apart from separator normalization.
#[must_use]
pub fn relative_display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Write `content` to `path`.
///
/// # Errors
/// Returns an error when `path` cannot be written. The error names `action`
/// and the path so callers keep their diagnostic context.
pub fn write_text_file(path: &Path, content: &[u8], action: &str) -> Result<()> {
    fs::write(path, content).with_context(|| format!("{action} {}", path.display()))
}

/// Remove `path` when it exists.
///
/// # Errors
/// Returns an error when an existing `path` cannot be removed. The error names
/// the path. Absence is success.
pub fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// # Errors
/// Returns an error when `path` is not an existing directory.
pub fn ensure_existing_directory(path: &Path, label: &str) -> Result<()> {
    ensure!(
        path.is_dir(),
        "{label} directory does not exist: {}",
        path.display()
    );
    Ok(())
}

/// # Errors
/// Returns an error when `path` is not an existing file.
pub fn ensure_existing_file(path: &Path, label: &str) -> Result<()> {
    ensure!(path.is_file(), "{label} does not exist: {}", path.display());
    Ok(())
}

/// Read a UTF-8 artifact whose byte length must not exceed `max_bytes`.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or read, exceeds `max_bytes`,
/// or does not contain valid UTF-8.
pub fn read_bounded_utf8(path: &Path, max_bytes: u64, artifact: &str) -> Result<String> {
    let file =
        File::open(path).with_context(|| format!("open {artifact} at {}", path.display()))?;
    let length = file
        .metadata()
        .with_context(|| format!("read {artifact} metadata at {}", path.display()))?
        .len();
    if length > max_bytes {
        bail!(
            "{artifact} exceeds the deterministic limit of {max_bytes} bytes (observed {length}); the raw artifact was left untouched"
        );
    }
    let capacity = usize::try_from(length).context("artifact length does not fit in memory")?;
    let max_capacity =
        usize::try_from(max_bytes).context("artifact byte limit does not fit in memory")?;
    let read_capacity = capacity
        .checked_add(1)
        .context("artifact read capacity overflow")?;
    let mut bytes = Vec::with_capacity(read_capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {artifact} at {}", path.display()))?;
    if bytes.len() > max_capacity {
        bail!(
            "{artifact} exceeds the deterministic limit of {max_bytes} bytes; the raw artifact was left untouched"
        );
    }
    String::from_utf8(bytes).with_context(|| format!("{artifact} is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, thread};

    use super::{
        append_line_synced, atomic_write, ensure_real_dir_within, lock_publication,
        normalize_lexical_path, read_bounded_utf8, relative_display_path, write_text_file,
    };

    #[test]
    fn relative_display_path_normalizes_separators() {
        let root = Path::new("/repo");
        let path = Path::new("/repo/crates/demo/src/lib.rs");
        assert_eq!(relative_display_path(root, path), "crates/demo/src/lib.rs");
    }

    #[test]
    fn write_text_file_preserves_action_context() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("out.txt");
        write_text_file(&path, b"ok", "write similarity artifact:").expect("write");
        let missing = dir.path().join("missing/out.txt");
        let error = write_text_file(&missing, b"x", "write").expect_err("missing parent");
        let expected = format!("write {}", missing.display());
        assert!(
            error.to_string().contains(&expected),
            "unexpected: {error:#}"
        );
    }

    #[test]
    fn drops_current_directory_components() {
        assert_eq!(
            normalize_lexical_path(Path::new("a/./b/.")),
            Path::new("a/b")
        );
    }

    #[test]
    fn resolves_parent_directory_components() {
        assert_eq!(
            normalize_lexical_path(Path::new("a/b/../c")),
            Path::new("a/c")
        );
    }

    #[test]
    fn keeps_absolute_root_when_clamping_inside_it() {
        assert_eq!(
            normalize_lexical_path(Path::new("/a/../b")),
            Path::new("/b")
        );
    }

    #[test]
    fn drops_leading_relative_parent_when_nothing_remains() {
        assert_eq!(
            normalize_lexical_path(Path::new("../foo")),
            Path::new("foo")
        );
    }

    #[test]
    fn bounded_reader_rejects_oversized_artifact_without_modifying_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("artifact");
        fs::write(&path, "12345").expect("write fixture");

        let error = read_bounded_utf8(&path, 4, "fixture").expect_err("oversize must fail");

        assert!(
            error.to_string().contains("deterministic limit"),
            "{error:?}"
        );
        assert_eq!(fs::read_to_string(path).expect("read fixture"), "12345");
    }

    #[test]
    fn ensure_real_dir_within_retains_existing_files_and_rejects_escapes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let nested = root.join("target/quality-lab/profile");
        ensure_real_dir_within(root, &nested, "profile dir").expect("create real dir");
        atomic_write(&nested.join("prior.txt"), b"keep").expect("write prior");
        ensure_real_dir_within(root, &nested, "profile dir").expect("retain real dir");
        assert_eq!(fs::read(nested.join("prior.txt")).expect("read"), b"keep");

        assert!(ensure_real_dir_within(root, &root.join("target/../escape"), "escape").is_err());
        let file = root.join("regular-file");
        fs::write(&file, b"x").expect("file");
        assert!(ensure_real_dir_within(root, &file, "file").is_err());
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        #[test]
        fn atomic_write_append_and_dir_checks_reject_symlinks() {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            let outside = temp.path().join("outside");
            fs::create_dir(&outside).expect("outside");

            let sym_dir = root.join("linked");
            std::os::unix::fs::symlink(&outside, &sym_dir).expect("symlink dir");
            assert!(ensure_real_dir_within(root, &sym_dir.join("child"), "profile").is_err());
            assert!(!outside.join("child").exists());

            let real_dir = root.join("real");
            fs::create_dir(&real_dir).expect("real dir");
            let outside_file = outside.join("victim.txt");
            fs::write(&outside_file, b"untouched").expect("victim");
            let sym_file = real_dir.join("report.json");
            std::os::unix::fs::symlink(&outside_file, &sym_file).expect("symlink file");

            assert!(atomic_write(&sym_file, b"overwrite").is_err());
            assert!(append_line_synced(&sym_file, "line").is_err());
            assert_eq!(fs::read(&outside_file).expect("read"), b"untouched");

            let lock_link = real_dir.join(".pub.lock");
            std::os::unix::fs::symlink(&outside_file, &lock_link).expect("lock symlink");
            assert!(lock_publication(&real_dir, ".pub.lock", "test lock").is_err());
        }
    }

    #[test]
    fn lock_publication_serializes_concurrent_updates() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().to_path_buf();
        let counter_path = dir.join("counter.txt");
        atomic_write(&counter_path, b"0").expect("init counter");

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let dir = dir.clone();
                let counter_path = counter_path.clone();
                thread::spawn(move || {
                    for _ in 0..10 {
                        let _guard = lock_publication(&dir, ".test.lock", "counter test")
                            .expect("acquire lock");
                        let current: usize = fs::read_to_string(&counter_path)
                            .expect("read")
                            .trim()
                            .parse()
                            .expect("parse");
                        atomic_write(&counter_path, format!("{}\n", current + 1).as_bytes())
                            .expect("write");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("thread join");
        }
        let final_count: usize = fs::read_to_string(&counter_path)
            .expect("final read")
            .trim()
            .parse()
            .expect("parse");
        assert_eq!(final_count, 40);
    }
}
