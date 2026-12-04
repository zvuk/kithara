use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write as _},
    path::{Component, Path},
    process::Command,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::{Metadata, MetadataCommand};
use clap::{Args, ValueEnum};
use kithara_devtools_context::{Ctx, common::scope::Scope, util::check_tool, verdict::NotClean};
use kithara_devtools_ratchet::{
    source_identity::{self, CaptureRequest, ClosingCheck},
    walker::{relative_to, walk_rs_files},
};
use serde::{Deserialize, Serialize};

use super::{
    analysis,
    chains::{self, ChainConfig},
    dependencies, report,
};
use crate::consts;

/// Crate exclusions for similarity scans, loaded from
/// `.config/similarity.toml`. Project-agnostic: when the file is absent
/// no crates are excluded - every project supplies its own list.
#[derive(Clone, Debug, Default, Deserialize, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct SimilarityConfig {
    #[serde(skip)]
    pub(super) active_dependencies: BTreeSet<String>,
    #[serde(skip)]
    pub(super) workspace_dependencies: BTreeMap<String, BTreeSet<String>>,
    #[config(nested)]
    gate: GateConfig,
    #[serde(default)]
    #[config(nested)]
    pub(super) types: TypeConfig,
    #[serde(default)]
    #[config(nested)]
    chains: ChainConfig,
    #[serde(default)]
    excluded_crates: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
struct GateConfig {
    min_behavior: f64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self { min_behavior: 0.9 }
    }
}

#[derive(Clone, Debug, Default, Deserialize, kithara_config::Config)]
#[serde(default, deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct TypeConfig {
    pub(super) families: BTreeMap<String, TypeFamilyConfig>,
    pub(super) relations: Vec<TypeRelationConfig>,
}

#[derive(Clone, Debug, Deserialize, kithara_config::Config)]
#[serde(deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct TypeFamilyConfig {
    pub(super) members: Vec<String>,
    pub(super) default_similarity: f64,
}

#[derive(Clone, Debug, Deserialize, kithara_config::Config)]
#[serde(default, deny_unknown_fields)]
#[config(builder(none), fields(value))]
pub(crate) struct TypeRelationConfig {
    pub(super) direction: Direction,
    pub(super) left: String,
    pub(super) right: String,
    pub(super) substitution: Substitution,
    pub(super) caveats: Vec<String>,
    pub(super) similarity: f64,
}

impl Default for TypeRelationConfig {
    fn default() -> Self {
        Self {
            left: String::new(),
            right: String::new(),
            similarity: 0.0,
            substitution: Substitution::Conditional,
            direction: Direction::Bidirectional,
            caveats: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Substitution {
    Safe,
    #[default]
    Conditional,
    Incompatible,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Direction {
    #[default]
    Bidirectional,
    LeftToRight,
    RightToLeft,
}

impl SimilarityConfig {
    pub(crate) fn load(workspace_root: &Path) -> Result<Self> {
        let path = workspace_root.join(consts::SIMILARITY_CONFIG_REL);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("read similarity config: {}", path.display()))?;
        let config: Self = toml::from_str(&text)
            .with_context(|| format!("parse similarity config: {}", path.display()))?;
        if !(0.0..=1.0).contains(&config.gate.min_behavior) {
            bail!("gate.min_behavior must be between 0.0 and 1.0");
        }
        Ok(config)
    }
}

fn activate_dependencies(config: &mut SimilarityConfig, metadata: &Metadata) -> Result<()> {
    config.active_dependencies = metadata
        .workspace_packages()
        .iter()
        .flat_map(|package| package.dependencies.iter())
        .map(|dependency| dependency.name.clone())
        .collect();
    config.chains.dependency_roots = dependencies::roots(metadata)?;
    config.workspace_dependencies = dependencies::workspace_edges(metadata)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    /// Blocking, low-noise: 0.96 / min-lines 12 / skip-test / fail-on-duplicates.
    Audit,
    /// Informational, default for `just lint similarity`: 0.85 / 10 / skip-test.
    Advisory,
    /// Strict comprehensive: 0.80 / 8 / includes tests. Used by
    /// `just ci health`.
    Strict,
}

impl Profile {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Audit => "audit",
            Self::Advisory => "advisory",
            Self::Strict => "strict",
        }
    }
}

#[derive(Debug, Args)]
pub struct SimilarityArgs {
    /// Fail on struct twins using native analysis only.
    #[arg(long)]
    pub gate: bool,
    #[arg(long, value_enum, default_value_t = Profile::Advisory)]
    pub profile: Profile,
    /// Optional roots to scan. Empty = all production crate `src/` dirs
    /// (excluding test-utils and proc-macro crates).
    pub paths: Vec<String>,
    /// Ignore project-default crate exclusions for a complete or explicit scan.
    #[arg(long)]
    pub include_default_excluded: bool,
}

/// Run structural duplication and parallel-chain checks.
///
/// # Errors
/// Returns an error if metadata loading, source analysis, or gate checks fail.
pub fn run(args: &SimilarityArgs, ctx: &Ctx) -> Result<()> {
    let excluded_outputs = source_identity::default_excluded_outputs(ctx);
    let capture_scope = Scope::default();
    let capture_request = CaptureRequest::new(&ctx.root, &capture_scope, &excluded_outputs);
    let start_source = (!args.gate)
        .then(|| source_identity::capture(&capture_request))
        .transpose()?;

    let (threshold, min_lines, skip_test, fail_on_dup) = match args.profile {
        Profile::Audit => ("0.96", "12", true, true),
        Profile::Advisory => ("0.85", "10", true, false),
        Profile::Strict => ("0.80", "8", false, false),
    };

    let metadata = MetadataCommand::new()
        .manifest_path(ctx.root.join("Cargo.toml"))
        .exec()
        .context("loading resolved dependency metadata for similarity")?;
    let mut config = SimilarityConfig::load(&ctx.root)?;
    activate_dependencies(&mut config, &metadata)?;
    let no_exclusions = Vec::new();
    let excluded = if args.include_default_excluded {
        &no_exclusions
    } else {
        &config.excluded_crates
    };
    let include_tests = !args.gate && matches!(args.profile, Profile::Strict);

    let roots = if args.paths.is_empty() {
        default_roots(&metadata, excluded, include_tests)
    } else {
        args.paths
            .iter()
            .filter(|p| !path_is_in_excluded_crate(p, excluded))
            .cloned()
            .collect::<Vec<_>>()
    };
    if roots.is_empty() {
        return Ok(());
    }
    let sources = source_files(&ctx.root, &roots, include_tests)?;
    let modules = module_sources(&ctx.root, &sources)?;
    let native = analysis::analyze_sources(&sources, &modules, &config, include_tests)?;
    if args.gate {
        let mut output = io::stdout().lock();
        let mut found = false;
        for twin in native
            .candidates
            .iter()
            .filter(|candidate| candidate.is_twin(config.gate.min_behavior))
        {
            let Some(behavior) = twin.behavior_similarity else {
                continue;
            };
            found = true;
            writeln!(
                output,
                "{}:{} {} <-> {}:{} {} (behavior {:.0}%)",
                twin.left.path,
                twin.left.line,
                twin.left.name,
                twin.right.path,
                twin.right.line,
                twin.right.name,
                behavior * 100.0
            )?;
        }
        return if found {
            Err(NotClean::reported("struct twins"))
        } else {
            Ok(())
        };
    }
    let start_source =
        start_source.context("similarity report requires captured source identity")?;
    let chains = chains::detect(&sources, &config.chains)?;
    let output = ctx
        .root
        .join("target/similarity")
        .join(start_source.directory());
    let program = ctx.config.tools.program("similarity-rs");
    check_tool(
        program,
        &["--version"],
        ctx.config
            .tools
            .install_hint("similarity-rs", consts::CONFIG_INSTALL_HINT),
    )?;
    let mut cmd = Command::new(program);
    cmd.current_dir(&ctx.root);
    cmd.arg("--threshold").arg(threshold);
    cmd.arg("--min-lines").arg(min_lines);
    if skip_test {
        cmd.arg("--skip-test");
    }
    if fail_on_dup {
        cmd.arg("--fail-on-duplicates");
    }
    cmd.arg("--exclude").arg("target");
    cmd.arg("--exclude").arg(".claude");
    cmd.arg("--exclude").arg(".worktrees");
    for r in &roots {
        cmd.arg(r);
    }

    let status = cmd.status()?;
    let artifacts = verify_and_write_report(
        &capture_request,
        &report::ReportRequest {
            output: &output,
            source_identity: &start_source,
            source_drift: None,
            profile: args.profile,
            roots: &roots,
            include_default_excluded: args.include_default_excluded,
            report: &native,
            chains: &chains,
        },
    )?;
    writeln!(io::stdout().lock(), "==> {}", artifacts.document.display())?;
    if !status.success() {
        return Err(NotClean::reported("similarity-rs"));
    }
    Ok(())
}

/// The `(path, text)` of every Rust source under `roots`.
fn source_files(
    workspace_root: &Path,
    roots: &[String],
    include_tests: bool,
) -> Result<Vec<(String, String)>> {
    let mut files = BTreeMap::new();
    for root in roots {
        let path = workspace_root.join(root);
        if !path.exists() {
            bail!("similarity scan root does not exist: {}", path.display());
        }
        let candidates = if path.is_file() {
            vec![path]
        } else {
            walk_rs_files(&path)?
        };
        for candidate in candidates {
            if candidate
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("rs")
                || candidate.components().any(|component| {
                    matches!(
                        component,
                        Component::Normal(name) if name == "target" || name == ".git"
                    )
                })
                || !include_tests && is_test_path(&candidate)
            {
                continue;
            }
            let relative = relative_to(workspace_root, &candidate)
                .to_string_lossy()
                .replace('\\', "/");
            files.insert(relative, candidate);
        }
    }
    files
        .into_iter()
        .map(|(relative, path)| {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read Rust source for similarity: {}", path.display()))?;
            Ok((relative, text))
        })
        .collect()
}

pub(super) fn is_test_path(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(component, Component::Normal(name) if name == "tests" || name == "benches")
    }) || path.file_name().is_some_and(|name| {
        name.to_str().is_some_and(|name| {
            matches!(name, "test.rs" | "tests.rs" | "bench.rs" | "benches.rs")
                || name.ends_with("_tests.rs")
                || name.ends_with("_test.rs")
        })
    })
}

fn module_sources(
    workspace_root: &Path,
    sources: &[(String, String)],
) -> Result<Vec<(String, String)>> {
    let scanned = sources
        .iter()
        .map(|(path, _)| path.as_str())
        .collect::<BTreeSet<_>>();
    let mut parents = BTreeSet::new();
    for (path, _) in sources {
        let Some(directory) = Path::new(path).parent() else {
            continue;
        };
        for ancestor in directory.ancestors() {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            for filename in ["lib.rs", "main.rs", "mod.rs"] {
                parents.insert(ancestor.join(filename));
            }
            parents.insert(ancestor.with_extension("rs"));
            if ancestor.file_name().is_some_and(|name| name == "src") {
                break;
            }
        }
    }
    let mut modules = Vec::new();
    for parent in parents {
        let relative = parent.to_string_lossy().replace('\\', "/");
        let path = workspace_root.join(&parent);
        if !scanned.contains(relative.as_str()) && path.is_file() {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read module cfg context: {}", path.display()))?;
            modules.push((relative, text));
        }
    }
    Ok(modules)
}

fn verify_and_write_report(
    capture_request: &CaptureRequest<'_>,
    report_request: &report::ReportRequest<'_>,
) -> Result<report::ArtifactSet> {
    match source_identity::verify_closing(capture_request, report_request.source_identity)? {
        ClosingCheck::Unchanged(_) => report::write(report_request),
        ClosingCheck::Drifted(drift) => {
            report::write(&report::ReportRequest {
                source_drift: Some(&drift),
                ..*report_request
            })?;
            bail!(
                "source identity drifted during similarity analysis: {} -> {}",
                drift.before().directory(),
                drift.after().directory()
            );
        }
    }
}

fn path_is_in_excluded_crate(path: &str, excluded: &[String]) -> bool {
    excluded.iter().any(|crate_name| {
        let prefix = format!("crates/{crate_name}/");
        path == format!("crates/{crate_name}") || path.starts_with(&prefix)
    })
}

fn default_roots(metadata: &Metadata, excluded: &[String], include_tests: bool) -> Vec<String> {
    let workspace_root = metadata.workspace_root.as_std_path();
    let mut out = Vec::new();
    for pkg in metadata.workspace_packages() {
        let name = pkg.name.as_str();
        if excluded.iter().any(|e| e == name) {
            continue;
        }
        let Some(package_root) = pkg.manifest_path.parent() else {
            continue;
        };
        let root = if include_tests {
            package_root.as_std_path().to_path_buf()
        } else {
            package_root.join("src").into_std_path_buf()
        };
        if root.is_dir() {
            out.push(
                root.strip_prefix(workspace_root)
                    .unwrap_or(&root)
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn gate_config_is_required_and_rejects_unknown_fields() {
        for source in [
            "",
            "[gate]",
            "[gate]\nmin_behavior = 0.9\nunknown = true",
            "[gate]\nmin_behavior = 0.9\n[unknown]",
        ] {
            assert!(
                toml::from_str::<SimilarityConfig>(source).is_err(),
                "{source}"
            );
        }
        let config: SimilarityConfig =
            toml::from_str("[gate]\nmin_behavior = 0.9").expect("valid gate config");
        assert_eq!(config.gate.min_behavior, 0.9);
    }

    #[test]
    fn gate_threshold_must_be_a_finite_fraction() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(temp.path().join(".config")).expect("config directory");
        for threshold in ["-0.1", "1.1", "nan", "inf"] {
            fs::write(
                temp.path().join(consts::SIMILARITY_CONFIG_REL),
                format!("[gate]\nmin_behavior = {threshold}"),
            )
            .expect("config fixture");
            assert!(SimilarityConfig::load(temp.path()).is_err(), "{threshold}");
        }
    }

    #[test]
    fn scoped_scan_reads_parent_cfg_without_scanning_parent_structs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let directory = temp.path().join("crates/sample/src");
        fs::create_dir_all(&directory).expect("source directory");
        fs::write(
            directory.join("lib.rs"),
            r#"
            struct Unscanned(u64);
            #[cfg(feature = "left")] mod left;
            #[cfg(not(feature = "left"))] mod right;
        "#,
        )
        .expect("root module");
        let source = "struct Count(u64); impl Count { fn next(&self) -> u64 { self.0 + 1 } }";
        for name in ["left", "right"] {
            fs::write(directory.join(format!("{name}.rs")), source).expect("module");
        }
        let roots = vec![
            "crates/sample/src/left.rs".to_string(),
            "crates/sample/src/right.rs".to_string(),
        ];
        let sources = source_files(temp.path(), &roots, false).expect("sources");
        let modules = module_sources(temp.path(), &sources).expect("module context");
        let report =
            analysis::analyze_sources(&sources, &modules, &SimilarityConfig::default(), false)
                .expect("scoped analysis");
        assert_eq!(report.abstractions, 2);
        assert!(report.candidates.is_empty());
    }

    #[test]
    fn production_scan_omits_test_paths_but_strict_scan_keeps_them() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("crate/src");
        let tests = src.join("tests");
        fs::create_dir_all(&tests).expect("create test directory");
        fs::write(src.join("lib.rs"), "struct Production;").expect("write production source");
        fs::write(tests.join("fixture.rs"), "struct Fixture;").expect("write test source");
        let roots = vec!["crate/src".to_string()];

        let production = source_files(temp.path(), &roots, false).expect("production files");
        let strict = source_files(temp.path(), &roots, true).expect("strict files");

        assert_eq!(production.len(), 1);
        assert_eq!(strict.len(), 2);
    }

    #[test]
    fn similarity_can_include_project_default_exclusions() {
        let command = SimilarityArgs::augment_args(clap::Command::new("similarity"));
        let matches = command.try_get_matches_from([
            "similarity",
            "--gate",
            "--include-default-excluded",
            "--profile",
            "strict",
        ]);

        assert!(
            matches.is_ok(),
            "complete profile override should parse: {matches:?}"
        );
    }

    fn init_similarity_git_fixture() -> (tempfile::TempDir, String) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("crates/sample/src")).expect("create sample");
        fs::write(root.join(".gitignore"), "/target/\n").expect("write gitignore");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/sample\"]\nresolver = \"2\"\n",
        )
        .expect("write workspace cargo");
        fs::write(
            root.join("crates/sample/Cargo.toml"),
            "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write sample cargo");
        fs::write(
            root.join("crates/sample/src/lib.rs"),
            "pub struct PairA { pub x: u32 }\npub fn one() -> u32 { 1 }\n",
        )
        .expect("write sample lib");
        fs::create_dir_all(root.join(".config")).expect("create .config");
        fs::write(
            root.join(".config/xtask.toml"),
            "[tools.similarity-rs]\nprogram = \"true\"\n",
        )
        .expect("write xtask.toml");
        fs::write(
            root.join(consts::SIMILARITY_CONFIG_REL),
            "[gate]\nmin_behavior = 0.9\n",
        )
        .expect("write similarity.toml");
        MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .exec()
            .expect("generate workspace lockfile");
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Tester"],
            vec![
                "add",
                ".gitignore",
                "Cargo.toml",
                "Cargo.lock",
                "crates/sample/Cargo.toml",
                "crates/sample/src/lib.rs",
                ".config/xtask.toml",
                consts::SIMILARITY_CONFIG_REL,
            ],
            vec!["commit", "-q", "-m", "initial"],
        ] {
            let status = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(&args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        }
        let head = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["rev-parse", "--verify", "HEAD"])
                .output()
                .expect("git rev-parse")
                .stdout,
        )
        .expect("utf8 head")
        .trim()
        .to_owned();
        (temp, head)
    }

    #[cfg(unix)]
    #[test]
    fn dirty_same_head_edits_produce_distinct_similarity_directories() {
        let (temp, head) = init_similarity_git_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let args = SimilarityArgs {
            gate: false,
            profile: Profile::Advisory,
            paths: vec!["crates/sample/src".to_owned()],
            include_default_excluded: false,
        };

        fs::write(
            root.join("crates/sample/src/lib.rs"),
            "pub struct PairA { pub x: u32 }\npub fn one() -> u32 { 2 }\n",
        )
        .expect("first edit");
        run(&args, &ctx).expect("first similarity run");

        fs::write(
            root.join("crates/sample/src/lib.rs"),
            "pub struct PairA { pub x: u32 }\npub fn one() -> u32 { 3 }\n",
        )
        .expect("second edit");
        run(&args, &ctx).expect("second similarity run");

        let mut dirs: Vec<String> = fs::read_dir(root.join("target/similarity"))
            .expect("read target/similarity")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        assert_eq!(dirs.len(), 2, "expected two distinct dirty dirs: {dirs:?}");
        for dir in &dirs {
            assert!(dir.starts_with(&format!("{}-dirty-", &head[..12])));
            let manifest: serde_json::Value = serde_json::from_slice(
                &fs::read(
                    root.join("target/similarity")
                        .join(dir)
                        .join("manifest.json"),
                )
                .expect("read manifest"),
            )
            .expect("parse manifest");
            assert_eq!(manifest["revision"], dir.as_str());
            assert_eq!(manifest["source_identity"]["provenance"], "git_dirty");
            assert_eq!(manifest["source_identity"]["git_head"], head);
            assert_eq!(manifest["source_identity"]["directory"], dir.as_str());
        }
    }

    #[test]
    fn gate_does_not_capture_source_identity() {
        let (temp, _) = init_similarity_git_fixture();
        let ctx = Ctx::load_from_manifest(&temp.path().join("Cargo.toml")).expect("context");
        fs::write(temp.path().join(".git/index"), b"invalid Git index").expect("broken index");
        let excluded = source_identity::default_excluded_outputs(&ctx);
        let scope = Scope::default();
        assert!(
            source_identity::capture(&CaptureRequest::new(temp.path(), &scope, &excluded)).is_err()
        );
        let args = SimilarityArgs {
            gate: true,
            profile: Profile::Audit,
            paths: Vec::new(),
            include_default_excluded: false,
        };
        run(&args, &ctx).expect("gate analyzes sources without artifact identity");
        assert!(!temp.path().join("target/similarity").exists());
    }

    #[cfg(unix)]
    #[test]
    fn external_analyzer_drift_is_recorded_before_success() {
        let (temp, _) = init_similarity_git_fixture();
        let root = temp.path();
        let program = root.join("analyzer.sh");
        fs::write(&program, "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  printf 'similarity-rs 1\\n'\n  exit 0\nfi\nprintf '\\npub fn external_edit() {}\\n' >> crates/sample/src/lib.rs\n")
            .expect("analyzer script");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("executable");
        fs::write(
            root.join(".config/xtask.toml"),
            format!("[tools.similarity-rs]\nprogram = {program:?}\n"),
        )
        .expect("analyzer config");
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
        let excluded = source_identity::default_excluded_outputs(&ctx);
        let scope = Scope::default();
        let before = source_identity::capture(&CaptureRequest::new(root, &scope, &excluded))
            .expect("starting source");
        let args = SimilarityArgs {
            gate: false,
            profile: Profile::Advisory,
            paths: vec!["crates/sample/src".to_owned()],
            include_default_excluded: false,
        };
        let error = run(&args, &ctx).expect_err("external source drift must fail");
        assert!(error.to_string().contains("source identity drifted"));
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(
                root.join("target/similarity")
                    .join(before.directory())
                    .join("manifest.json"),
            )
            .expect("manifest"),
        )
        .expect("manifest JSON");
        assert_eq!(manifest["status"], "incomplete");
        assert_eq!(
            manifest["source_identity"],
            serde_json::to_value(&before).expect("stamp")
        );
        assert_eq!(
            manifest["source_drift"]["before"]["directory"],
            before.directory()
        );
        assert_ne!(
            manifest["source_drift"]["after"]["directory"],
            before.directory()
        );
    }

    #[test]
    fn closing_drift_marks_similarity_manifest_incomplete_and_errors() {
        let (temp, _) = init_similarity_git_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let excluded = source_identity::default_excluded_outputs(&ctx);
        let scope = Scope::default();
        let req = CaptureRequest::new(root, &scope, &excluded);
        let start_source = source_identity::capture(&req).expect("starting stamp");
        let roots = vec!["crates/sample/src".to_owned()];
        let sources = source_files(root, &roots, false).expect("sources");
        let modules = module_sources(root, &sources).expect("modules");
        let report =
            analysis::analyze_sources(&sources, &modules, &SimilarityConfig::default(), false)
                .expect("report");
        let chains = chains::detect(&sources, &ChainConfig::default()).expect("chains");

        // Mutate tracked source before closing verification.
        fs::write(
            root.join("crates/sample/src/lib.rs"),
            "pub struct PairA { pub x: u32 }\npub fn one() -> u32 { 99 }\n",
        )
        .expect("drift edit");

        let output = root
            .join("target/similarity")
            .join(start_source.directory());
        let error = verify_and_write_report(
            &req,
            &report::ReportRequest {
                output: &output,
                source_identity: &start_source,
                source_drift: None,
                profile: Profile::Advisory,
                roots: &roots,
                include_default_excluded: false,
                report: &report,
                chains: &chains,
            },
        )
        .err()
        .expect("drift must fail");

        assert!(error.to_string().contains("source identity drifted"));
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("manifest.json")).expect("read manifest"))
                .expect("parse manifest");
        assert_eq!(manifest["status"], "incomplete");
        assert_eq!(manifest["revision"], start_source.directory());
        assert_eq!(
            manifest["source_identity"]["directory"],
            start_source.directory()
        );
        assert_eq!(
            manifest["source_drift"]["before"]["directory"],
            start_source.directory()
        );
        assert_ne!(
            manifest["source_drift"]["after"]["directory"],
            start_source.directory()
        );
    }
}
