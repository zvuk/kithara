use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;
use tracing::{info, warn};

use super::BuildTree;

type Contents = BTreeMap<String, String>;

#[derive(Debug)]
struct Stamped {
    blob: String,
    mtime: SystemTime,
}

#[derive(Debug)]
pub struct Claim {
    tree: &'static BuildTree,
    checkout: PathBuf,
    record: PathBuf,
    stamped: BTreeMap<String, Stamped>,
    before: BTreeMap<String, (SystemTime, SystemTime)>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let checkout = &self.checkout;
        let untouched = |path: &str, given: SystemTime| {
            fs::metadata(checkout.join(path))
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|mtime| mtime == given)
        };
        self.stamped
            .retain(|path, entry| untouched(path, entry.mtime));
        if let Err(error) = self.tree.write(&self.record, &self.stamped, false) {
            warn!("{error:#}; the next claim of this build directory stamps every file");
        }
        for (path, &(was, given)) in &self.before {
            if untouched(path, given)
                && let Err(error) = self.tree.stamp(&checkout.join(path), was)
            {
                warn!("{error:#}; a build that claims nothing can trust its stamp");
            }
        }
    }
}

fn directory_stamps(
    stamped: &BTreeMap<String, Stamped>,
    gone: &[&String],
    now: SystemTime,
) -> BTreeMap<String, SystemTime> {
    let mut directories = BTreeMap::new();
    for (path, entry) in stamped {
        for directory in directories_of(path) {
            let newest = directories.entry(directory).or_insert(entry.mtime);
            *newest = (*newest).max(entry.mtime);
        }
    }
    for path in gone {
        for directory in directories_of(path) {
            if let Some(at) = directories.get_mut(&directory) {
                *at = now;
            }
        }
    }
    directories
}

fn directories_of(path: &str) -> impl Iterator<Item = String> + '_ {
    Path::new(path)
        .ancestors()
        .skip(1)
        .map(|directory| directory.to_string_lossy().into_owned())
}

fn list(checkout: &Path) -> Result<Contents> {
    let mut contents = parse_stage(&git(checkout, &["ls-files", "--stage", "-z"])?);
    let changed = git(
        checkout,
        &[
            "ls-files",
            "--modified",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    let mut present = Vec::new();
    for path in changed.split('\0').filter(|path| !path.is_empty()) {
        contents.remove(path);
        let is_file =
            fs::symlink_metadata(checkout.join(path)).is_ok_and(|metadata| metadata.is_file());
        if is_file && !path.contains('\n') && !present.contains(&path) {
            present.push(path);
        }
    }
    if present.is_empty() {
        return Ok(contents);
    }
    let mut args = vec!["hash-object", "--"];
    args.extend(present.iter());
    let blobs = git(checkout, &args)?;
    for (path, blob) in present.into_iter().zip(blobs.lines()) {
        contents.insert(path.to_owned(), blob.to_owned());
    }
    Ok(contents)
}

fn git(checkout: &Path, args: &[&str]) -> Result<String> {
    let output = crate::git::workspace_command()?
        .current_dir(checkout)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} in {} failed: {}",
            args.join(" "),
            checkout.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_stage(listed: &str) -> Contents {
    let mut contents = Contents::new();
    for entry in listed.split('\0') {
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut meta = meta.split(' ');
        let (Some(mode), Some(blob)) = (meta.next(), meta.next()) else {
            continue;
        };
        if mode == "120000" || mode == "160000" || path.contains('\n') {
            continue;
        }
        contents
            .entry(path.to_owned())
            .and_modify(|blobs| {
                blobs.push(',');
                blobs.push_str(blob);
            })
            .or_insert_with(|| blob.to_owned());
    }
    contents
}

impl BuildTree {
    /// # Errors
    /// Returns an error if restore is incomplete or source stamps cannot be recorded.
    pub fn claim(&'static self, checkout: &Path, dir: &Path) -> Result<Claim> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        ensure!(
            !(self.restoring)(dir)?,
            "cannot claim an incomplete target restore"
        );
        let record = dir.join(self.record);
        let provenance = dir.join(self.provenance);
        let recorded = if provenance.is_file() {
            let recorded = self.trusted(dir, &provenance)?;
            fs::remove_file(&provenance)?;
            recorded
        } else {
            self.trusted(dir, &record)?
        };
        let now = SystemTime::now();
        let mut stamped = BTreeMap::new();
        let mut before = BTreeMap::new();
        let mut kept = 0_usize;
        let listed = list(checkout)?;
        let gone: Vec<&String> = recorded
            .keys()
            .filter(|path| !listed.contains_key(*path))
            .collect();
        for (path, blob) in listed {
            let at = match recorded.get(&path) {
                Some(entry) if entry.blob == blob => {
                    kept += 1;
                    entry.mtime
                }
                _ => now,
            };
            let (was, mtime) = self.stamp(&checkout.join(&path), at)?;
            before.insert(path.clone(), (was, mtime));
            stamped.insert(path, Stamped { blob, mtime });
        }
        for (directory, at) in directory_stamps(&stamped, &gone, now) {
            let stamps = self.stamp(&checkout.join(&directory), at)?;
            before.insert(directory, stamps);
        }
        self.write(&record, &stamped, true)?;
        info!(
            "build directory {}: {kept} of {} files keep the stamp it built them with",
            dir.display(),
            stamped.len()
        );
        Ok(Claim {
            tree: self,
            checkout: checkout.to_path_buf(),
            record,
            stamped,
            before,
        })
    }

    /// # Errors
    /// Returns an error if the settled record cannot be read or removed.
    pub fn invalidate_settled_record(&self, dir: &Path) -> Result<()> {
        let record = dir.join(self.record);
        let bytes = match fs::read(&record) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("read source record before restore"),
        };
        if bytes.split(|byte| *byte == b'\n').next() == Some(self.settled.as_bytes()) {
            fs::remove_file(&record).context("invalidate settled source record before restore")?;
        }
        Ok(())
    }

    fn parse(&self, text: &str) -> Result<(bool, BTreeMap<String, Stamped>)> {
        let mut lines = text.split('\n').filter(|line| !line.is_empty());
        let settled = match lines.next() {
            Some(state) if state == self.settled => true,
            Some(state) if state == self.held => false,
            header => bail!(
                "a record opens with `{}` or `{}`, not {header:?}",
                self.settled,
                self.held
            ),
        };
        let mut recorded = BTreeMap::new();
        for line in lines {
            let mut fields = line.splitn(4, '\t');
            let (Some(blob), Some(seconds), Some(nanos), Some(path)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                bail!(
                    "a record line is `<blob>\\t<seconds>\\t<nanoseconds>\\t<path>`, not {line:?}"
                );
            };
            let since = Duration::new(
                seconds
                    .parse()
                    .with_context(|| format!("seconds in {line:?}"))?,
                nanos
                    .parse()
                    .with_context(|| format!("nanoseconds in {line:?}"))?,
            );
            recorded.insert(
                path.to_owned(),
                Stamped {
                    blob: blob.to_owned(),
                    mtime: SystemTime::UNIX_EPOCH + since,
                },
            );
        }
        Ok((settled, recorded))
    }

    /// # Errors
    /// Returns an error if the source record cannot be read or published.
    pub fn snapshot_provenance(
        &self,
        checkout: &Path,
        dir: &Path,
        destination: &Path,
    ) -> Result<bool> {
        let record = dir.join(self.record);
        let text = match fs::read_to_string(&record) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("read snapshot publisher stamps"),
        };
        let (settled, mut recorded) = self.parse(&text)?;
        if settled {
            recorded = self.trusted(dir, &record)?;
        } else {
            recorded.retain(|path, entry| {
                fs::metadata(checkout.join(path))
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|mtime| mtime == entry.mtime)
            });
        }
        if !recorded.is_empty() {
            let contents = list(checkout)?;
            recorded.retain(|path, entry| contents.get(path) == Some(&entry.blob));
        }
        self.write(destination, &recorded, false)?;
        Ok(true)
    }

    fn stamp(&self, path: &Path, at: SystemTime) -> Result<(SystemTime, SystemTime)> {
        let modified = || {
            fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .with_context(|| format!("reading {}", path.display()))
        };
        let mtime = modified()?;
        if mtime == at {
            return Ok((mtime, at));
        }
        (self.set_mtime)(path, at).with_context(|| format!("stamping {}", path.display()))?;
        Ok((mtime, modified()?))
    }

    fn trusted(&self, dir: &Path, record: &Path) -> Result<BTreeMap<String, Stamped>> {
        let text = match fs::read_to_string(record) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", record.display()));
            }
        };
        let (settled, recorded) = self
            .parse(&text)
            .with_context(|| format!("reading {}", record.display()))?;
        if !settled {
            info!(
                "build directory {}: no job settled its last claim, so every file is stamped",
                dir.display()
            );
            return Ok(BTreeMap::new());
        }
        let written = fs::metadata(record)
            .and_then(|metadata| metadata.modified())
            .with_context(|| format!("reading {}", record.display()))?;
        if self.built_after(dir, written)? {
            info!(
                "build directory {}: built in after its record was settled, so every file is stamped",
                dir.display()
            );
            return Ok(BTreeMap::new());
        }
        Ok(recorded)
    }

    fn write(&self, record: &Path, stamped: &BTreeMap<String, Stamped>, held: bool) -> Result<()> {
        let header = if held { self.held } else { self.settled };
        let mut lines = vec![header.to_owned()];
        for (path, entry) in stamped {
            let since = entry
                .mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .with_context(|| format!("{path} is stamped before 1970"))?;
            lines.push(format!(
                "{}\t{}\t{}\t{path}",
                entry.blob,
                since.as_secs(),
                since.subsec_nanos()
            ));
        }
        lines.push(String::new());
        let parent = record
            .parent()
            .context("a source record has a parent directory")?;
        let mut temporary = NamedTempFile::new_in(parent)
            .with_context(|| format!("stage source record in {}", parent.display()))?;
        temporary
            .write_all(lines.join("\n").as_bytes())
            .with_context(|| format!("write source record for {}", record.display()))?;
        temporary
            .as_file()
            .sync_all()
            .with_context(|| format!("sync source record for {}", record.display()))?;
        temporary
            .persist(record)
            .map_err(|error| error.error)
            .with_context(|| format!("replace source record {}", record.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tree::tests::TREE, *};

    #[test]
    fn writing_a_record_keeps_an_unrelated_staging_file() {
        let directory = tempfile::tempdir().unwrap();
        let record = directory.path().join(TREE.record);
        let partial = record.with_extension("partial");
        fs::write(&record, b"old committed record").unwrap();
        fs::write(
            &partial,
            b"interrupted staging bytes longer than the new record",
        )
        .unwrap();

        TREE.write(&record, &BTreeMap::new(), false).unwrap();

        assert_eq!(
            fs::read_to_string(&record).unwrap(),
            format!("{}\n", TREE.settled)
        );
        assert_eq!(
            fs::read(partial).unwrap(),
            b"interrupted staging bytes longer than the new record"
        );
    }

    #[test]
    fn the_listing_names_what_the_worktree_holds() {
        let checkout = tempfile::tempdir().unwrap();
        git(checkout.path(), &["init", "-q"]).unwrap();
        for (name, text) in [
            ("edited.rs", "before"),
            ("deleted.rs", "gone"),
            ("kept.rs", "same"),
        ] {
            fs::write(checkout.path().join(name), text).unwrap();
        }
        git(checkout.path(), &["add", "-A"]).unwrap();
        let root = checkout.path();
        fs::write(root.join("edited.rs"), "after").unwrap();
        fs::remove_file(root.join("deleted.rs")).unwrap();
        fs::write(root.join("untracked.rs"), "new").unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::write(root.join("ignored.log"), "noise").unwrap();

        let listed = list(root).unwrap();
        git(root, &["add", "-A"]).unwrap();

        assert_eq!(listed, list(root).unwrap());
        assert!(listed.contains_key("untracked.rs"));
        assert!(!listed.contains_key("deleted.rs"));
        assert!(!listed.contains_key("ignored.log"));
    }

    #[test]
    fn the_stage_listing_skips_links_and_submodules() {
        let listed = "100644 aaa 0\tsrc/lib.rs\x00120000 bbb 0\tlink\x00160000 ccc 0\tvendor\0";

        assert_eq!(
            parse_stage(listed),
            Contents::from([("src/lib.rs".to_owned(), "aaa".to_owned())])
        );
    }
}
