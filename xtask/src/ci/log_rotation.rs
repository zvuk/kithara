use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

/// Rotates a `.log` file in place once it exceeds `limit_bytes`, keeping up to
/// five numbered generations and truncating the active file in place so writers
/// holding append file descriptors continue writing to the same inode.
pub(super) fn rotate_log(
    path: &Path,
    limit_bytes: u64,
    remove_oldest: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    const MAX_ROTATED_LOGS: usize = 5;
    if path.extension().and_then(|extension| extension.to_str()) != Some("log") {
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading log metadata {}", path.display()));
        }
    };
    if metadata.len() <= limit_bytes {
        return Ok(());
    }
    let log = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("opening log for rotation {}", path.display()))?;
    let numbered = |number| PathBuf::from(format!("{}.{number}", path.display()));
    remove_oldest(&numbered(MAX_ROTATED_LOGS))?;
    for number in (1..MAX_ROTATED_LOGS).rev() {
        let source = numbered(number);
        if source.exists() {
            fs::rename(&source, numbered(number + 1))
                .with_context(|| format!("rotating log {}", source.display()))?;
        }
    }
    fs::copy(path, numbered(1))
        .with_context(|| format!("copying rotated log {}", path.display()))?;
    log.set_len(0)
        .with_context(|| format!("truncating rotated log {}", path.display()))?;
    Ok(())
}

/// Removes a rotated archive if it exists, treating absence as a no-op.
pub(super) fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("removing rotated log {}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_oversized_log_and_shifts_five_generations() {
        let directory = tempfile::tempdir().unwrap();
        let active = directory.path().join("bridge.log");
        fs::write(&active, b"current log entry").unwrap();
        for generation in 1..=5 {
            fs::write(
                directory.path().join(format!("bridge.log.{generation}")),
                format!("gen-{generation}"),
            )
            .unwrap();
        }

        rotate_log(&active, 4, remove_file_if_exists).unwrap();

        assert_eq!(fs::read(&active).unwrap(), b"");
        assert_eq!(
            fs::read(directory.path().join("bridge.log.1")).unwrap(),
            b"current log entry"
        );
        for generation in 1..=4 {
            assert_eq!(
                fs::read_to_string(
                    directory
                        .path()
                        .join(format!("bridge.log.{}", generation + 1))
                )
                .unwrap(),
                format!("gen-{generation}")
            );
        }
        assert!(!directory.path().join("bridge.log.6").exists());
    }

    #[test]
    fn leaves_small_missing_and_non_log_files_untouched() {
        let directory = tempfile::tempdir().unwrap();
        let small = directory.path().join("small.log");
        let note = directory.path().join("notes.txt");
        let missing = directory.path().join("missing.log");
        fs::write(&small, b"ok").unwrap();
        fs::write(&note, b"larger than limit").unwrap();

        rotate_log(&small, 10, remove_file_if_exists).unwrap();
        rotate_log(&note, 0, remove_file_if_exists).unwrap();
        rotate_log(&missing, 0, remove_file_if_exists).unwrap();

        assert_eq!(fs::read(&small).unwrap(), b"ok");
        assert!(!directory.path().join("small.log.1").exists());
        assert_eq!(fs::read(&note).unwrap(), b"larger than limit");
        assert!(!directory.path().join("notes.txt.1").exists());
        assert!(!missing.exists());
    }

    #[test]
    fn fails_when_log_cannot_be_opened_for_writing() {
        let directory = tempfile::tempdir().unwrap();
        let broken = directory.path().join("broken.log");
        fs::create_dir_all(broken.join("child")).unwrap();

        let error = rotate_log(&broken, 0, remove_file_if_exists).unwrap_err();

        assert!(error.to_string().contains("opening log for rotation"));
    }
}
