use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use cargo_metadata::{Metadata, Package};
use clap::ValueEnum;

/// Downstream tool whose flag dialect `Scope::flags_for` emits. Used by
/// `just tooling xtask scope --for=<TOOL>` for shell substitution in Just
/// recipes (`just ci audit`, etc.).
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Tool {
    Xtask,
    Clippy,
    Fmt,
    #[clap(name = "ast-grep")]
    AstGrep,
    Typos,
    Similarity,
    Orphans,
}

#[derive(Debug)]
enum ScopeToken {
    Crate(String),
    CratePath { path: PathBuf },
    NonCratePath(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Member {
    name: String,
    directory: PathBuf,
    sources: Vec<PathBuf>,
    readme: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CargoScope {
    root: PathBuf,
    members: Vec<Member>,
}

impl CargoScope {
    fn members_for_path<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Member> {
        let path = if path.is_absolute() {
            path.strip_prefix(&self.root).ok()
        } else {
            Some(path.strip_prefix("./").unwrap_or(path))
        };
        let declared = path.is_some_and(|path| {
            self.members
                .iter()
                .any(|member| member.readme.as_deref() == Some(path))
        });
        let owner = path.and_then(|path| {
            self.members
                .iter()
                .filter(|member| path.starts_with(&member.directory))
                .max_by_key(|member| member.directory.components().count())
        });
        self.members.iter().filter(move |member| {
            if declared {
                member.readme.as_deref() == path
            } else {
                owner.is_some_and(|owner| member.name == owner.name)
            }
        })
    }
}

fn classify_token(
    tok: &str,
    workspace_root: &Path,
    top_level_dirs: &[String],
) -> Result<ScopeToken> {
    let norm = tok.strip_prefix("./").unwrap_or(tok);
    let path = Path::new(norm);
    let mut comps = path.components();
    let first = comps
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();

    if first == "crates" {
        return Ok(ScopeToken::CratePath {
            path: PathBuf::from(norm),
        });
    }
    if top_level_dirs.iter().any(|dir| dir == &first) {
        return Ok(ScopeToken::NonCratePath(PathBuf::from(norm)));
    }
    if workspace_root.join("crates").join(norm).is_dir() {
        return Ok(ScopeToken::Crate(norm.to_string()));
    }
    bail!("audit: unknown scope '{tok}' (not a crate name nor a known top-level path)")
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct Scope {
    /// Crate names from `--crate <name>`, resolved against Cargo membership.
    pub(crate) crates: Vec<String>,
    /// Additional roots used by checks whose policy covers workspace source
    /// outside the historical `crates/` default.
    pub extra_roots: Vec<PathBuf>,
    /// Workspace-relative paths from `--path <p>`.
    pub(crate) paths: Vec<PathBuf>,
    /// True when any path is outside `crates/` (e.g. `tests/`, `xtask/`).
    /// Tells `flags_for(Clippy|Fmt)` to fall back to workspace-wide because
    /// those tools don't accept arbitrary path scoping.
    pub(crate) has_noncrate_path: bool,
    cargo: Option<CargoScope>,
}

impl Scope {
    #[must_use]
    pub const fn new(crates: Vec<String>, paths: Vec<PathBuf>) -> Self {
        Self {
            crates,
            paths,
            has_noncrate_path: false,
            extra_roots: Vec::new(),
            cargo: None,
        }
    }

    /// Bind package selection to Cargo identity without widening explicit paths.
    #[must_use]
    pub fn with_metadata(mut self, metadata: &Metadata) -> Self {
        let root = metadata.workspace_root.as_std_path();
        let members = metadata
            .workspace_packages()
            .into_iter()
            .filter_map(|package| {
                let directory = package.manifest_path.as_std_path().parent()?;
                let mut sources = package
                    .targets
                    .iter()
                    .map(|target| {
                        let source = target.src_path.as_std_path();
                        source.strip_prefix(root).unwrap_or(source).to_path_buf()
                    })
                    .collect::<Vec<_>>();
                sources.sort();
                sources.dedup();
                Some(Member {
                    name: package.name.to_string(),
                    directory: directory
                        .strip_prefix(root)
                        .unwrap_or(directory)
                        .to_path_buf(),
                    sources,
                    readme: package.readme.as_ref().and_then(|readme| {
                        directory
                            .join(readme)
                            .canonicalize()
                            .ok()
                            .map(|path| path.strip_prefix(root).unwrap_or(&path).to_path_buf())
                    }),
                })
            })
            .collect();
        self.cargo = Some(CargoScope {
            root: root.to_path_buf(),
            members,
        });
        self
    }

    /// Crate names extracted from `crates/<name>[/...]` paths. Used by
    /// clippy/fmt flag emission to convert path scope to `-p NAME`.
    fn crate_names_from_paths(&self) -> Vec<String> {
        if let Some(cargo) = &self.cargo {
            return self
                .paths
                .iter()
                .flat_map(|path| {
                    cargo
                        .members_for_path(path)
                        .map(|member| member.name.clone())
                })
                .collect();
        }
        self.paths
            .iter()
            .filter_map(|p| {
                let mut c = p.components();
                let first = c.next()?.as_os_str().to_string_lossy().into_owned();
                if first != "crates" {
                    return None;
                }
                let second = c.next()?.as_os_str().to_string_lossy().into_owned();
                Some(second)
            })
            .collect()
    }

    /// Emit space-separated flag tokens for the requested downstream tool.
    /// See `just tooling xtask scope` documentation for the full output table.
    #[must_use]
    pub fn flags_for(&self, tool: Tool) -> Vec<String> {
        let is_empty = self.is_empty();
        let crate_paths_names = self.crate_names_from_paths();
        match tool {
            Tool::Xtask => self.flags_xtask(is_empty),
            Tool::Clippy => self.flags_packageish(is_empty, &crate_paths_names, "--workspace"),
            Tool::Fmt => self.flags_packageish(is_empty, &crate_paths_names, "--all"),
            Tool::AstGrep | Tool::Typos => self.flags_path_list(is_empty, ""),
            Tool::Similarity => self.flags_path_list(is_empty, "/src"),
            Tool::Orphans => self.flags_orphans(is_empty, &crate_paths_names),
        }
    }

    fn flags_orphans(&self, is_empty: bool, crate_paths_names: &[String]) -> Vec<String> {
        if is_empty {
            return vec![];
        }
        let mut packages: Vec<String> = self
            .crates
            .iter()
            .chain(crate_paths_names.iter())
            .cloned()
            .collect();
        packages.sort();
        packages.dedup();
        if packages.is_empty() {
            return vec!["__skip__".into()];
        }
        let mut out = Vec::new();
        for p in &packages {
            out.push("--package".into());
            out.push(p.clone());
        }
        out
    }

    fn flags_packageish(
        &self,
        is_empty: bool,
        crate_paths_names: &[String],
        wide_flag: &str,
    ) -> Vec<String> {
        if is_empty || self.has_noncrate_path {
            return vec![wide_flag.into()];
        }
        let mut out = Vec::new();
        for c in self.crates.iter().chain(crate_paths_names.iter()) {
            out.push("-p".into());
            out.push(c.clone());
        }
        if out.is_empty() {
            return vec![wide_flag.into()];
        }
        if wide_flag == "--workspace" {
            out.push("--no-deps".into());
        }
        out
    }

    /// Path-list emission for tools whose argv is just root paths
    /// (ast-grep, typos, similarity-rs). `crate_suffix` is appended to
    /// each crate root: empty for ast-grep/typos, `/src` for similarity.
    fn flags_path_list(&self, is_empty: bool, crate_suffix: &str) -> Vec<String> {
        if is_empty {
            return vec![];
        }
        let mut out = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for c in &self.crates {
            let directory = match &self.cargo {
                Some(cargo) => {
                    let Some(member) = cargo.members.iter().find(|member| member.name == *c) else {
                        continue;
                    };
                    if member.directory.as_os_str().is_empty() {
                        ".".to_owned()
                    } else {
                        member.directory.display().to_string()
                    }
                }
                None => format!("crates/{c}"),
            };
            let p = format!("{directory}{crate_suffix}");
            if !seen.contains(&p) {
                seen.push(p.clone());
                out.push(p);
            }
        }
        for p in &self.paths {
            let s = p.display().to_string();
            if !seen.contains(&s) {
                seen.push(s.clone());
                out.push(s);
            }
        }
        out
    }

    fn flags_xtask(&self, is_empty: bool) -> Vec<String> {
        if is_empty {
            return vec![];
        }
        let mut out = Vec::new();
        for c in &self.crates {
            out.push("--crate".into());
            out.push(c.clone());
        }
        for p in &self.paths {
            out.push("--path".into());
            out.push(p.display().to_string());
        }
        out
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.crates.is_empty() && self.paths.is_empty()
    }

    /// Test whether a workspace-relative path/key is in scope. Used to
    /// filter baseline entries (which are recorded as workspace-relative
    /// path keys) before ratchet diffing on a scoped run — without this,
    /// a scoped run would report out-of-scope baseline entries as
    /// "improvements" because they don't appear in the scoped report.
    #[must_use]
    pub fn key_in_scope(&self, key: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        let subject = key.split(':').next().unwrap_or(key);
        self.crates.iter().any(|c| {
            if let Some((source, _)) = key.split_once(" -> ") {
                return source == c;
            }
            self.cargo.as_ref().map_or_else(
                || subject == c || subject.starts_with(&format!("crates/{c}/")),
                |cargo| {
                    cargo
                        .members
                        .iter()
                        .find(|member| member.name == subject)
                        .map_or_else(
                            || {
                                cargo
                                    .members_for_path(Path::new(subject))
                                    .any(|member| member.name == *c)
                            },
                            |member| member.name == *c,
                        )
                },
            )
        }) || self.paths.iter().any(|p| {
            let prefix = p
                .strip_prefix("./")
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");
            key.starts_with(&format!("{prefix}/"))
                || key == prefix
                || key
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|suffix| suffix.starts_with(':'))
        })
    }

    /// Resolve a list of user-supplied scope tokens (typically from
    /// positional `just tooling xtask scope` args) into a `Scope`. Each token is
    /// classified as a bare crate name, a `crates/<name>[/...]` path, or
    /// a non-crate workspace path (`tests/`, `xtask/`, …).
    ///
    /// # Errors
    ///
    /// Returns an error if any token is not a known crate name, crate path,
    /// or supported top-level workspace path.
    pub fn resolve(
        tokens: &[String],
        workspace_root: &Path,
        top_level_dirs: &[String],
    ) -> Result<Self> {
        let mut scope = Self::default();
        for tok in tokens {
            match classify_token(tok, workspace_root, top_level_dirs)? {
                ScopeToken::Crate(name) => scope.crates.push(name),
                ScopeToken::CratePath { path } => scope.paths.push(path),
                ScopeToken::NonCratePath(p) => {
                    scope.paths.push(p);
                    scope.has_noncrate_path = true;
                }
            }
        }
        Ok(scope)
    }

    /// Cargo-bound scopes walk declared target roots; explicit paths remain exact.
    /// An unbound scope uses the standalone `crates/` layout.
    #[must_use]
    pub fn roots(&self, workspace_root: &Path) -> Vec<PathBuf> {
        self.roots_with_defaults(workspace_root, &[])
    }

    #[must_use]
    pub fn roots_with_defaults(&self, workspace_root: &Path, defaults: &[PathBuf]) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = if self.is_empty() && !defaults.is_empty() {
            defaults
                .iter()
                .map(|path| workspace_root.join(path))
                .collect()
        } else if let Some(cargo) = &self.cargo {
            cargo
                .members
                .iter()
                .filter(|member| self.is_empty() || self.crates.contains(&member.name))
                .flat_map(|member| member.sources.iter().map(|source| cargo.root.join(source)))
                .collect()
        } else if self.is_empty() {
            let mut out = vec![workspace_root.join("crates")];
            out.extend(self.extra_roots.iter().map(|root| {
                let normalized = root.strip_prefix("./").unwrap_or(root);
                if normalized.is_absolute() {
                    normalized.to_path_buf()
                } else {
                    workspace_root.join(normalized)
                }
            }));
            return out;
        } else {
            self.crates
                .iter()
                .map(|c| workspace_root.join("crates").join(c))
                .collect()
        };
        for p in &self.paths {
            let normalized = p.strip_prefix("./").unwrap_or(p);
            let abs = if normalized.is_absolute() {
                normalized.to_path_buf()
            } else {
                workspace_root.join(normalized)
            };
            out.push(abs);
        }
        for root in &self.extra_roots {
            let normalized = root.strip_prefix("./").unwrap_or(root);
            let abs = if normalized.is_absolute() {
                normalized.to_path_buf()
            } else {
                workspace_root.join(normalized)
            };
            out.push(abs);
        }
        out
    }

    #[must_use]
    pub fn root_targets(&self) -> Vec<PathBuf> {
        self.cargo
            .iter()
            .flat_map(|cargo| {
                cargo
                    .members
                    .iter()
                    .filter(|member| self.is_empty() || self.crates.contains(&member.name))
                    .flat_map(|member| member.sources.iter().map(|source| cargo.root.join(source)))
                    .filter(|source| source.is_file())
            })
            .collect()
    }

    /// Extend an otherwise empty scope with workspace test and build-tool
    /// roots. Explicit scopes remain exact and are never widened.
    #[must_use]
    pub fn with_workspace_sources(mut self) -> Self {
        if self.is_empty() {
            self.extra_roots = vec![PathBuf::from("tests"), PathBuf::from("xtask")];
        }
        self
    }
}

/// Resolve ownership through the nearest ancestor Cargo manifest.
#[must_use]
pub fn package_for_path<'a>(metadata: &'a Metadata, path: &Path) -> Option<&'a Package> {
    let path = path.canonicalize().ok()?;
    let directory = path.ancestors().find(|directory| {
        directory
            .join("Cargo.toml")
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file() || metadata.is_symlink())
    })?;
    metadata.workspace_packages().into_iter().find(|package| {
        package
            .manifest_path
            .as_std_path()
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .as_deref()
            == Some(directory)
    })
}

/// Filter cargo-metadata workspace packages by scope.
///
/// Empty scope returns all workspace members. Non-empty scope keeps only
/// packages whose names appear in `scope.crates`. `scope.paths` is
/// ignored here (path scoping applies to walker-based checks only).
#[must_use]
pub fn packages_in_scope<'a>(metadata: &'a Metadata, scope: &Scope) -> Vec<&'a Package> {
    if scope.is_empty() {
        return metadata.workspace_packages().into_iter().collect();
    }
    if scope.crates.is_empty() {
        return Vec::new();
    }
    metadata
        .workspace_packages()
        .into_iter()
        .filter(|p| scope.crates.iter().any(|c| c == p.name.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::project::ProjectConfig;

    #[test]
    fn explicit_file_scope_keeps_item_and_line_diagnostics() {
        let scope = Scope::new(Vec::new(), vec!["src/lib.rs".into()]);
        for key in ["src/lib.rs", "src/lib.rs::Thing", "src/lib.rs:5:2::Thing"] {
            assert!(scope.key_in_scope(key), "{key}");
        }
        for key in [
            "src/lib_extra.rs::Thing",
            "src/lib.rst:5",
            "other/src/lib.rs",
        ] {
            assert!(!scope.key_in_scope(key), "{key}");
        }
    }

    #[test]
    fn dependency_edge_scope_belongs_to_its_source_package() {
        let scope = Scope::new(vec!["engine".into()], Vec::new());
        assert!(scope.key_in_scope("engine -> output"));
        assert!(!scope.key_in_scope("output -> engine"));
        assert!(!scope.key_in_scope("engine-extra -> output"));
    }

    #[test]
    fn empty_scope_roots_default_to_crates_dir() {
        let s = Scope::default();
        let roots = s.roots(Path::new("/workspace"));
        assert_eq!(roots, vec![PathBuf::from("/workspace/crates")]);
    }

    #[test]
    fn scoped_roots_resolve_against_workspace() {
        let s = Scope::new(
            vec!["kithara-abr".into()],
            vec!["tests/tests".into(), "./xtask/src".into()],
        );
        let roots = s.roots(Path::new("/workspace"));
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/workspace/crates/kithara-abr"),
                PathBuf::from("/workspace/tests/tests"),
                PathBuf::from("/workspace/xtask/src"),
            ]
        );
    }

    #[test]
    fn empty_scope_emits_workspace_for_clippy_and_fmt() {
        let s = Scope::default();
        assert_eq!(s.flags_for(Tool::Clippy), vec!["--workspace"]);
        assert_eq!(s.flags_for(Tool::Fmt), vec!["--all"]);
        assert_eq!(s.flags_for(Tool::Xtask), Vec::<String>::new());
        assert_eq!(s.flags_for(Tool::AstGrep), Vec::<String>::new());
        assert_eq!(s.flags_for(Tool::Typos), Vec::<String>::new());
        assert_eq!(s.flags_for(Tool::Similarity), Vec::<String>::new());
        assert_eq!(s.flags_for(Tool::Orphans), Vec::<String>::new());
    }

    #[test]
    fn crate_scope_flags() {
        let s = Scope::new(vec!["kithara-queue".into()], vec![]);
        assert_eq!(
            s.flags_for(Tool::Clippy),
            vec!["-p", "kithara-queue", "--no-deps"]
        );
        assert_eq!(s.flags_for(Tool::Fmt), vec!["-p", "kithara-queue"]);
        assert_eq!(s.flags_for(Tool::Xtask), vec!["--crate", "kithara-queue"]);
        assert_eq!(s.flags_for(Tool::AstGrep), vec!["crates/kithara-queue"]);
        assert_eq!(s.flags_for(Tool::Typos), vec!["crates/kithara-queue"]);
        assert_eq!(
            s.flags_for(Tool::Similarity),
            vec!["crates/kithara-queue/src"]
        );
        assert_eq!(
            s.flags_for(Tool::Orphans),
            vec!["--package", "kithara-queue"]
        );
    }

    #[test]
    fn crate_path_emits_package_for_orphans() {
        let s = Scope::new(vec![], vec!["crates/kithara-abr/src".into()]);
        assert_eq!(s.flags_for(Tool::Orphans), vec!["--package", "kithara-abr"]);
        assert_eq!(
            s.flags_for(Tool::Similarity),
            vec!["crates/kithara-abr/src"]
        );
    }

    #[test]
    fn noncrate_path_skip_for_orphans() {
        let mut s = Scope::default();
        s.paths.push("tests/tests".into());
        s.has_noncrate_path = true;
        assert_eq!(s.flags_for(Tool::Orphans), vec!["__skip__"]);
        assert_eq!(s.flags_for(Tool::Typos), vec!["tests/tests"]);
        assert_eq!(s.flags_for(Tool::Similarity), vec!["tests/tests"]);
    }

    #[test]
    fn similarity_dedupes_crate_and_crate_path_overlap() {
        let s = Scope::new(
            vec!["kithara-abr".into()],
            vec!["crates/kithara-abr/src".into()],
        );
        let flags = s.flags_for(Tool::Similarity);
        let unique: std::collections::HashSet<&String> = flags.iter().collect();
        assert_eq!(flags.len(), unique.len(), "no duplicate paths: {flags:?}");
    }

    #[test]
    fn orphans_dedupes_crate_and_crate_path_overlap() {
        let s = Scope::new(
            vec!["kithara-abr".into()],
            vec!["crates/kithara-abr/src".into()],
        );
        let flags = s.flags_for(Tool::Orphans);
        assert_eq!(flags, vec!["--package", "kithara-abr"]);
    }

    #[test]
    fn crate_path_extracts_crate_name_for_clippy() {
        let s = Scope::new(vec![], vec!["crates/kithara-abr/src".into()]);
        assert_eq!(
            s.flags_for(Tool::Clippy),
            vec!["-p", "kithara-abr", "--no-deps"]
        );
        assert_eq!(
            s.flags_for(Tool::Xtask),
            vec!["--path", "crates/kithara-abr/src"]
        );
    }

    #[test]
    fn noncrate_path_falls_back_for_clippy_fmt() {
        let mut s = Scope::default();
        s.paths.push("tests/tests".into());
        s.has_noncrate_path = true;
        assert_eq!(s.flags_for(Tool::Clippy), vec!["--workspace"]);
        assert_eq!(s.flags_for(Tool::Fmt), vec!["--all"]);
        assert_eq!(s.flags_for(Tool::Xtask), vec!["--path", "tests/tests"]);
        assert_eq!(s.flags_for(Tool::AstGrep), vec!["tests/tests"]);
    }

    #[test]
    fn classify_unknown_scope_errors() {
        let err = classify_token(
            "foobar_nonsense",
            Path::new("/nonexistent"),
            &ProjectConfig::default().workspace_scan.top_level_dirs,
        );
        assert!(err.is_err());
    }

    #[test]
    fn classify_top_level_dirs_are_noncrate_paths() {
        let res = classify_token(
            "tests/tests",
            Path::new("/nonexistent"),
            &ProjectConfig::default().workspace_scan.top_level_dirs,
        );
        assert!(matches!(res, Ok(ScopeToken::NonCratePath(_))));
    }

    #[test]
    fn classify_crates_path_extracts_path() {
        let res = classify_token(
            "crates/kithara-abr/src",
            Path::new("/nonexistent"),
            &ProjectConfig::default().workspace_scan.top_level_dirs,
        );
        assert!(matches!(res, Ok(ScopeToken::CratePath { .. })));
    }

    #[test]
    fn classify_strips_leading_dot_slash() {
        let res = classify_token(
            "./xtask/src",
            Path::new("/nonexistent"),
            &ProjectConfig::default().workspace_scan.top_level_dirs,
        );
        assert!(matches!(res, Ok(ScopeToken::NonCratePath(_))));
    }
}
