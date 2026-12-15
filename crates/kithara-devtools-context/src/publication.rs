use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::Path,
};

use anyhow::{Context as _, Result, ensure};

/// Replace a file with complete bytes staged at an exclusively created sibling.
///
/// Creation uses the platform's default file mode and umask. The caller owns
/// path selection, directories, validation, locks and any directory sync after
/// this function returns. An occupied staging path is never modified or removed.
/// After successful creation, failures close and best-effort remove the staging
/// file. The file is synced and closed before rename. Success means replacement
/// has committed; a later caller-owned directory sync may still fail.
///
/// # Errors
///
/// Returns a phase- and path-qualified error if the paths are not distinct
/// siblings, or creating, writing, syncing or renaming the staged file fails.
/// Before rename succeeds, the destination is left untouched.
pub fn replace_file(temporary: &Path, destination: &Path, bytes: &[u8]) -> Result<()> {
    ensure!(
        temporary.parent() == destination.parent() && temporary != destination,
        "file replacement requires distinct sibling paths: {} and {}",
        temporary.display(),
        destination.display()
    );
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .with_context(|| format!("create staged file {}", temporary.display()))?;
    let result: Result<()> = (|| {
        file.write_all(bytes)
            .with_context(|| format!("write staged file {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("sync staged file {}", temporary.display()))?;
        Ok(())
    })();
    drop(file);
    let result = result.and_then(|()| {
        fs::rename(temporary, destination).with_context(|| {
            format!(
                "publish staged file {} as {}",
                temporary.display(),
                destination.display()
            )
        })
    });
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Read as _, sync::mpsc, thread};

    use anyhow::Result;

    use super::replace_file;

    #[test]
    fn occupied_staging_preserves_both_files() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("record");
        let temporary = directory.path().join("record.tmp");
        fs::write(&path, b"committed")?;
        fs::write(&temporary, b"another writer")?;

        let error = replace_file(&temporary, &path, b"new").unwrap_err();

        assert!(format!("{error:#}").contains("create staged file"));
        assert_eq!(fs::read(path)?, b"committed");
        assert_eq!(fs::read(temporary)?, b"another writer");
        Ok(())
    }

    #[test]
    fn failed_rename_cleans_owned_staging() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("record");
        let temporary = directory.path().join("record.tmp");
        fs::create_dir(&path)?;
        fs::write(path.join("keep"), b"committed")?;

        let error = replace_file(&temporary, &path, b"new").unwrap_err();

        assert!(format!("{error:#}").contains("publish staged file"));
        assert!(!temporary.exists());
        assert_eq!(fs::read(path.join("keep"))?, b"committed");
        Ok(())
    }

    #[test]
    fn replacement_keeps_open_readers_on_committed_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("record");
        let temporary = directory.path().join("record.tmp");
        fs::write(&path, b"old")?;
        let mut reader = fs::File::open(&path)?;

        replace_file(&temporary, &path, b"new")?;

        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"old");
        assert_eq!(fs::read(path)?, b"new");
        assert!(!temporary.exists());
        Ok(())
    }

    #[test]
    fn concurrent_readers_see_only_complete_replacements() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("record");
        let temporary = directory.path().join("record.tmp");
        let old = vec![b'a'; 128 * 1024];
        let new = vec![b'b'; 128 * 1024];
        fs::write(&path, &old)?;
        let (ready_tx, ready_rx) = mpsc::channel();
        thread::scope(|scope| -> Result<()> {
            let reader_path = &path;
            let old_bytes = &old;
            let new_bytes = &new;
            let reader = scope.spawn(move || -> Result<()> {
                assert_eq!(fs::read(reader_path)?, *old_bytes);
                ready_tx.send(())?;
                for _ in 0..256 {
                    let observed = fs::read(reader_path)?;
                    assert!(observed == *old_bytes || observed == *new_bytes);
                }
                Ok(())
            });
            ready_rx.recv()?;
            for _ in 0..32 {
                replace_file(&temporary, &path, &new)?;
                replace_file(&temporary, &path, &old)?;
            }
            replace_file(&temporary, &path, &new)?;
            reader.join().expect("reader thread")?;
            assert_eq!(fs::read(&path)?, new);
            Ok(())
        })
    }

    #[test]
    fn replacement_rejects_non_siblings_and_the_destination_as_staging() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("record");
        fs::write(&path, b"committed")?;
        assert!(replace_file(&path, &path, b"new").is_err());
        let temporary = directory.path().join("other/record.tmp");
        assert!(replace_file(&temporary, &path, b"new").is_err());
        assert_eq!(fs::read(path)?, b"committed");
        Ok(())
    }
}
