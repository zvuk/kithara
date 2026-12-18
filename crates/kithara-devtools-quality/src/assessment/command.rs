use std::{io::Write as _, path::PathBuf};

use anyhow::{Result, bail};
use clap::{Args, ValueEnum};
use kithara_devtools_context::Ctx;
use kithara_devtools_ratchet::source_identity::ClosingCheck;
use serde::{Deserialize, Serialize};

use super::{artifact, collect, model::AnalysisStatus, orchestrator};

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    derive_more::Display,
    Deserialize,
    Eq,
    PartialEq,
    Serialize,
    ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum AssessmentProfile {
    #[default]
    #[display("product")]
    Product,
    #[display("complete")]
    Complete,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    derive_more::Display,
    Deserialize,
    Eq,
    PartialEq,
    Serialize,
    ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum AssessmentDepth {
    #[default]
    #[display("standard")]
    Standard,
    #[display("deep")]
    Deep,
}

#[derive(Debug, Args)]
pub struct AssessArgs {
    /// Select the standard signal set or every heavyweight analyzer.
    #[arg(long, value_enum, default_value_t)]
    pub depth: AssessmentDepth,

    /// Include production code only, or every workspace surface.
    #[arg(long, value_enum, default_value_t)]
    pub profile: AssessmentProfile,

    /// Compare against an earlier assessment directory or JSON artifact.
    #[arg(long)]
    pub baseline: Option<PathBuf>,

    /// Assess one Cargo package instead of the complete workspace.
    #[arg(long = "crate", conflicts_with = "module")]
    pub krate: Option<String>,

    /// Assess one canonical `package::module` subtree.
    #[arg(long, conflicts_with = "krate")]
    pub module: Option<String>,

    /// Rebuild the assessment only from existing artifacts and baselines.
    #[arg(long)]
    pub reuse_existing: bool,
}

/// Run a repository quality assessment.
///
/// # Errors
///
/// Returns an error if collecting signals, executing analyzers, or writing artifacts fails.
pub fn run(args: &AssessArgs, ctx: &Ctx) -> Result<()> {
    let start_source = collect::capture_source(ctx)?;
    let draft = collect::collect(args, ctx, &start_source, &[])?;
    let _custody = artifact::begin_publication(&draft.output_directory)?;
    let mut stages = if args.reuse_existing {
        orchestrator::reuse(&draft.output_directory)?
    } else {
        orchestrator::refresh(args, ctx, &start_source, &draft.output_directory)?
    };
    let mut assessment = collect::collect(args, ctx, &start_source, &stages)?;
    assessment.output_directory = draft.output_directory.clone();
    artifact::write_payloads(&assessment, &ctx.root, &ctx.config.quality.render)?;
    if let ClosingCheck::Drifted(drift) = collect::verify_closing_source(ctx, &start_source)? {
        stages.push(orchestrator::record_revision_drift(
            &ctx.root,
            &draft.output_directory,
            &drift,
        )?);
        assessment = collect::collect(args, ctx, &start_source, &stages)?;
        assessment.output_directory = draft.output_directory;
        artifact::write_payloads(&assessment, &ctx.root, &ctx.config.quality.render)?;
    }
    let artifacts = artifact::publish_manifest(&assessment)?;
    writeln!(
        std::io::stdout().lock(),
        "==> {}",
        artifacts.document.display()
    )?;
    if assessment.status == AnalysisStatus::Partial {
        bail!("quality assessment is partial; preserved artifacts contain the broken stages");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::Value;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn product_assessment_accepts_members_without_src_directories() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['app','fixture','checks']\nresolver='3'\n",
        )
        .expect("workspace");
        for (path, text) in [
            (
                "app/Cargo.toml",
                "[package]\nname='app'\nversion='0.1.0'\nedition='2024'\n",
            ),
            ("app/src/lib.rs", "pub struct App;\n"),
            (
                "fixture/Cargo.toml",
                "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='fixture.rs'\n",
            ),
            ("fixture/fixture.rs", "pub struct Fixture;\n"),
            (
                "checks/Cargo.toml",
                "[package]\nname='checks'\nversion='0.1.0'\nedition='2024'\n[[test]]\nname='cases'\npath='cases.rs'\n",
            ),
            ("checks/cases.rs", "#[test]\nfn case() {}\n"),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            fs::write(path, text).expect("fixture file");
        }
        assert!(!root.join("fixture/src").exists());
        assert!(!root.join("checks/src").exists());
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
        let source = collect::capture_source(&ctx).expect("source");
        let output = collect::output_directory(
            root,
            source.directory(),
            AssessmentProfile::Product,
            AssessmentDepth::Standard,
        );
        for package in [None, Some("fixture"), Some("checks")] {
            let args = AssessArgs {
                profile: AssessmentProfile::Product,
                depth: AssessmentDepth::Standard,
                krate: package.map(str::to_owned),
                module: None,
                baseline: None,
                reuse_existing: true,
            };
            run(&args, &ctx).expect("product assessment without conventional src");
            let assessment: Value = serde_json::from_slice(
                &fs::read(output.join("assessment.json")).expect("assessment artifact"),
            )
            .expect("assessment JSON");
            assert_eq!(assessment["scope"]["workspace_loc"], 1);
            assert_eq!(
                assessment["scope"]["loc"],
                if package.is_none() { 1 } else { 0 }
            );
        }
    }

    #[test]
    fn assessment_writes_debt_verdict_and_stable_artifacts() {
        let temp = tempdir().expect("tempdir");
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo\"]\nresolver = \"3\"\n",
        )
        .expect("workspace manifest");
        fs::create_dir_all(temp.path().join("demo/src")).expect("source directory");
        fs::write(
            temp.path().join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        fs::write(
            temp.path().join("demo/src/lib.rs"),
            "pub struct Demo { a: u8, b: u8 }\nimpl Demo {\n    pub fn a(&self) -> u8 { self.a }\n    pub fn b(&self) -> u8 { self.b }\n}\n",
        )
        .expect("source");
        for namespace in ["arch", "style", "idioms"] {
            fs::create_dir_all(temp.path().join(".config").join(namespace))
                .expect("baseline directory");
        }
        fs::write(
            temp.path().join(".config/arch/baseline.toml"),
            "schema_version = 1\n\n[file_size]\n\"demo/src/lib.rs\" = 100\n",
        )
        .expect("arch baseline");
        fs::write(
            temp.path().join(".config/style/baseline.toml"),
            "schema_version = 1\n",
        )
        .expect("style baseline");
        fs::write(
            temp.path().join(".config/idioms/baseline.toml"),
            "schema_version = 1\n\n[fat_loop_body]\n\"demo/src/lib.rs\" = 1\n",
        )
        .expect("idioms baseline");
        let ctx = Ctx::load_from_manifest(&temp.path().join("Cargo.toml")).expect("context");
        let args = AssessArgs {
            profile: AssessmentProfile::Product,
            depth: AssessmentDepth::Standard,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: true,
        };

        run(&args, &ctx).expect("assessment");

        let source = collect::capture_source(&ctx).expect("capture source");
        let output = collect::output_directory(
            temp.path(),
            source.directory(),
            AssessmentProfile::Product,
            AssessmentDepth::Standard,
        );
        assert!(output.join("manifest.json").is_file());
        assert!(output.join("assessment.md").is_file());
        let assessment: Value = serde_json::from_slice(
            &fs::read(output.join("assessment.json")).expect("assessment JSON"),
        )
        .expect("valid assessment JSON");
        assert_eq!(assessment["revision"], source.directory());
        assert_eq!(
            assessment["source_identity"]["directory"],
            source.directory()
        );
        assert_eq!(assessment["summary"]["debt_units"], 101);
        assert_eq!(assessment["summary"]["debt_threshold"], 100);
        assert_eq!(assessment["verdict"], "refactor");
        assert_eq!(assessment["scope"]["kind"], "workspace");
        assert_eq!(
            assessment["lcom4"]["types"][0]["groups"]
                .as_array()
                .expect("groups")
                .len(),
            2
        );
        let markdown = fs::read_to_string(output.join("assessment.md")).expect("Markdown");
        assert!(markdown.contains("hard-invariant findings"));
        assert!(markdown.contains("debt baseline comparison"));
        assert!(markdown.contains("corroborated by multiple tools"));
        assert!(!markdown.contains("The debt threshold or regression policy is exceeded"));
        assert!(markdown.contains("Type cohesion (LCOM4)"));
        assert!(markdown.contains("demo::Demo"));
        let manifest: Value =
            serde_json::from_slice(&fs::read(output.join("manifest.json")).expect("manifest JSON"))
                .expect("valid manifest JSON");
        for file in manifest["files"]
            .as_object()
            .expect("manifest files")
            .values()
        {
            let name = file.as_str().expect("manifest file name");
            assert!(output.join(name).exists(), "missing {name}");
        }
    }

    #[test]
    fn a_failed_document_keeps_diagnostics_without_an_accepted_manifest() {
        let temp = tempdir().expect("tempdir");
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo\"]\nresolver = \"3\"\n",
        )
        .expect("workspace manifest");
        fs::create_dir_all(temp.path().join("demo/src")).expect("source directory");
        fs::write(
            temp.path().join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        fs::write(temp.path().join("demo/src/lib.rs"), "pub struct Demo;\n").expect("source");
        let ctx = Ctx::load_from_manifest(&temp.path().join("Cargo.toml")).expect("context");
        let source = collect::capture_source(&ctx).expect("capture source");
        let output = collect::output_directory(
            temp.path(),
            source.directory(),
            AssessmentProfile::Product,
            AssessmentDepth::Standard,
        );
        fs::create_dir_all(&output).expect("create output");
        fs::write(output.join("manifest.json"), "{\"status\":\"complete\"}\n")
            .expect("accepted manifest");
        fs::create_dir(output.join("assessment.md")).expect("block the final document");
        let args = AssessArgs {
            profile: AssessmentProfile::Product,
            depth: AssessmentDepth::Standard,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: true,
        };

        let error = run(&args, &ctx).expect_err("blocked document must fail");

        assert!(error.to_string().contains("assessment.md"));
        assert!(!output.join("manifest.json").exists());
        assert!(output.join("assessment.json").is_file());
    }

    #[test]
    fn a_contending_writer_is_refused_before_the_holder_changes() {
        let temp = tempdir().expect("tempdir");
        let output = temp
            .path()
            .join("target/quality-assessment/held/product-standard");
        let other = temp
            .path()
            .join("target/quality-assessment/free/product-standard");
        fs::create_dir_all(&output).expect("create output");
        fs::write(output.join("manifest.json"), "accepted\n").expect("accepted manifest");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(output.join(".publication.lock"))
            .expect("open publication lock");
        let holder = kithara_devtools_context::lock::FileLock::try_exclusive(lock_file)
            .expect("hold publication custody");

        let error = artifact::begin_publication(&output).expect_err("contention must be refused");
        assert!(error.to_string().contains("publication custody"));
        assert_eq!(
            fs::read_to_string(output.join("manifest.json")).expect("read holder manifest"),
            "accepted\n"
        );
        artifact::begin_publication(&other).expect("a different output stays admissible");

        drop(holder);
        let _custody =
            artifact::begin_publication(&output).expect("released custody admits a later attempt");
        assert!(!output.join("manifest.json").exists());
    }

    #[test]
    fn lcom4_changes_do_not_change_debt_or_verdict() {
        let temp = tempdir().expect("directory");
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo\"]\nresolver = \"3\"\n",
        )
        .expect("workspace");
        fs::create_dir_all(temp.path().join("demo/src")).expect("source directory");
        fs::write(
            temp.path().join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package");
        let source = temp.path().join("demo/src/lib.rs");
        fs::write(&source, "pub struct Pair { a: u8, b: u8 } impl Pair { fn a(&self) { self.a; } fn b(&self) { self.b; } }").expect("disconnected source");
        let ctx = Ctx::load_from_manifest(&temp.path().join("Cargo.toml")).expect("context");
        let args = AssessArgs {
            depth: AssessmentDepth::Standard,
            profile: AssessmentProfile::Product,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: true,
        };
        let disconnected_source = collect::capture_source(&ctx).expect("disconnected source");
        let disconnected = collect::collect(&args, &ctx, &disconnected_source, &[])
            .expect("disconnected assessment");
        fs::write(&source, "pub struct Pair { a: u8, b: u8 } impl Pair { fn a(&self) { self.a; } fn b(&self) { self.a; } }").expect("connected source");
        let connected_source = collect::capture_source(&ctx).expect("connected source");
        let connected =
            collect::collect(&args, &ctx, &connected_source, &[]).expect("connected assessment");
        assert_eq!(disconnected.lcom4.types[0].lcom4, 2);
        assert_eq!(connected.lcom4.types[0].lcom4, 1);
        assert_eq!(disconnected.verdict, connected.verdict);
        assert_eq!(
            disconnected.summary.debt_units,
            connected.summary.debt_units
        );
        assert_eq!(disconnected.summary.findings, connected.summary.findings);
    }

    #[test]
    fn profiles_exclude_tooling_by_default_but_explicit_scope_restores_it() {
        let temp = tempdir().expect("tempdir");
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo\", \"tooling\"]\nresolver = \"3\"\n",
        )
        .expect("workspace manifest");
        for (directory, name) in [("demo", "demo"), ("tooling", "dev-tool")] {
            fs::create_dir_all(temp.path().join(directory).join("src")).expect("source directory");
            fs::write(
                temp.path().join(directory).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            )
            .expect("package manifest");
            fs::write(
                temp.path().join(directory).join("src/lib.rs"),
                "pub struct Demo;\n",
            )
            .expect("source");
        }
        fs::create_dir_all(temp.path().join(".config/arch")).expect("baseline directory");
        fs::write(
            temp.path().join(".config/arch/baseline.toml"),
            "schema_version = 1\n\n[file_size]\n\
             \"demo/src/lib.rs\" = 1\n\
             \"tooling/src/lib.rs\" = 100\n",
        )
        .expect("baseline");
        fs::write(
            temp.path().join(".config/xtask.toml"),
            "[architecture.filters]\nexclude_crates = [\"dev-*\"]\n",
        )
        .expect("xtask config");
        let ctx = Ctx::load_from_manifest(&temp.path().join("Cargo.toml")).expect("context");
        let mut args = AssessArgs {
            profile: AssessmentProfile::Product,
            depth: AssessmentDepth::Standard,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: true,
        };

        let source = collect::capture_source(&ctx).expect("capture source");
        run(&args, &ctx).expect("product assessment");
        let product: Value = serde_json::from_slice(
            &fs::read(
                collect::output_directory(
                    temp.path(),
                    source.directory(),
                    AssessmentProfile::Product,
                    AssessmentDepth::Standard,
                )
                .join("assessment.json"),
            )
            .expect("product assessment"),
        )
        .expect("product JSON");
        assert_eq!(product["summary"]["debt_units"], 1);

        args.profile = AssessmentProfile::Complete;
        run(&args, &ctx).expect("complete assessment");
        let complete: Value = serde_json::from_slice(
            &fs::read(
                collect::output_directory(
                    temp.path(),
                    source.directory(),
                    AssessmentProfile::Complete,
                    AssessmentDepth::Standard,
                )
                .join("assessment.json"),
            )
            .expect("complete assessment"),
        )
        .expect("complete JSON");
        assert_eq!(complete["summary"]["debt_units"], 101);

        args.profile = AssessmentProfile::Product;
        args.krate = Some("dev-tool".to_owned());
        run(&args, &ctx).expect("explicit tooling assessment");
        let selected: Value = serde_json::from_slice(
            &fs::read(
                collect::output_directory(
                    temp.path(),
                    source.directory(),
                    AssessmentProfile::Product,
                    AssessmentDepth::Standard,
                )
                .join("assessment.json"),
            )
            .expect("selected assessment"),
        )
        .expect("selected JSON");
        assert_eq!(selected["summary"]["debt_units"], 100);
        assert_eq!(selected["scope"]["name"], "dev-tool");
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        #[test]
        fn closing_drift_records_broken_stability_stage_and_keeps_starting_stamp() {
            let temp = tempdir().expect("tempdir");
            let root = temp.path();
            fs::write(
                root.join("Cargo.toml"),
                "[workspace]\nmembers = [\"demo\"]\nresolver = \"3\"\n",
            )
            .expect("workspace");
            fs::create_dir_all(root.join("demo/src")).expect("demo dir");
            fs::write(
                root.join("demo/Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            )
            .expect("demo Cargo.toml");
            fs::write(root.join("demo/src/lib.rs"), "pub fn initial() {}\n").expect("demo lib");
            fs::create_dir_all(root.join(".config")).expect(".config");
            fs::write(
                root.join(".config/xtask.toml"),
                "[[quality.assessment.deep_stages]]\n\
                 name = \"mutate-source\"\n\
                 tools = [\"mutate-source\"]\n\
                 command = [\"sh\", \"-c\", \"printf 'pub fn added() {}\\n' >> demo/src/lib.rs\"]\n",
            )
            .expect("xtask.toml");
            let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
            let start_source = collect::capture_source(&ctx).expect("starting stamp");
            let args = AssessArgs {
                profile: AssessmentProfile::Product,
                depth: AssessmentDepth::Deep,
                krate: None,
                module: None,
                baseline: None,
                reuse_existing: false,
            };

            let error = run(&args, &ctx).expect_err("mid-run drift must fail partial");
            assert!(error.to_string().contains("quality assessment is partial"));

            let output = collect::output_directory(
                root,
                start_source.directory(),
                AssessmentProfile::Product,
                AssessmentDepth::Deep,
            );
            let assessment: Value = serde_json::from_slice(
                &fs::read(output.join("assessment.json")).expect("read assessment"),
            )
            .expect("parse assessment");
            assert_eq!(assessment["revision"], start_source.directory());
            assert_eq!(
                assessment["source_identity"]["directory"],
                start_source.directory()
            );
            assert!(
                assessment["stages"]
                    .as_array()
                    .expect("stages")
                    .iter()
                    .any(|stage| {
                        stage["name"] == "working-tree-stability" && stage["status"] == "broken"
                    })
            );
            let stability_log = fs::read_to_string(output.join("logs/working-tree-stability.log"))
                .expect("stability log");
            assert!(stability_log.contains(&format!("before: {}", start_source.directory())));
        }
    }
}
