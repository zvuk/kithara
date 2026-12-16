use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::Path,
};

use anyhow::{Context as _, Result, ensure};

/// Replace a file with complete bytes staged at an exclusively created sibling.
///
/// Uses default mode and umask; an occupied staging path is never modified or removed. The caller
/// owns path selection, directories, validation, locks, and post-return directory sync. After
/// creation, failures close and best-effort remove the staging file. The file is synced and closed
/// before rename; success means replacement committed even if a later directory sync fails.
///
/// # Errors
///
/// Returns a phase- and path-qualified error if paths are not distinct siblings or create, write,
/// sync, or rename fails. Before rename succeeds, the destination is left untouched.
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

    use anyhow::{Result, bail, ensure};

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
        thread::scope(|scope| -> Result<()> {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (saw_both_tx, saw_both_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel::<()>();
            let reader_path = &path;
            let old_bytes = &old;
            let new_bytes = &new;
            let reader = scope.spawn(move || -> Result<()> {
                assert_eq!(fs::read(reader_path)?, *old_bytes);
                ready_tx.send(())?;
                let mut saw_old = false;
                let mut saw_new = false;
                let mut notified = false;
                loop {
                    let observed = fs::read(reader_path)?;
                    if observed == *old_bytes {
                        saw_old = true;
                    } else if observed == *new_bytes {
                        saw_new = true;
                    } else {
                        bail!(
                            "observed incomplete replacement of {} bytes",
                            observed.len()
                        );
                    }
                    if saw_old && saw_new && !notified {
                        let _ = saw_both_tx.send(());
                        notified = true;
                    }
                    if done_rx.try_recv() != Err(mpsc::TryRecvError::Empty) {
                        break;
                    }
                }
                ensure!(
                    saw_old && saw_new,
                    "reader must observe both committed versions during active publication"
                );
                Ok(())
            });
            let publish = (|| -> Result<()> {
                ready_rx.recv()?;
                let mut rounds = 0usize;
                let mut reader_saw_both = false;
                while rounds < 32 || !reader_saw_both {
                    replace_file(&temporary, &path, &new)?;
                    replace_file(&temporary, &path, &old)?;
                    rounds += 1;
                    match saw_both_rx.try_recv() {
                        Ok(()) => reader_saw_both = true,
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                }
                replace_file(&temporary, &path, &new)?;
                Ok(())
            })();
            drop(done_tx);
            let reader_result = reader.join().expect("reader thread");
            publish?;
            reader_result?;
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
