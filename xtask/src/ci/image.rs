use std::{collections::BTreeMap, fs, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use tracing::info;

use super::{cache, config::CiPins, kache::BuildSecrets, process::Process};
use crate::consts;

#[derive(Debug, Args)]
pub(crate) struct ImageArgs {
    /// Reviewed build pins tracked in the repository.
    #[arg(long, env = "KITHARA_CI_PINS", default_value = consts::PINS_PATH)]
    pins: PathBuf,
    /// Tag a disposable validation image without replacing the pinned fleet image.
    #[arg(long)]
    tag: Option<String>,
    /// Scoped credentials and endpoint reachable from `BuildKit`.
    #[arg(long, env = "KITHARA_CI_CACHE_ENV_FILE")]
    cache_env_file: Option<PathBuf>,
    #[command(subcommand)]
    command: ImageCommand,
}

#[derive(Clone, Copy, Debug, Subcommand)]
pub(crate) enum ImageCommand {
    /// Build the pinned toolchain image for this machine's architecture.
    Toolchain,
    /// Build the GitHub Actions runner image on top of the toolchain image.
    Runner,
    /// Build the Android emulator image on top of the toolchain image.
    Android,
    /// Build the runner image an Android job starts in.
    AndroidRunner,
}

impl ImageCommand {
    pub(crate) const fn dockerfile(self) -> &'static str {
        match self {
            Self::Toolchain => "docker/ci.Dockerfile",
            // One recipe serves both runners; they differ by the image they
            // are layered on, which is a build argument rather than a file.
            Self::Runner | Self::AndroidRunner => "docker/ci-runner.Dockerfile",
            Self::Android => "docker/ci-android.Dockerfile",
        }
    }

    fn tag(self, pins: &CiPins) -> &str {
        match self {
            Self::Toolchain => &pins.linux_image,
            Self::Runner => &pins.linux_runner_image,
            Self::Android => &pins.linux_android_image,
            Self::AndroidRunner => &pins.linux_android_runner_image,
        }
    }

    pub(crate) fn build_args(self, pins: &CiPins) -> Result<Vec<(&'static str, String)>> {
        match self {
            Self::Toolchain => linux_build_args(pins),
            Self::Runner => Ok(runner_build_args(pins, &pins.linux_image)),
            Self::Android => android_build_args(pins),
            Self::AndroidRunner => Ok(runner_build_args(pins, &pins.linux_android_image)),
        }
    }
}

pub(crate) fn run(args: &ImageArgs) -> Result<()> {
    let pins = CiPins::load(&args.pins)?;
    let root = std::env::current_dir()?;
    let process = Process::new(&root, BTreeMap::new());
    process.require_tools(&["docker"])?;
    // A disposable validation image is not what the fleet runs, so it builds
    // under its own tag and leaves the floating one where it was.
    let Some(disposable) = args.tag.as_deref() else {
        return build_pinned(
            &process,
            args.command,
            &pins,
            args.cache_env_file.as_deref(),
        );
    };
    build(
        &process,
        args.command.dockerfile(),
        disposable,
        &args.command.build_args(&pins)?,
        args.cache_env_file.as_deref(),
    )
}

/// Build one pinned image and move the floating tag the hosts run onto it.
pub(crate) fn build_pinned(
    process: &Process,
    command: ImageCommand,
    pins: &CiPins,
    cache_env_file: Option<&std::path::Path>,
) -> Result<()> {
    let tag = command.tag(pins);
    build(
        process,
        command.dockerfile(),
        tag,
        &command.build_args(pins)?,
        cache_env_file,
    )?;
    let floating = floating_tag(tag)?;
    process.run(
        "docker",
        &["tag", tag, &floating],
        "move the floating CI image tag",
    )?;
    info!(image = tag, floating, "floating CI image tag moved");
    Ok(())
}

/// The tag a host runs, derived from a pin by dropping its generation:
/// `kithara-ci:linux-20260915a` becomes `kithara-ci:linux-latest`.
///
/// Naming a pin breaks runners once the pin advances past the installed image.
/// The floating tag tracks the built image, separating build pins from run
/// tags.
pub(crate) fn floating_tag(pinned: &str) -> Result<String> {
    let (repository, generation) = pinned
        .split_once(':')
        .with_context(|| format!("image pin carries no tag: {pinned}"))?;
    let platform = generation
        .split_once('-')
        .map_or(generation, |(platform, _)| platform);
    Ok(format!("{repository}:{platform}-latest"))
}

/// Build images from their recipe alone; pinned dependencies are downloaded
/// or copied from other build stages, without sending workspace files.
fn build(
    process: &Process,
    dockerfile: &str,
    tag: &str,
    arguments: &[(&'static str, String)],
    cache_env_file: Option<&std::path::Path>,
) -> Result<()> {
    let environment = match cache_env_file {
        Some(path) => cache::client_environment(path)?,
        None => cache::current_client_environment()?,
    };
    let secrets = BuildSecrets::new(&environment)?;
    let recipe = fs::File::open(process.root().join(dockerfile))
        .with_context(|| format!("reading Dockerfile {dockerfile}"))?;
    let mut command = process.command("docker");
    command.args([
        "build",
        "--tag",
        tag,
        "--label",
        consts::DOCKER_PROJECT_LABEL,
    ]);
    secrets.apply(&mut command);
    for (name, value) in arguments {
        command.arg("--build-arg").arg(format!("{name}={value}"));
    }
    command.arg("-").stdin(recipe);
    process.run_command(&mut command, "build pinned CI image")?;
    info!(image = tag, dockerfile, "CI image built");
    Ok(())
}

fn push_pinned_cargo_tool_versions(
    args: &mut Vec<(&'static str, String)>,
    pins: &CiPins,
    tools: &[(&'static str, &str)],
) -> Result<()> {
    for (name, tool) in tools {
        args.push((*name, pins.cargo_tool_version(tool)?.to_owned()));
    }
    Ok(())
}

fn owned_args(pairs: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    pairs
        .iter()
        .map(|&(name, value)| (name, value.to_owned()))
        .collect()
}

/// Build arguments for the toolchain image. Each download that differs by
/// architecture carries a checksum per slice; the Dockerfile picks between them.
pub(crate) fn linux_build_args(pins: &CiPins) -> Result<Vec<(&'static str, String)>> {
    let mut args = owned_args(&[
        ("RUST_VERSION", &pins.stable_toolchain),
        ("KACHE_AMD64_SHA256", &pins.kache_linux_amd64_sha256),
        ("KACHE_ARM64_SHA256", &pins.kache_linux_arm64_sha256),
        ("RUST_BASE_DIGEST", &pins.linux_base_digest),
        ("CACHE_CLIENT_IMAGE", &pins.cache_client_image),
        ("MSRV_TOOLCHAIN", &pins.msrv_toolchain),
        ("NIGHTLY_TOOLCHAIN", &pins.nightly_toolchain),
        ("LOCKBUD_TOOLCHAIN", &pins.lockbud_toolchain),
        ("LOCKBUD_REPO", &pins.lockbud_repo),
        ("LOCKBUD_REV", &pins.lockbud_rev),
        ("MONKEYS_AUDIO_SOURCE_URL", &pins.monkeys_audio_source_url),
        (
            "MONKEYS_AUDIO_SOURCE_SHA256",
            &pins.monkeys_audio_source_sha256,
        ),
        ("CMAKE_VERSION", &pins.cmake_version),
        ("CMAKE_AMD64_SHA256", &pins.cmake_linux_amd64_sha256),
        ("CMAKE_ARM64_SHA256", &pins.cmake_linux_arm64_sha256),
        ("BINARYEN_VERSION", &pins.binaryen_version),
        ("BINARYEN_AMD64_SHA256", &pins.binaryen_linux_amd64_sha256),
        ("BINARYEN_ARM64_SHA256", &pins.binaryen_linux_arm64_sha256),
        ("GECKODRIVER_VERSION", &pins.geckodriver_version),
        (
            "GECKODRIVER_AMD64_SHA256",
            &pins.geckodriver_linux_amd64_sha256,
        ),
        (
            "GECKODRIVER_ARM64_SHA256",
            &pins.geckodriver_linux_arm64_sha256,
        ),
        ("GITLEAKS_VERSION", &pins.gitleaks_version),
        ("GITLEAKS_AMD64_SHA256", &pins.gitleaks_linux_amd64_sha256),
        ("GITLEAKS_ARM64_SHA256", &pins.gitleaks_linux_arm64_sha256),
        ("RTSAN_VERSION", &pins.rtsan_version),
        ("RTSAN_AMD64_SHA256", &pins.rtsan_linux_amd64_sha256),
        ("RTSAN_ARM64_SHA256", &pins.rtsan_linux_arm64_sha256),
        ("LIBDRM_VERSION", &pins.libdrm_version),
        (
            "MESA_VULKAN_DRIVERS_VERSION",
            &pins.mesa_vulkan_drivers_version,
        ),
        ("SKILLEVALUATOR_VERSION", &pins.skillevaluator_version),
        ("SKILLSPECTOR_VERSION", &pins.skillspector_version),
        ("UV_VERSION", &pins.uv_version),
        ("UV_AMD64_SHA256", &pins.uv_linux_amd64_sha256),
        ("UV_ARM64_SHA256", &pins.uv_linux_arm64_sha256),
    ]);
    push_pinned_cargo_tool_versions(
        &mut args,
        pins,
        &[
            ("AST_GREP_VERSION", "ast-grep"),
            ("CARGO_CRAP_VERSION", "cargo-crap"),
            ("CARGO_DENY_VERSION", "cargo-deny"),
            ("CARGO_FUZZ_VERSION", "cargo-fuzz"),
            ("CARGO_GEIGER_VERSION", "cargo-geiger"),
            ("CARGO_HACK_VERSION", "cargo-hack"),
            ("CARGO_HAKARI_VERSION", "cargo-hakari"),
            ("CARGO_LLVM_COV_VERSION", "cargo-llvm-cov"),
            ("CARGO_MACHETE_VERSION", "cargo-machete"),
            ("CARGO_MODULES_VERSION", "cargo-modules"),
            ("CARGO_MUTANTS_VERSION", "cargo-mutants"),
            ("CARGO_NEXTEST_VERSION", "cargo-nextest"),
            ("CARGO_SEMVER_CHECKS_VERSION", "cargo-semver-checks"),
            ("CARGO_SHEAR_VERSION", "cargo-shear"),
            ("CARGO_SORT_VERSION", "cargo-sort"),
            (
                "CARGO_WORKSPACE_UNUSED_PUB_VERSION",
                "cargo-workspace-unused-pub",
            ),
            ("JUST_VERSION", "just"),
            ("KACHE_VERSION", "kache"),
            ("MD_FORMATTER_VERSION", "md-formatter"),
            ("SCCACHE_VERSION", "sccache"),
            ("SIMILARITY_RS_VERSION", "similarity-rs"),
            ("TAPLO_CLI_VERSION", "taplo-cli"),
            ("TIDY_JSON_VERSION", "tidy-json"),
            ("TRUNK_VERSION", "trunk"),
            ("TYPOS_CLI_VERSION", "typos-cli"),
            ("WASM_BINDGEN_CLI_VERSION", "wasm-bindgen-cli"),
            ("WASM_PACK_VERSION", "wasm-pack"),
            ("WASM_SLIM_VERSION", "wasm-slim"),
        ],
    )?;
    Ok(args)
}

pub(crate) fn runner_build_args(pins: &CiPins, base: &str) -> Vec<(&'static str, String)> {
    owned_args(&[
        ("CI_IMAGE", base),
        (
            "ACTIONS_RUNNER_AMD64_URL",
            &pins.actions_runner_linux_amd64_url,
        ),
        (
            "ACTIONS_RUNNER_ARM64_URL",
            &pins.actions_runner_linux_arm64_url,
        ),
        (
            "ACTIONS_RUNNER_AMD64_SHA256",
            &pins.actions_runner_linux_amd64_sha256,
        ),
        (
            "ACTIONS_RUNNER_ARM64_SHA256",
            &pins.actions_runner_linux_arm64_sha256,
        ),
    ])
}

/// Both the image and the Android lane share the Mac runner emulator pin.
/// Using one pin avoids building an emulator nobody launches.
fn android_build_args(pins: &CiPins) -> Result<Vec<(&'static str, String)>> {
    let mut args = owned_args(&[
        ("CI_IMAGE", &pins.linux_image),
        ("ANDROID_AVD", &pins.android_avd),
        (
            "ANDROID_BUILD_TOOLS_VERSION",
            &pins.android_build_tools_version,
        ),
        (
            "ANDROID_CMDLINE_TOOLS_LINUX_SHA256",
            &pins.android_commandline_tools_linux_sha256,
        ),
        (
            "ANDROID_CMDLINE_TOOLS_VERSION",
            &pins.android_commandline_tools_version,
        ),
        ("ANDROID_NDK_VERSION", &pins.android_ndk_version),
        (
            "ANDROID_PLATFORM_VERSION",
            &pins.android_platform_version.to_string(),
        ),
    ]);
    push_pinned_cargo_tool_versions(&mut args, pins, &[("CARGO_NDK_VERSION", "cargo-ndk")])?;
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::floating_tag;

    #[test]
    fn floating_tags_keep_the_repository() {
        assert_eq!(
            floating_tag("registry/example:linux-123").unwrap(),
            "registry/example:linux-latest"
        );
        assert!(floating_tag("untagged").is_err());
    }
}
