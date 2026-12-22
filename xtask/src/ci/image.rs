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
    use std::collections::BTreeSet;

    use super::*;
    use crate::{
        ci::{config::fixture, process::Recording},
        testing::workspace::root as workspace_root,
    };

    fn declared_arguments(dockerfile: &str) -> BTreeSet<String> {
        let text = fs::read_to_string(workspace_root().join(dockerfile)).unwrap();
        text.lines()
            .filter_map(|line| line.strip_prefix("ARG "))
            .map(|argument| {
                assert!(
                    !argument.contains('='),
                    "Docker build argument must not own a default: {argument}"
                );
                argument.to_owned()
            })
            .collect()
    }

    fn configured_arguments(arguments: Vec<(&'static str, String)>) -> BTreeSet<String> {
        arguments
            .into_iter()
            .map(|(name, _)| name.to_owned())
            .collect()
    }

    /// Every pinned image resolves to one floating tag per repository. Rebuilds
    /// replace the generation, so run tags must omit it.
    #[test]
    fn a_pin_floats_onto_its_repository_without_the_generation() {
        let pins = &fixture().pins;
        assert_eq!(
            floating_tag(&pins.linux_image).unwrap(),
            "kithara-ci:linux-latest"
        );
        assert_eq!(
            floating_tag(&pins.linux_android_runner_image).unwrap(),
            "kithara-ci-android-runner:linux-latest"
        );
        assert!(floating_tag("kithara-ci").is_err());
    }

    /// Skill validators are baked when the toolchain image builds, and the
    /// runner and Android images layer on that same generation. One suffix
    /// keeps a validator pin from leaving part of the fleet on the previous
    /// image.
    #[test]
    fn linux_fleet_pins_share_one_generation() {
        fn generation(tag: &str) -> &str {
            tag.rsplit_once(':').unwrap().1
        }
        let pins = &fixture().pins;
        let toolchain = generation(&pins.linux_image);
        for tag in [
            pins.linux_runner_image.as_str(),
            pins.linux_android_image.as_str(),
            pins.linux_android_runner_image.as_str(),
        ] {
            assert_eq!(generation(tag), toolchain, "{tag}");
        }
        assert!(toolchain.starts_with("linux-"), "{toolchain}");
        assert!(!toolchain.ends_with("latest"), "{toolchain}");
    }

    #[test]
    fn dockerfile_versions_are_owned_by_typed_config() {
        let pins = &fixture().pins;
        for image in [
            ImageCommand::Toolchain,
            ImageCommand::Runner,
            ImageCommand::Android,
            ImageCommand::AndroidRunner,
        ] {
            let dockerfile = image.dockerfile();
            let configured = configured_arguments(image.build_args(pins).unwrap());
            assert_eq!(declared_arguments(dockerfile), configured, "{dockerfile}");
        }
    }

    /// Fleet cache pins must not invalidate compiled tools or their bootstrap cache.
    #[test]
    fn kache_releases_reuse_the_compiled_tool_layers() {
        let recipe = fs::read_to_string(workspace_root().join("docker/ci.Dockerfile")).unwrap();
        let (compiled, runtime) = recipe.split_once("\nFROM ci-base\n").unwrap();
        for argument in ["KACHE_VERSION", "KACHE_AMD64_SHA256", "KACHE_ARM64_SHA256"] {
            assert!(
                !compiled.contains(argument),
                "{argument} invalidates tool builds"
            );
            assert!(runtime.contains(&format!("ARG {argument}\n")));
        }
        assert!(!compiled.contains("kache --version"));
        assert!(compiled.contains("export RUSTC_WRAPPER=sccache"));
        assert!(compiled.contains("trap 'sccache --stop-server >&2' EXIT"));
        let bootstrap = compiled.find("${SCCACHE_VERSION}\" sccache").unwrap();
        for tool in [
            "AST_GREP_VERSION",
            "TRUNK_VERSION",
            "TYPOS_CLI_VERSION",
            "WASM_BINDGEN_CLI_VERSION",
            "WASM_PACK_VERSION",
            "WASM_SLIM_VERSION",
            "LOCKBUD_REV",
        ] {
            assert!(bootstrap < compiled.rfind(&format!("${{{tool}}}")).unwrap());
        }
        let tools = runtime.find("COPY --from=tool-builder").unwrap();
        let pin = runtime.find("ARG KACHE_VERSION\n").unwrap();
        let download = runtime
            .find("curl -fsSL \"https://github.com/kunobi-ninja/kache/")
            .unwrap();
        let checksum = runtime
            .find("echo \"$sha  /tmp/kache.tar.gz\" | sha256sum -c -")
            .unwrap();
        let extract = runtime.find("tar -xzf /tmp/kache.tar.gz").unwrap();
        let version = runtime.find("kache --version").unwrap();
        assert!(
            tools < pin
                && pin < download
                && download < checksum
                && checksum < extract
                && extract < version
        );
        assert!(runtime.find("cmake --build").unwrap() < pin);
    }

    #[test]
    fn the_toolchain_image_installs_every_required_nightly_part() {
        let recipe = fs::read_to_string(workspace_root().join("docker/ci.Dockerfile"))
            .expect("the toolchain image recipe is readable");
        let (_, nightly) = recipe
            .split_once("rustup toolchain install \"${NIGHTLY_TOOLCHAIN}\"")
            .expect("the image installs the pinned nightly toolchain");
        let arguments: Vec<_> = nightly
            .split("&&")
            .next()
            .expect("the nightly installation has arguments")
            .split_whitespace()
            .collect();
        for part in consts::NIGHTLY_PARTS {
            if let Some(target) = part.strip_prefix("rust-std-") {
                assert!(
                    recipe.contains(&format!(
                        "rustup target add {target} --toolchain \"${{NIGHTLY_TOOLCHAIN}}\""
                    )),
                    "the image must install nightly target {target}"
                );
            } else {
                assert!(
                    arguments
                        .windows(2)
                        .any(|pair| pair == ["--component", part]),
                    "the image must install nightly component {part}"
                );
            }
        }
    }

    #[test]
    fn the_toolchain_image_preinstalls_the_pinned_wasm_optimizer() {
        let pins = &fixture().pins;
        let arguments: BTreeMap<_, _> = linux_build_args(pins).unwrap().into_iter().collect();
        for (name, expected) in [
            ("BINARYEN_VERSION", &pins.binaryen_version),
            ("BINARYEN_AMD64_SHA256", &pins.binaryen_linux_amd64_sha256),
            ("BINARYEN_ARM64_SHA256", &pins.binaryen_linux_arm64_sha256),
        ] {
            assert_eq!(arguments.get(name), Some(expected));
        }
        let recipe = fs::read_to_string(workspace_root().join("docker/ci.Dockerfile")).unwrap();
        assert!(recipe.contains("/usr/local/bin/wasm-opt"));
        assert!(recipe.contains("binaryen-version_${BINARYEN_VERSION}"));
    }

    #[test]
    fn the_toolchain_image_preinstalls_the_pinned_skill_validators() {
        let pins = &fixture().pins;
        let arguments: BTreeMap<_, _> = linux_build_args(pins).unwrap().into_iter().collect();
        for (name, expected) in [
            ("SKILLEVALUATOR_VERSION", &pins.skillevaluator_version),
            ("SKILLSPECTOR_VERSION", &pins.skillspector_version),
            ("UV_VERSION", &pins.uv_version),
            ("UV_AMD64_SHA256", &pins.uv_linux_amd64_sha256),
            ("UV_ARM64_SHA256", &pins.uv_linux_arm64_sha256),
        ] {
            assert_eq!(arguments.get(name), Some(expected));
        }
        let recipe = fs::read_to_string(workspace_root().join("docker/ci.Dockerfile")).unwrap();
        assert!(recipe.contains("skillevaluator==${SKILLEVALUATOR_VERSION}"));
        assert!(recipe.contains("skillspector==${SKILLSPECTOR_VERSION}"));
        assert!(recipe.contains("/usr/local/bin/skillevaluator --version"));
        assert!(recipe.contains("/usr/local/bin/skillspector --version"));
    }

    #[test]
    fn the_toolchain_image_installs_backports_mesa_vulkan_drivers() {
        let pins = &fixture().pins;
        let arguments: BTreeMap<_, _> = linux_build_args(pins).unwrap().into_iter().collect();
        for (name, expected) in [
            ("LIBDRM_VERSION", &pins.libdrm_version),
            (
                "MESA_VULKAN_DRIVERS_VERSION",
                &pins.mesa_vulkan_drivers_version,
            ),
        ] {
            assert_eq!(arguments.get(name), Some(expected));
        }
        let recipe = fs::read_to_string(workspace_root().join("docker/ci.Dockerfile")).unwrap();
        for required in [
            "/etc/apt/sources.list.d/bookworm-backports.sources",
            "\"mesa-vulkan-drivers=${MESA_VULKAN_DRIVERS_VERSION}\"",
            "\"libdrm2=${LIBDRM_VERSION}\"",
            "\"libdrm-amdgpu1=${LIBDRM_VERSION}\"",
            "\"libdrm-common=${LIBDRM_VERSION}\"",
            "\"$(dpkg-query -W -f='${Version}' mesa-vulkan-drivers)\" eq \"${MESA_VULKAN_DRIVERS_VERSION}\"",
            "\"$(dpkg-query -W -f='${Version}' libdrm2)\" eq \"${LIBDRM_VERSION}\"",
            "\"$(dpkg-query -W -f='${Version}' libdrm-amdgpu1)\" eq \"${LIBDRM_VERSION}\"",
            "\"$(dpkg-query -W -f='${Version}' libdrm-common)\" eq \"${LIBDRM_VERSION}\"",
        ] {
            assert!(
                recipe.contains(required),
                "docker/ci.Dockerfile missing backports Mesa requirement `{required}`"
            );
        }
    }

    // The Android lane boots the AVD its pin names on every host, so the Linux
    // image has to create that AVD rather than the workspace's demo default.
    #[test]
    fn android_image_creates_the_avd_the_lane_boots() {
        let pins = &fixture().pins;
        let arguments = ImageCommand::Android.build_args(pins).unwrap();
        let avd = arguments
            .iter()
            .find(|(name, _)| *name == "ANDROID_AVD")
            .map(|(_, value)| value.as_str());
        assert_eq!(avd, Some(pins.android_avd.as_str()));
    }

    #[test]
    fn pinned_runner_builds_attach_the_project_ownership_label() {
        let directory = tempfile::tempdir().unwrap();
        let env_file = directory.path().join("cache.env");
        fs::write(
            &env_file,
            "SCCACHE_BUCKET=kithara-review\nSCCACHE_ENDPOINT=http://kithara-ci-cache:9000\n\
             AWS_ACCESS_KEY_ID=key\nAWS_SECRET_ACCESS_KEY=secret\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&env_file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let pins = &fixture().pins;
        let process = Process::recording(&workspace_root(), Recording::default());
        for command in [
            ImageCommand::Toolchain,
            ImageCommand::Runner,
            ImageCommand::Android,
            ImageCommand::AndroidRunner,
        ] {
            build_pinned(&process, command, pins, Some(&env_file)).unwrap();
        }

        let recorded = process.recorded().unwrap();
        let steps = recorded.steps();
        assert_eq!(steps.len(), 8);
        for (index, command) in [
            ImageCommand::Toolchain,
            ImageCommand::Runner,
            ImageCommand::Android,
            ImageCommand::AndroidRunner,
        ]
        .into_iter()
        .enumerate()
        {
            let build = &steps[index * 2];
            let tag = &steps[index * 2 + 1];
            assert_eq!(build.program, "docker");
            assert_eq!(build.args.first().map(String::as_str), Some("build"));
            assert!(
                build
                    .args
                    .windows(2)
                    .any(|pair| pair[0] == "--label" && pair[1] == consts::DOCKER_PROJECT_LABEL)
            );
            let pin = command.tag(pins);
            assert_eq!(tag.program, "docker");
            assert_eq!(tag.args, ["tag", pin, &floating_tag(pin).unwrap()]);
        }
    }
}
