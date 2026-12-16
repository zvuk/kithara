use std::{
    borrow::Borrow,
    collections::HashMap,
    convert::Infallible,
    hash::Hash,
    io,
    path::{Path, PathBuf},
    result::Result as StdResult,
    sync::{Arc, Mutex, OnceLock, PoisonError, RwLock},
};

use anyhow::{Context as _, Result};
use kithara_devtools_context::common::scope::Scope;
use sha2::{Digest as _, Sha256};

use crate::{
    violation::Violation,
    walker::{relative_to, workspace_rs_files_scoped, workspace_text_files_scoped},
};

#[derive(Debug)]
struct SourceGeneration {
    digest: OnceLock<Option<[u8; 32]>>,
    text: StdResult<Arc<String>, (io::ErrorKind, String)>,
}

impl SourceGeneration {
    fn digest(&self) -> Option<[u8; 32]> {
        *self.digest.get_or_init(|| {
            self.text
                .as_ref()
                .ok()
                .map(|source| Sha256::digest(source.as_bytes()).into())
        })
    }

    fn from_read(result: io::Result<String>) -> Self {
        Self {
            text: result
                .map(Arc::new)
                .map_err(|err| (err.kind(), err.to_string())),
            digest: OnceLock::new(),
        }
    }

    fn from_text(text: Arc<String>) -> Self {
        Self {
            text: Ok(text),
            digest: OnceLock::new(),
        }
    }

    fn read(&self) -> io::Result<Arc<String>> {
        match &self.text {
            Ok(text) => Ok(Arc::clone(text)),
            Err((kind, message)) => Err(io::Error::new(*kind, message.clone())),
        }
    }

    fn text(&self) -> Option<Arc<String>> {
        self.text.as_ref().ok().cloned()
    }
}

#[derive(Debug)]
pub struct Scan {
    write_lock: Mutex<()>,
    /// The one file a view made by `for_file` holds.
    only: Option<Arc<Vec<PathBuf>>>,
    workspace_root: PathBuf,
    rs_files: RwLock<HashMap<Scope, Arc<Vec<PathBuf>>>>,
    sources: RwLock<HashMap<PathBuf, Arc<SourceGeneration>>>,
    text_files: RwLock<HashMap<Scope, Arc<Vec<PathBuf>>>>,
}

impl Scan {
    #[must_use]
    pub fn new(workspace_root: &Path) -> Self {
        Self {
            write_lock: Mutex::new(()),
            only: None,
            workspace_root: workspace_root.to_path_buf(),
            rs_files: RwLock::new(HashMap::new()),
            sources: RwLock::new(HashMap::new()),
            text_files: RwLock::new(HashMap::new()),
        }
    }

    /// A view of the workspace holding `path` alone.
    ///
    /// Every file list it answers is that one path, whatever scope is asked
    /// for, and its generation is the one this scan captured when the view was
    /// created. A check run over it judges that file and nothing else, which is
    /// what lets its verdict be kept per file.
    #[must_use]
    pub fn for_file(&self, path: &Path) -> Self {
        let alias = self.workspace_root.join(path);
        let generation = self.generation(path);
        let mut sources = HashMap::from([(alias.clone(), Arc::clone(&generation))]);
        if let Ok(canonical) = std::fs::canonicalize(&alias) {
            sources.insert(canonical, generation);
        }
        Self {
            write_lock: Mutex::new(()),
            only: Some(Arc::new(vec![path.to_path_buf()])),
            workspace_root: self.workspace_root.clone(),
            rs_files: RwLock::new(HashMap::new()),
            sources: RwLock::new(sources),
            text_files: RwLock::new(HashMap::new()),
        }
    }

    fn generation(&self, path: &Path) -> Arc<SourceGeneration> {
        let alias = self.workspace_root.join(path);
        if let Some(hit) = self
            .sources
            .read()
            .ok()
            .and_then(|map| map.get(&alias).cloned())
        {
            return hit;
        }
        let canonical = std::fs::canonicalize(&alias).unwrap_or_else(|_| alias.clone());
        let Ok(mut generation) = Self::memoise(&self.sources, &canonical, || {
            Ok::<_, Infallible>(SourceGeneration::from_read(std::fs::read_to_string(
                &canonical,
            )))
        });
        if let Ok(mut map) = self.sources.write() {
            if let Some(current) = map.get(&canonical) {
                generation = Arc::clone(current);
            }
            map.entry(alias).or_insert_with(|| Arc::clone(&generation));
        }
        generation
    }

    /// Read-check-write under two short locks rather than one long one: the
    /// I/O runs unlocked so parallel checks and unrelated walks are not held
    /// behind it. If another publication won the race while `produce` ran, the
    /// winning entry is kept and returned rather than overwritten.
    fn memoise<K, Q, V, E, F>(
        cell: &RwLock<HashMap<K, Arc<V>>>,
        key: &Q,
        produce: F,
    ) -> StdResult<Arc<V>, E>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: ?Sized + Eq + Hash + ToOwned<Owned = K>,
        F: FnOnce() -> StdResult<V, E>,
    {
        if let Some(hit) = cell.read().ok().and_then(|map| map.get(key).cloned()) {
            return Ok(hit);
        }
        let value = Arc::new(produce()?);
        if let Ok(mut map) = cell.write() {
            if let Some(existing) = map.get(key) {
                return Ok(Arc::clone(existing));
            }
            map.insert(key.to_owned(), Arc::clone(&value));
        }
        Ok(value)
    }

    /// Collect findings from readable Rust sources in this snapshot, sorted by key.
    /// Callers parse their own AST and retain their rule-specific parse policy.
    /// This driver is only for checks whose contract skips unreadable files.
    ///
    /// # Errors
    /// Returns traversal or per-file checker errors.
    pub fn check_rust_sources<F>(&self, scope: &Scope, mut check: F) -> Result<Vec<Violation>>
    where
        F: FnMut(&str, &str, &mut Vec<Violation>) -> Result<()>,
    {
        self.check_rust_files(scope, |path, relative, findings| {
            let Some(source) = self.source(path) else {
                return Ok(());
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            check(&relative, &source, findings)
        })
    }

    /// Walk scoped Rust files and sort the findings, leaving source reads and
    /// their failure policy to the caller. Relative paths retain native separators.
    ///
    /// # Errors
    /// Returns traversal or per-file checker errors without swallowing read failures.
    pub fn check_rust_files<F>(&self, scope: &Scope, mut check: F) -> Result<Vec<Violation>>
    where
        F: FnMut(&Path, &Path, &mut Vec<Violation>) -> Result<()>,
    {
        let mut violations = Vec::new();
        for path in self.rs_files(scope)?.iter() {
            check(
                path,
                relative_to(&self.workspace_root, path),
                &mut violations,
            )?;
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }

    /// The parsed form of `path`, from the shared source text.
    ///
    /// The AST itself is not cached: `syn::File` holds `proc_macro2` spans and
    /// is neither `Send` nor `Sync`, so it belongs to the one check that asked.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or does not parse as Rust.
    pub fn parse_file(&self, path: &Path) -> Result<syn::File> {
        let source = self
            .source(path)
            .with_context(|| format!("read {}", path.display()))?;
        Ok(syn::parse_file(&source)?)
    }

    /// The `.rs` files under `scope`, walked once per distinct scope.
    ///
    /// # Errors
    ///
    /// Returns an error if the walk fails, the same one the underlying walker
    /// would have returned to the first caller.
    pub fn rs_files(&self, scope: &Scope) -> Result<Arc<Vec<PathBuf>>> {
        if let Some(only) = &self.only {
            return Ok(Arc::clone(only));
        }
        Self::memoise(&self.rs_files, scope, || {
            workspace_rs_files_scoped(&self.workspace_root, scope)
        })
    }

    /// The tracked text files under `scope`, walked once per distinct scope.
    ///
    /// # Errors
    ///
    /// Returns an error if the walk fails, the same one the underlying walker
    /// would have returned to the first caller.
    pub fn text_files(&self, scope: &Scope) -> Result<Arc<Vec<PathBuf>>> {
        if let Some(only) = &self.only {
            return Ok(Arc::clone(only));
        }
        Self::memoise(&self.text_files, scope, || {
            workspace_text_files_scoped(&self.workspace_root, scope)
        })
    }

    /// Write `contents` to `path` and publish a new source generation so every
    /// later read, parse, and digest in this scan sees the new bytes.
    ///
    /// An autofix writes through here: the next fix in the same run then edits
    /// what this one left instead of the text read before it, which it would
    /// otherwise write back over this one's edits.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written or resolved.
    pub fn write(&self, path: &Path, contents: String) -> Result<()> {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = self.generation(path);
        let alias = self.workspace_root.join(path);
        std::fs::write(&alias, &contents).with_context(|| format!("write {}", path.display()))?;
        let canonical = std::fs::canonicalize(&alias)
            .with_context(|| format!("resolve written source {}", alias.display()))?;
        let generation = Arc::new(SourceGeneration::from_text(Arc::new(contents)));
        if let Ok(mut map) = self.sources.write() {
            let canonical_previous = map.get(&canonical).cloned();
            for current in map.values_mut() {
                if Arc::ptr_eq(current, &previous)
                    || canonical_previous
                        .as_ref()
                        .is_some_and(|known| Arc::ptr_eq(current, known))
                {
                    *current = Arc::clone(&generation);
                }
            }
            map.insert(alias, Arc::clone(&generation));
            map.insert(canonical, generation);
        }
        Ok(())
    }

    delegate::delegate! {
        to self {
            /// The SHA-256 of `path`'s contents, or `None` if it cannot be read.
            ///
            /// Hashed once per source generation from its owned bytes, so a run that
            /// asks every check about the same file hashes its bytes once and never
            /// disagrees with the cached source text.
            #[must_use]
            #[expr($.digest())]
            #[call(generation)]
            pub fn digest(&self, path: &Path) -> Option<[u8; 32]>;
            /// The contents of `path`, read once, preserving the captured I/O error.
            ///
            /// # Errors
            ///
            /// Returns the I/O error captured when `path` was first read.
            #[expr($.read())]
            #[call(generation)]
            pub fn read_source(&self, path: &Path) -> io::Result<Arc<String>>;
            /// The contents of `path`, read once, or `None` if it cannot be read.
            #[must_use]
            #[expr($.text())]
            #[call(generation)]
            pub fn source(&self, path: &Path) -> Option<Arc<String>>;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_driver_keeps_captured_bytes_and_independent_syntax() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "fn before() {}")?;
        let scan = Scan::new(dir.path()).for_file(&path);
        std::fs::write(&path, "fn after() {}")?;
        let scope = Scope::default();
        for _ in 0..2 {
            let findings = scan.check_rust_sources(&scope, |relative, source, findings| {
                let mut file = syn::parse_file(source)?;
                let syn::Item::Fn(function) = &mut file.items[0] else {
                    anyhow::bail!("fixture is a function");
                };
                assert_eq!(function.sig.ident, "before");
                function.sig.ident = syn::parse_str("local_mutation")?;
                findings.push(Violation::warn("fixture", relative, source));
                Ok(())
            })?;
            assert_eq!(findings[0].key, "lib.rs");
            assert_eq!(findings[0].message, "fn before() {}");
        }
        Ok(())
    }

    #[test]
    fn file_driver_retains_strict_read_errors_while_source_driver_skips() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, [0xff])?;
        let scan = Scan::new(dir.path()).for_file(&path);
        std::fs::write(&path, "fn rewritten() {}")?;
        let scope = Scope::default();
        let skipped = scan.check_rust_sources(&scope, |_, _, _| {
            anyhow::bail!("unreadable sources must not be handed to the rule")
        })?;
        assert!(skipped.is_empty());
        let error = scan
            .check_rust_files(&scope, |path, _, _| {
                scan.read_source(path)?;
                Ok(())
            })
            .err()
            .ok_or_else(|| anyhow::anyhow!("strict read error was swallowed"))?;
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::InvalidData)
        );
        Ok(())
    }

    #[test]
    fn a_source_is_read_once_and_remembered() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lib.rs");
        std::fs::write(&path, "fn main() {}").expect("write");
        let scan = Scan::new(dir.path());

        let first = scan.source(&path).expect("read");
        std::fs::write(&path, "fn other() {}").expect("rewrite");
        let second = scan.source(&path).expect("cached");

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(second.as_str(), "fn main() {}");
    }

    #[test]
    fn an_unreadable_path_is_remembered_as_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let scan = Scan::new(dir.path());

        assert!(scan.source(&dir.path().join("missing.rs")).is_none());
        assert!(scan.source(&dir.path().join("missing.rs")).is_none());
    }

    #[test]
    fn a_file_view_holds_that_file_whatever_the_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("crates/one/src")).expect("mkdir");
        let lib = dir.path().join("crates/one/src/lib.rs");
        std::fs::write(&lib, "fn one() {}").expect("write");
        std::fs::write(dir.path().join("crates/one/src/other.rs"), "").expect("write");
        let scan = Scan::new(dir.path());
        let first = scan.source(&lib).expect("read");

        std::fs::write(&lib, "fn rewritten() {}").expect("rewrite");
        let view = scan.for_file(&lib);

        assert_eq!(
            view.rs_files(&Scope::default()).expect("list").as_slice(),
            std::slice::from_ref(&lib)
        );
        assert_eq!(
            view.text_files(&Scope::default()).expect("list").as_slice(),
            std::slice::from_ref(&lib)
        );
        assert!(Arc::ptr_eq(&first, &view.source(&lib).expect("held")));
    }

    #[test]
    fn write_updates_cached_source_parse_and_digest_together() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lib.rs");
        let before = "fn before() {}";
        let after = "fn after() {}";
        std::fs::write(&path, before).expect("write before");
        let scan = Scan::new(dir.path());

        let before_digest = scan.digest(&path).expect("digest before");
        assert_eq!(
            before_digest,
            <[u8; 32]>::from(Sha256::digest(before.as_bytes()))
        );

        scan.write(&path, after.to_string()).expect("owned write");

        let expected_after_digest: [u8; 32] = Sha256::digest(after.as_bytes()).into();
        assert_eq!(scan.digest(&path), Some(expected_after_digest));
        assert_ne!(scan.digest(&path), Some(before_digest));
        assert_eq!(scan.source(&path).expect("source after").as_str(), after);

        let parsed = scan.parse_file(&path).expect("parse after");
        let syn::Item::Fn(func) = &parsed.items[0] else {
            panic!("expected function item");
        };
        assert_eq!(func.sig.ident, "after");
        assert_eq!(std::fs::read_to_string(&path).expect("disk"), after);
    }

    #[test]
    fn failed_write_reports_error_and_does_not_publish_proposed_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lib.rs");
        let before = "fn before() {}";
        std::fs::write(&path, before).expect("write before");
        let scan = Scan::new(dir.path());

        let before_digest = scan.digest(&path).expect("digest before");
        std::fs::remove_file(&path).expect("remove file");
        std::fs::create_dir(&path).expect("replace with directory");

        let err = scan.write(&path, "fn proposed() {}".to_string());
        assert!(err.is_err(), "writing to a directory must fail");
        assert_eq!(scan.source(&path).expect("retained").as_str(), before);
        assert_eq!(scan.digest(&path), Some(before_digest));

        let uncached_dir = dir.path().join("unwritable");
        std::fs::create_dir(&uncached_dir).expect("mkdir");
        assert!(
            scan.write(&uncached_dir, "fn proposed() {}".to_string())
                .is_err()
        );
        assert!(scan.source(&uncached_dir).is_none());
        assert!(scan.digest(&uncached_dir).is_none());
    }

    #[test]
    fn file_view_keeps_captured_bytes_and_digest_after_parent_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("crates/one/src")).expect("mkdir");
        let lib = dir.path().join("crates/one/src/lib.rs");
        let before = "fn one() {}";
        let after = "fn two() {}";
        std::fs::write(&lib, before).expect("write");
        let scan = Scan::new(dir.path());
        let before_digest: [u8; 32] = Sha256::digest(before.as_bytes()).into();
        let after_digest: [u8; 32] = Sha256::digest(after.as_bytes()).into();

        let relative = Path::new("crates/one/src/lib.rs");
        let view = scan.for_file(relative);
        scan.write(&lib, after.to_string()).expect("parent write");

        assert_eq!(view.source(relative).expect("view source").as_str(), before);
        assert_eq!(view.digest(relative), Some(before_digest));
        assert_eq!(
            view.source(&lib).expect("absolute view source").as_str(),
            before
        );
        assert_eq!(scan.source(&lib).expect("parent source").as_str(), after);
        assert_eq!(scan.digest(&lib), Some(after_digest));

        let other_scope = Scope::new(vec!["unrelated".into()], vec![]);
        assert_eq!(
            view.rs_files(&other_scope).expect("rs_files").as_slice(),
            std::slice::from_ref(&relative.to_path_buf())
        );
        assert_eq!(
            view.text_files(&other_scope)
                .expect("text_files")
                .as_slice(),
            std::slice::from_ref(&relative.to_path_buf())
        );
    }

    #[test]
    fn a_digest_names_the_bytes_this_scan_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let one = dir.path().join("one.rs");
        let two = dir.path().join("two.rs");
        std::fs::write(&one, "fn same() {}").expect("write");
        std::fs::write(&two, "fn same() {}").expect("write");
        let scan = Scan::new(dir.path());

        let digest = scan.digest(&one).expect("hashed");
        std::fs::write(&one, "fn changed() {}").expect("rewrite");

        assert_eq!(scan.digest(&one), Some(digest));
        assert_eq!(scan.digest(&two), Some(digest));
        assert_eq!(Scan::new(dir.path()).digest(&two), Some(digest));
        assert_ne!(Scan::new(dir.path()).digest(&one), Some(digest));
        assert!(scan.digest(&dir.path().join("missing.rs")).is_none());
    }

    #[test]
    fn two_scopes_get_their_own_file_lists() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("crates/one/src")).expect("mkdir");
        std::fs::create_dir_all(dir.path().join("crates/two/src")).expect("mkdir");
        std::fs::write(dir.path().join("crates/one/src/lib.rs"), "").expect("write");
        std::fs::write(dir.path().join("crates/two/src/lib.rs"), "").expect("write");
        let scan = Scan::new(dir.path());

        let all = scan.rs_files(&Scope::default()).expect("walk");
        let one = scan
            .rs_files(&Scope::new(vec!["one".into()], vec![]))
            .expect("walk");

        assert_eq!(all.len(), 2);
        assert_eq!(one.len(), 1);
        assert!(Arc::ptr_eq(
            &all,
            &scan.rs_files(&Scope::default()).expect("cached")
        ));
    }

    #[test]
    fn late_initial_read_cannot_overwrite_winning_owned_write() {
        use std::sync::Barrier;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lib.rs");
        let old_src = "fn old() {}";
        let new_src = "fn new() {}";
        std::fs::write(&path, old_src).expect("write old");
        let scan = Scan::new(dir.path());

        let read_completed = Barrier::new(2);
        let write_published = Barrier::new(2);

        let losing_read = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let Ok(generation) = Scan::memoise(&scan.sources, path.as_path(), || {
                    let read = std::fs::read_to_string(&path);
                    read_completed.wait();
                    write_published.wait();
                    Ok::<_, Infallible>(SourceGeneration::from_read(read))
                });
                generation
            });

            read_completed.wait();
            scan.write(&path, new_src.to_string()).expect("owned write");
            write_published.wait();

            reader.join().expect("reader thread")
        });

        let expected_digest: [u8; 32] = Sha256::digest(new_src.as_bytes()).into();
        let winning_text = losing_read.text.as_ref().expect("winning text");
        let scan_text = scan.source(&path).expect("scan text");
        assert_eq!(winning_text.as_str(), new_src);
        assert_eq!(losing_read.digest(), Some(expected_digest));
        assert_eq!(scan_text.as_str(), new_src);
        assert_eq!(scan.digest(&path), Some(expected_digest));
        assert!(Arc::ptr_eq(winning_text, &scan_text));
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        #[test]
        fn aliases_share_a_snapshot_and_writes_publish_to_all_spellings() {
            let dir = tempfile::tempdir().expect("workspace");
            let path = dir.path().join("lib.rs");
            let alias = dir.path().join("alias.rs");
            std::fs::write(&path, "struct Before;").expect("source");
            std::os::unix::fs::symlink(&path, &alias).expect("source alias");
            let scan = Scan::new(dir.path());
            let before = scan.source(&alias).expect("alias source");
            assert!(Arc::ptr_eq(
                &before,
                &scan.source(&path).expect("canonical source")
            ));
            assert!(Arc::ptr_eq(
                &before,
                &scan.source(Path::new("./lib.rs")).expect("relative source")
            ));
            scan.write(&alias, "struct After;".into())
                .expect("publish through alias");
            assert_eq!(
                scan.source(&path).expect("new source").as_str(),
                "struct After;"
            );
            assert_eq!(scan.digest(&path), scan.digest(&alias));
            std::fs::remove_file(&path).expect("remove source");
            assert_eq!(
                scan.source(&alias).expect("retained snapshot").as_str(),
                "struct After;"
            );
        }

        #[test]
        fn creating_a_file_under_a_symlinked_root_unifies_captured_absence() {
            let dir = tempfile::tempdir().expect("workspace");
            let alias = dir.path().join("workspace");
            std::os::unix::fs::symlink(dir.path(), &alias).expect("workspace alias");
            let canonical = dir
                .path()
                .canonicalize()
                .expect("workspace identity")
                .join("new.rs");
            let scan = Scan::new(&alias);
            assert!(scan.source(&canonical).is_none());
            assert!(scan.source(Path::new("new.rs")).is_none());
            scan.write(Path::new("new.rs"), "struct Created;".into())
                .expect("create source");
            let relative = scan.source(Path::new("new.rs")).expect("relative source");
            let absolute = scan.source(&canonical).expect("canonical source");
            assert_eq!(absolute.as_str(), "struct Created;");
            assert!(Arc::ptr_eq(&relative, &absolute));
            assert_eq!(scan.digest(Path::new("new.rs")), scan.digest(&canonical));
        }
    }
}
