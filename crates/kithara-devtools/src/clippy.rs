use std::{collections::BTreeSet, path::Path, process::Command};

use anyhow::{Context, Result, bail};
use cargo_metadata::{Metadata, MetadataCommand, Package};
use clap::Args;
use tracing::info;

use crate::{Ctx, plugin::AppleCfgScan, sccache, verdict::ChildFailure};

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
/// same standard.
///
/// Native product features come from the selected project's configuration.
///
/// # Errors
///
/// Returns an error when the lane is unknown, Clippy cannot be started, or the
/// child reports a lint.
pub(crate) fn run(args: &ClippyArgs, ctx: &Ctx, scan_apple: AppleCfgScan) -> Result<()> {
    let mut cmd = build_clippy_command(ctx, args, cfg!(target_os = "macos"), scan_apple)?;
    for name in sccache::clippy_cleared() {
        cmd.env_remove(name);
    }
    let status = cmd.status().context("failed to run `cargo clippy`")?;
    if !status.success() {
        return Err(ChildFailure::inherited("clippy".to_owned(), status.code()));
    }
    Ok(())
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
    scan_apple: AppleCfgScan,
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
    let apple_sources = scan_apple(&roots)?;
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

fn package_has_feature(package: &Package, feature: &str) -> bool {
    let feature = match feature.split_once('/') {
        Some((owner, feature)) if owner == package.name.as_str() => feature,
        Some(_) => return false,
        None => feature,
    };
    package.features.contains_key(feature)
}

fn build_clippy_command(
    ctx: &Ctx,
    args: &ClippyArgs,
    is_macos: bool,
    scan_apple: AppleCfgScan,
) -> Result<Command> {
    let mut packages = args
        .lane
        .as_deref()
        .map(|name| lane_packages(ctx, name))
        .transpose()?;
    let macos_features = &ctx.config.clippy.macos_features;
    let native_packages;
    let mut features = Vec::new();
    if args.apple_cfg || (is_macos && !macos_features.is_empty()) {
        let metadata = MetadataCommand::new()
            .cargo_path(ctx.config.tools.program("cargo"))
            .current_dir(&ctx.root)
            .no_deps()
            .other_options(vec!["--locked".to_owned()])
            .exec()
            .context("resolve workspace packages for Clippy")?;
        if args.apple_cfg {
            let candidates = packages.context("--apple-cfg requires a test lane")?;
            native_packages = apple_packages(&metadata, candidates, macos_features, scan_apple)?;
            info!(packages = ?native_packages, "Apple Clippy packages");
            packages = Some(&native_packages);
        }
        if is_macos {
            let selected: Vec<_> = metadata
                .workspace_packages()
                .into_iter()
                .filter(|package| {
                    packages
                        .is_none_or(|names| names.iter().any(|name| name == package.name.as_str()))
                })
                .collect();
            features.extend(macos_features.iter().map(String::as_str).filter(|feature| {
                selected
                    .iter()
                    .any(|package| package_has_feature(package, feature))
            }));
        }
    }
    features.extend(args.features.iter().map(String::as_str));
    let mut cmd = Command::new(ctx.config.tools.program("cargo"));
    cmd.current_dir(&ctx.root);
    cmd.arg("clippy");
    match packages {
        Some(packages) => {
            for package in packages {
                cmd.args(["-p", package]);
            }
        }
        None => {
            cmd.arg("--workspace");
        }
    }
    cmd.arg("--all-targets");
    if !features.is_empty() {
        cmd.args(["--features", &features.join(",")]);
    }
    cmd.args(["--", "-D", "warnings"]);
    Ok(cmd)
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

    fn fixture_apple_targets(roots: &[&Path]) -> Result<BTreeSet<PathBuf>> {
        let packages: BTreeSet<_> = roots
            .iter()
            .map(|root| {
                root.parent()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(std::ffi::OsStr::to_str)
                    .expect("fixture package")
            })
            .collect();
        anyhow::ensure!(
            packages == BTreeSet::from(["bridge", "native", "portable"]),
            "unexpected resolver roots: {packages:?}"
        );
        Ok(roots
            .iter()
            .filter(|root| root.ends_with("native/src/lib.rs"))
            .map(|root| root.to_path_buf())
            .collect())
    }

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
        let ctx = ctx_with_apple_lane();
        let cmd = build_clippy_command(&ctx, &ClippyArgs::default(), false, fixture_apple_targets)
            .unwrap();
        assert_eq!(
            argv(&cmd),
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings"
            ]
        );
    }

    fn clippy_workspace() -> (tempfile::TempDir, Ctx) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"native\", \"portable\", \"bridge\", \"outside\"]",
        )
        .unwrap();
        for (name, source, feature) in [
            ("native", "pub fn native() {}", "inherited"),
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
        let cmd = build_clippy_command(&ctx, &args, true, fixture_apple_targets).unwrap();
        assert_eq!(
            argv(&cmd),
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

        let cmd = build_clippy_command(&ctx, &ClippyArgs::default(), true, fixture_apple_targets)
            .unwrap();
        assert_eq!(
            argv(&cmd),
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
    }

    #[test]
    fn apple_clippy_uses_cargo_targets_and_keeps_framework_features() {
        let (_root, ctx) = clippy_workspace();
        let args = ClippyArgs {
            lane: Some("apple".to_owned()),
            apple_cfg: true,
            features: vec!["native/inherited".to_owned()],
        };
        let cmd = build_clippy_command(&ctx, &args, true, fixture_apple_targets).unwrap();
        assert_eq!(
            argv(&cmd),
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
        assert!(build_clippy_command(&ctx, &args, false, fixture_apple_targets).is_err());
        assert!(build_check_command(&ctx, Some("missing"), true).is_err());
    }
}
