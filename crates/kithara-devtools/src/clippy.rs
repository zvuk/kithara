use std::{collections::BTreeSet, fs, path::Path, process::Command};

use anyhow::{Context, Result, bail};
use cargo_metadata::{Metadata, MetadataCommand, Package, Target, TargetKind};
use clap::Args;
use tracing::info;

use crate::{Ctx, sccache, verdict::ChildFailure};

/// Arguments for the Clippy gate (`just check clippy`).
#[derive(Debug, Default, Args)]
pub struct ClippyArgs {
    /// Restrict Clippy to the packages declared by a configured test lane.
    #[arg(long)]
    pub lane: Option<String>,
    /// Keep lane packages containing Apple-specific Rust code or owning configured Apple features.
    #[arg(long, requires = "lane")]
    pub apple_cfg: bool,
    /// Extra Cargo features for the selected packages.
    #[arg(long, value_delimiter = ',')]
    pub features: Vec<String>,
}

/// Arguments for the `cargo check` gate (`just check workspace`).
#[derive(Debug, Default, Args)]
pub struct CheckArgs {
    /// Restrict `cargo check` to the packages declared by a configured test lane.
    #[arg(long)]
    pub lane: Option<String>,
}

/// Run the workspace or lane-scoped Clippy gate with the caching that suits
/// where it runs.
///
/// The recipe used to state one caching policy for both, which is one policy too
/// few: see [`sccache::clippy_cleared`] for why a workstation and a CI job want
/// opposite halves of a trade they cannot both have.
///
/// The gate lints every target, not only the libraries and binaries Cargo picks
/// by default: `#[cfg(test)]` modules, integration tests, benches and examples
/// compile only under their own targets, and the lint policy holds them to the
/// same standard. Native targets gated behind non-default `required-features`
/// are linted in follow-up `cargo clippy` passes derived from `cargo metadata`;
/// `#![cfg(target_arch = "wasm32")]` targets are explicitly deferred to the
/// `wasm32-unknown-unknown` target lanes (`linux-wasm` / `web-chromium`).
///
/// Native product features come from the selected project's configuration.
///
/// # Errors
///
/// Returns an error when the lane is unknown, Clippy cannot be started, or any
/// Clippy pass reports a lint or compile error.
pub(crate) fn run(args: &ClippyArgs, ctx: &Ctx) -> Result<()> {
    let mut plan = build_clippy_plan(ctx, args, cfg!(target_os = "macos"))?;
    run_clippy_command(&mut plan.clippy, "clippy")?;
    if !plan.deferred_wasm_targets.is_empty() {
        info!(
            targets = ?plan.deferred_wasm_targets,
            "deferring wasm32-only required-features targets to wasm target lanes"
        );
    }
    for cmd in &mut plan.required_features_clippy {
        run_clippy_command(cmd, "clippy required-features")?;
    }
    Ok(())
}

fn run_clippy_command(cmd: &mut Command, label: &str) -> Result<()> {
    for name in sccache::clippy_cleared() {
        cmd.env_remove(name);
    }
    let status = cmd
        .status()
        .with_context(|| format!("failed to run `{label}`"))?;
    if !status.success() {
        return Err(ChildFailure::inherited(label.to_owned(), status.code()));
    }
    Ok(())
}

struct ClippyPlan {
    clippy: Command,
    deferred_wasm_targets: Vec<String>,
    required_features_clippy: Vec<Command>,
}

/// Run `cargo check` across the whole workspace or a single configured lane's
/// packages.
///
/// # Errors
///
/// Returns an error when the lane is unknown, `cargo check` cannot be started,
/// or checking fails.
pub(crate) fn run_check(args: &CheckArgs, ctx: &Ctx) -> Result<()> {
    let mut cmd = build_check_command(ctx, args.lane.as_deref(), cfg!(target_os = "macos"))?;
    let status = cmd.status().context("failed to run `cargo check`")?;
    if !status.success() {
        return Err(ChildFailure::inherited("check".to_owned(), status.code()));
    }
    Ok(())
}

fn lane_packages<'a>(ctx: &'a Ctx, lane_name: &str) -> Result<&'a [String]> {
    let Some(lane) = ctx.config.test.lanes.get(lane_name) else {
        let known: Vec<&str> = ctx.config.test.lanes.keys().map(String::as_str).collect();
        bail!(
            "unknown lane `{lane_name}`; known lanes: {}",
            known.join(", ")
        );
    };
    if lane.cargo.packages.is_empty() {
        bail!("lane `{lane_name}` declares no packages");
    }
    Ok(&lane.cargo.packages)
}

fn apple_packages(
    metadata: &Metadata,
    candidates: &[String],
    macos_features: &[String],
) -> Result<Vec<String>> {
    let candidate_names: BTreeSet<_> = candidates.iter().map(String::as_str).collect();
    let members: Vec<_> = metadata
        .workspace_packages()
        .into_iter()
        .filter(|package| candidate_names.contains(package.name.as_str()))
        .collect();
    if members.len() != candidate_names.len() {
        bail!("Apple Clippy lane must name workspace packages");
    }
    let roots: Vec<&Path> = members
        .iter()
        .flat_map(|package| {
            package
                .targets
                .iter()
                .map(|target| target.src_path.as_std_path())
        })
        .collect();
    let apple_sources = kithara_devtools_arch::apple_cfg_targets(&roots)?;
    let mut names: Vec<_> = members
        .into_iter()
        .filter(|package| {
            macos_features
                .iter()
                .any(|feature| package_has_feature(package, feature))
                || package
                    .targets
                    .iter()
                    .any(|target| apple_sources.contains(target.src_path.as_std_path()))
        })
        .map(|package| package.name.to_string())
        .collect();
    names.sort_unstable();
    if names.is_empty() {
        bail!("lane declares no Apple Clippy packages");
    }
    Ok(names)
}

fn package_feature_name<'a>(package: &Package, feature: &'a str) -> Option<&'a str> {
    let name = match feature.split_once('/') {
        Some((owner, name)) if owner == package.name.as_str() => name,
        Some(_) => return None,
        None => feature,
    };
    package.features.contains_key(name).then_some(name)
}

fn package_has_feature(package: &Package, feature: &str) -> bool {
    package_feature_name(package, feature).is_some()
}

fn enabled_package_features<'a>(
    package: &'a Package,
    extra_features: &[&str],
) -> BTreeSet<&'a str> {
    let mut enabled = BTreeSet::new();
    if let Some((default_key, _)) = package.features.get_key_value("default") {
        enabled.insert(default_key.as_str());
    }
    for &extra in extra_features {
        if let Some(name) = package_feature_name(package, extra)
            && let Some((key, _)) = package.features.get_key_value(name)
        {
            enabled.insert(key.as_str());
        }
    }
    loop {
        let before = enabled.len();
        let current: Vec<&str> = enabled.iter().copied().collect();
        for name in current {
            if let Some(entries) = package.features.get(name) {
                for entry in entries {
                    if let Some((key, _)) = package.features.get_key_value(entry.as_str()) {
                        enabled.insert(key.as_str());
                    }
                }
            }
        }
        if enabled.len() == before {
            break;
        }
    }
    enabled
}

fn target_selector_flag(target: &Target) -> Option<&'static str> {
    if target.kind.contains(&TargetKind::Bin) {
        Some("--bin")
    } else if target.kind.contains(&TargetKind::Test) {
        Some("--test")
    } else if target.kind.contains(&TargetKind::Bench) {
        Some("--bench")
    } else if target.kind.contains(&TargetKind::Example) {
        Some("--example")
    } else {
        None
    }
}

fn is_wasm32_only_target(target: &Target) -> bool {
    let Ok(source) = fs::read_to_string(target.src_path.as_std_path()) else {
        return false;
    };
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if !trimmed.starts_with("#![") {
            break;
        }
        let compact: String = trimmed.chars().filter(|ch| !ch.is_whitespace()).collect();
        if compact == "#![cfg(target_arch=\"wasm32\")]" {
            return true;
        }
    }
    false
}

fn required_features_clippy_commands(
    ctx: &Ctx,
    metadata: &Metadata,
    selected_packages: Option<&[String]>,
    extra_features: &[&str],
) -> (Vec<Command>, Vec<String>) {
    let mut workspace_packages: Vec<&Package> = metadata
        .workspace_packages()
        .into_iter()
        .filter(|package| {
            selected_packages
                .is_none_or(|selected| selected.iter().any(|name| name == package.name.as_str()))
        })
        .collect();
    workspace_packages.sort_by(|left, right| left.name.cmp(&right.name));

    let mut commands = Vec::new();
    let mut deferred_wasm_targets = Vec::new();
    for package in workspace_packages {
        let enabled = enabled_package_features(package, extra_features);
        let mut missing_features = BTreeSet::new();
        let mut selectors: Vec<(&'static str, &str)> = Vec::new();
        for target in &package.targets {
            let target_missing: Vec<&str> = target
                .required_features
                .iter()
                .map(String::as_str)
                .filter(|feature| !enabled.contains(*feature))
                .collect();
            if target_missing.is_empty() {
                continue;
            }
            if !cfg!(target_arch = "wasm32") && is_wasm32_only_target(target) {
                deferred_wasm_targets.push(format!("{}:{}", package.name, target.name));
                continue;
            }
            let Some(flag) = target_selector_flag(target) else {
                continue;
            };
            selectors.push((flag, target.name.as_str()));
            missing_features.extend(target_missing);
        }
        if selectors.is_empty() {
            continue;
        }
        let mut package_features = BTreeSet::new();
        for feature in missing_features {
            package_features.insert(feature.to_owned());
        }
        for &extra in extra_features {
            if let Some(name) = package_feature_name(package, extra) {
                package_features.insert(name.to_owned());
            }
        }
        let mut cmd = Command::new(ctx.config.tools.program("cargo"));
        cmd.current_dir(&ctx.root);
        cmd.args(["clippy", "-p", package.name.as_str()]);
        let joined: Vec<String> = package_features.into_iter().collect();
        cmd.args(["--features", &joined.join(",")]);
        for (flag, name) in selectors {
            cmd.args([flag, name]);
        }
        cmd.args(["--", "-D", "warnings"]);
        commands.push(cmd);
    }
    (commands, deferred_wasm_targets)
}

fn build_clippy_plan(ctx: &Ctx, args: &ClippyArgs, is_macos: bool) -> Result<ClippyPlan> {
    let mut packages = args
        .lane
        .as_deref()
        .map(|name| lane_packages(ctx, name))
        .transpose()?;
    let metadata = MetadataCommand::new()
        .cargo_path(ctx.config.tools.program("cargo"))
        .current_dir(&ctx.root)
        .no_deps()
        .other_options(vec!["--locked".to_owned()])
        .exec()
        .context("resolve workspace packages for Clippy")?;
    let macos_features = &ctx.config.clippy.macos_features;
    let native_packages;
    let mut features = Vec::new();
    if args.apple_cfg {
        let candidates = packages.context("--apple-cfg requires a test lane")?;
        native_packages = apple_packages(&metadata, candidates, macos_features)?;
        info!(packages = ?native_packages, "Apple Clippy packages");
        packages = Some(&native_packages);
    }
    if is_macos && !macos_features.is_empty() {
        let selected: Vec<_> = metadata
            .workspace_packages()
            .into_iter()
            .filter(|package| {
                packages.is_none_or(|names| names.iter().any(|name| name == package.name.as_str()))
            })
            .collect();
        features.extend(macos_features.iter().map(String::as_str).filter(|feature| {
            selected
                .iter()
                .any(|package| package_has_feature(package, feature))
        }));
    }
    features.extend(args.features.iter().map(String::as_str));
    let mut clippy = Command::new(ctx.config.tools.program("cargo"));
    clippy.current_dir(&ctx.root);
    clippy.arg("clippy");
    match packages {
        Some(packages) => {
            for package in packages {
                clippy.args(["-p", package]);
            }
        }
        None => {
            clippy.arg("--workspace");
        }
    }
    clippy.arg("--all-targets");
    if !features.is_empty() {
        clippy.args(["--features", &features.join(",")]);
    }
    clippy.args(["--", "-D", "warnings"]);
    let (required_features_clippy, deferred_wasm_targets) =
        required_features_clippy_commands(ctx, &metadata, packages, &features);
    Ok(ClippyPlan {
        clippy,
        deferred_wasm_targets,
        required_features_clippy,
    })
}

fn build_check_command(ctx: &Ctx, lane: Option<&str>, is_macos: bool) -> Result<Command> {
    let mut cmd = Command::new(ctx.config.tools.program("cargo"));
    cmd.current_dir(&ctx.root);
    cmd.arg("check");
    match lane {
        Some(name) => {
            for package in lane_packages(ctx, name)? {
                cmd.args(["-p", package]);
            }
            if is_macos && !ctx.config.clippy.macos_features.is_empty() {
                cmd.args(["--features", &ctx.config.clippy.macos_features.join(",")]);
            }
        }
        None => {
            cmd.arg("--workspace");
        }
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::common::project::{ProjectConfig, TestLaneConfig};

    fn ctx_with_apple_lane() -> Ctx {
        let mut config = ProjectConfig::default();
        config.clippy.macos_features = vec!["kithara-ffi/apple".to_owned()];
        let mut apple = TestLaneConfig::default();
        apple.cargo.packages = vec!["kithara-apple".to_owned(), "kithara-ffi".to_owned()];
        config.test.lanes.insert("apple".to_owned(), apple);
        Ctx::new(PathBuf::from("/workspace"), config)
    }

    fn argv(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn clippy_defaults_to_workspace() {
        let (_root, ctx) = clippy_workspace();
        let plan = build_clippy_plan(&ctx, &ClippyArgs::default(), false).unwrap();
        assert_eq!(
            argv(&plan.clippy),
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings"
            ]
        );
        assert!(plan.required_features_clippy.is_empty());
        assert!(plan.deferred_wasm_targets.is_empty());
    }

    fn clippy_workspace() -> (tempfile::TempDir, Ctx) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"native\", \"portable\", \"bridge\", \"outside\"]",
        )
        .unwrap();
        for (name, source, feature) in [
            (
                "native",
                "#[cfg_attr(unix, cfg(target_vendor = \"apple\"))] mod gated;",
                "inherited",
            ),
            (
                "portable",
                "fn linux() -> bool { cfg!(target_os = \"linux\") }",
                "portable",
            ),
            ("bridge", "pub fn bridge() {}", "framework"),
            (
                "outside",
                "#[cfg(target_os = \"macos\")] fn extra() {}",
                "extra",
            ),
        ] {
            let directory = root.path().join(name);
            std::fs::create_dir_all(directory.join("src")).unwrap();
            std::fs::write(
                directory.join("Cargo.toml"),
                format!(
                    "[package]\nname = {name:?}\nversion = \"0.0.0\"\nedition = \"2024\"\n[features]\n{feature} = []"
                ),
            )
            .unwrap();
            std::fs::write(directory.join("src/lib.rs"), source).unwrap();
        }
        let mut config = ProjectConfig::default();
        config.clippy.macos_features = vec!["bridge/framework".to_owned()];
        for (name, packages) in [
            ("apple", &["native", "portable", "bridge"][..]),
            ("sync", &["portable"][..]),
        ] {
            let mut lane = TestLaneConfig::default();
            lane.cargo.packages = packages.iter().map(|name| (*name).to_owned()).collect();
            config.test.lanes.insert(name.to_owned(), lane);
        }
        let ctx = Ctx::new(root.path().to_path_buf(), config);
        (root, ctx)
    }

    #[test]
    fn macos_clippy_uses_only_features_from_selected_packages() {
        let (_root, ctx) = clippy_workspace();
        let args = ClippyArgs {
            lane: Some("sync".to_owned()),
            ..ClippyArgs::default()
        };
        let plan = build_clippy_plan(&ctx, &args, true).unwrap();
        assert_eq!(
            argv(&plan.clippy),
            [
                "clippy",
                "-p",
                "portable",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ]
        );
        assert!(plan.required_features_clippy.is_empty());

        let plan = build_clippy_plan(&ctx, &ClippyArgs::default(), true).unwrap();
        assert_eq!(
            argv(&plan.clippy),
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--features",
                "bridge/framework",
                "--",
                "-D",
                "warnings",
            ]
        );
        assert!(plan.required_features_clippy.is_empty());
    }

    #[test]
    fn apple_clippy_uses_cargo_targets_and_keeps_framework_features() {
        let (_root, ctx) = clippy_workspace();
        let args = ClippyArgs {
            lane: Some("apple".to_owned()),
            apple_cfg: true,
            features: vec!["native/inherited".to_owned()],
        };
        let plan = build_clippy_plan(&ctx, &args, true).unwrap();
        assert_eq!(
            argv(&plan.clippy),
            [
                "clippy",
                "-p",
                "bridge",
                "-p",
                "native",
                "--all-targets",
                "--features",
                "bridge/framework,native/inherited",
                "--",
                "-D",
                "warnings"
            ]
        );
        assert!(plan.required_features_clippy.is_empty());
    }

    #[test]
    fn required_features_targets_are_linted_with_missing_features_and_wasm_targets_deferred() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"gated\", \"already-default\", \"bridge\"]",
        )
        .unwrap();

        let gated = root.path().join("gated");
        std::fs::create_dir_all(gated.join("src")).unwrap();
        std::fs::create_dir_all(gated.join("benches")).unwrap();
        std::fs::create_dir_all(gated.join("tests")).unwrap();
        std::fs::write(
            gated.join("Cargo.toml"),
            "[package]\nname = \"gated\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [features]\nbench-a = []\nbench-b = []\nwasm = []\n\
             [[bench]]\nname = \"perf\"\npath = \"benches/perf.rs\"\nrequired-features = [\"bench-a\", \"bench-b\"]\n\
             [[test]]\nname = \"web_only\"\npath = \"tests/web_only.rs\"\nrequired-features = [\"wasm\"]\n",
        )
        .unwrap();
        std::fs::write(gated.join("src/lib.rs"), "").unwrap();
        std::fs::write(gated.join("benches/perf.rs"), "fn main() {}").unwrap();
        std::fs::write(
            gated.join("tests/web_only.rs"),
            "#![cfg(target_arch = \"wasm32\")]\nfn only_on_wasm() {}\n",
        )
        .unwrap();

        let already_default = root.path().join("already-default");
        std::fs::create_dir_all(already_default.join("src")).unwrap();
        std::fs::create_dir_all(already_default.join("tests")).unwrap();
        std::fs::write(
            already_default.join("Cargo.toml"),
            "[package]\nname = \"already-default\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [features]\ndefault = [\"outer\"]\nouter = [\"inner\"]\ninner = []\n\
             [[test]]\nname = \"smoke\"\npath = \"tests/smoke.rs\"\nrequired-features = [\"inner\"]\n",
        )
        .unwrap();
        std::fs::write(already_default.join("src/lib.rs"), "").unwrap();
        std::fs::write(already_default.join("tests/smoke.rs"), "").unwrap();

        let bridge = root.path().join("bridge");
        std::fs::create_dir_all(bridge.join("src")).unwrap();
        std::fs::create_dir_all(bridge.join("tests")).unwrap();
        std::fs::write(
            bridge.join("Cargo.toml"),
            "[package]\nname = \"bridge\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [features]\nframework = []\n\
             [[test]]\nname = \"bridge_test\"\npath = \"tests/bridge_test.rs\"\nrequired-features = [\"framework\"]\n",
        )
        .unwrap();
        std::fs::write(bridge.join("src/lib.rs"), "").unwrap();
        std::fs::write(bridge.join("tests/bridge_test.rs"), "").unwrap();

        let mut config = ProjectConfig::default();
        config.clippy.macos_features = vec!["bridge/framework".to_owned()];
        let mut only_default = TestLaneConfig::default();
        only_default.cargo.packages = vec!["already-default".to_owned()];
        config
            .test
            .lanes
            .insert("only-default".to_owned(), only_default);
        let ctx = Ctx::new(root.path().to_path_buf(), config);

        let linux = build_clippy_plan(&ctx, &ClippyArgs::default(), false).unwrap();
        let linux_argvs: Vec<Vec<String>> =
            linux.required_features_clippy.iter().map(argv).collect();
        assert_eq!(
            linux_argvs,
            vec![
                vec![
                    "clippy",
                    "-p",
                    "bridge",
                    "--features",
                    "framework",
                    "--test",
                    "bridge_test",
                    "--",
                    "-D",
                    "warnings",
                ],
                vec![
                    "clippy",
                    "-p",
                    "gated",
                    "--features",
                    "bench-a,bench-b",
                    "--bench",
                    "perf",
                    "--",
                    "-D",
                    "warnings",
                ],
            ]
        );
        assert_eq!(linux.deferred_wasm_targets, vec!["gated:web_only"]);

        let macos = build_clippy_plan(&ctx, &ClippyArgs::default(), true).unwrap();
        let macos_argvs: Vec<Vec<String>> =
            macos.required_features_clippy.iter().map(argv).collect();
        assert_eq!(
            macos_argvs,
            vec![vec![
                "clippy",
                "-p",
                "gated",
                "--features",
                "bench-a,bench-b",
                "--bench",
                "perf",
                "--",
                "-D",
                "warnings",
            ]]
        );
        assert_eq!(macos.deferred_wasm_targets, vec!["gated:web_only"]);

        let scoped = build_clippy_plan(
            &ctx,
            &ClippyArgs {
                lane: Some("only-default".to_owned()),
                ..ClippyArgs::default()
            },
            false,
        )
        .unwrap();
        assert!(scoped.required_features_clippy.is_empty());
        assert!(scoped.deferred_wasm_targets.is_empty());
    }

    #[test]
    fn required_features_clippy_fails_on_error_and_lint_behind_feature_gate() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"gated\"]\n",
        )
        .unwrap();
        let gated = root.path().join("gated");
        std::fs::create_dir_all(gated.join("src")).unwrap();
        std::fs::create_dir_all(gated.join("benches")).unwrap();
        std::fs::create_dir_all(gated.join("tests")).unwrap();
        std::fs::write(
            gated.join("Cargo.toml"),
            "[package]\nname = \"gated\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [features]\ngated-bench = []\nwasm = []\n\
             [[bench]]\nname = \"perf\"\npath = \"benches/perf.rs\"\nharness = false\nrequired-features = [\"gated-bench\"]\n\
             [[test]]\nname = \"web_only\"\npath = \"tests/web_only.rs\"\nrequired-features = [\"wasm\"]\n",
        )
        .unwrap();
        std::fs::write(
            gated.join("src/lib.rs"),
            "pub struct Bucket { pub left: u8 }\n",
        )
        .unwrap();
        std::fs::write(
            gated.join("tests/web_only.rs"),
            "#![cfg(target_arch = \"wasm32\")]\ncompile_error!(\"wasm only\");\n",
        )
        .unwrap();

        let ctx = Ctx::new(root.path().to_path_buf(), ProjectConfig::default());

        // Compile error behind required-features must fail the gate.
        std::fs::write(
            gated.join("benches/perf.rs"),
            "fn main() { let b = gated::Bucket { left: 1 }; let _ = b.missing; }\n",
        )
        .unwrap();
        assert!(
            run(&ClippyArgs::default(), &ctx).is_err(),
            "compile error behind required-features must fail clippy gate"
        );

        // Clippy lint behind required-features must also fail the gate under -D warnings.
        std::fs::write(
            gated.join("benches/perf.rs"),
            "fn main() { let b = gated::Bucket { left: 1 }; let _ = b.left == b.left; }\n",
        )
        .unwrap();
        assert!(
            run(&ClippyArgs::default(), &ctx).is_err(),
            "clippy lint behind required-features must fail clippy gate"
        );

        // Clean gated target passes while wasm32-only target stays explicitly deferred.
        std::fs::write(
            gated.join("benches/perf.rs"),
            "fn main() { let b = gated::Bucket { left: 1 }; assert_eq!(b.left, 1); }\n",
        )
        .unwrap();
        run(&ClippyArgs::default(), &ctx).expect("clean required-features target must pass");
    }

    #[test]
    fn check_narrows_to_lane_packages_with_macos_features() {
        let ctx = ctx_with_apple_lane();
        assert_eq!(
            argv(&build_check_command(&ctx, None, true).unwrap()),
            ["check", "--workspace"]
        );
        assert_eq!(
            argv(&build_check_command(&ctx, Some("apple"), true).unwrap()),
            [
                "check",
                "-p",
                "kithara-apple",
                "-p",
                "kithara-ffi",
                "--features",
                "kithara-ffi/apple",
            ]
        );
    }

    #[test]
    fn unknown_lane_is_rejected() {
        let ctx = ctx_with_apple_lane();
        let args = ClippyArgs {
            lane: Some("missing".to_owned()),
            ..ClippyArgs::default()
        };
        assert!(build_clippy_plan(&ctx, &args, false).is_err());
        assert!(build_check_command(&ctx, Some("missing"), true).is_err());
    }
}
