use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, bail};
use kithara_devtools::common::tools::ToolsConfig;
use serde::{Deserialize, Serialize};
use toml::Value;

use crate::digest::is_sha256_hex;

/// Reviewed build contract: everything a CI job installs, pulls, or pins.
/// Machine-specific paths and accounts live in [`super::CiHost`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CiPins {
    pub(crate) actions_runner_linux_amd64_sha256: String,
    pub(crate) actions_runner_linux_amd64_url: String,
    pub(crate) actions_runner_linux_arm64_sha256: String,
    pub(crate) actions_runner_linux_arm64_url: String,
    pub(crate) actions_runner_version: String,
    pub(crate) actions_runner_windows_sha256: String,
    pub(crate) android_avd: String,
    pub(crate) android_build_tools_version: String,
    pub(crate) android_commandline_tools_linux_sha256: String,
    pub(crate) android_commandline_tools_sha256: String,
    pub(crate) android_commandline_tools_version: String,
    pub(crate) android_ndk_version: String,
    pub(crate) android_platform_version: u32,
    pub(crate) binaryen_linux_amd64_sha256: String,
    pub(crate) binaryen_linux_arm64_sha256: String,
    pub(crate) binaryen_version: String,
    pub(crate) brew_casks: Vec<String>,
    /// Two entries name `FFmpeg` because two consumers want different things
    /// from it. The unversioned formula keeps the `ffmpeg` binary on `PATH`
    /// for the reference decoder the fixture tests compare against, and it
    /// may track whatever release Homebrew ships. The versioned one is
    /// keg-only and exists for `ffmpeg-next`, which generates its bindings
    /// against the headers it finds: the root `justfile` asks brew where this
    /// formula sits and puts it first on `PKG_CONFIG_PATH`, so the crate binds
    /// to the ABI it declares rather than to whatever the unversioned formula
    /// became overnight.
    pub(crate) brew_formulae: Vec<String>,
    /// The object store client, copied out of its image into every image that
    /// reaches the compiler cache and its snapshots.
    pub(crate) cache_client_image: String,
    /// The object store each host serves the compiler cache from.
    pub(crate) cache_server_image: String,
    pub(crate) cmake_linux_amd64_sha256: String,
    pub(crate) cmake_linux_arm64_sha256: String,
    pub(crate) cmake_version: String,
    pub(crate) cmake_windows_amd64_sha256: String,
    pub(crate) ffmpeg_windows_sha256: String,
    /// A monthly build from `BtbN/FFmpeg-Builds`, named in full: the tag
    /// carries the build time and the file name the commit it was cut from.
    /// Its major version has to be the one `ffmpeg-next` binds to.
    pub(crate) ffmpeg_windows_url: String,
    pub(crate) geckodriver_linux_amd64_sha256: String,
    pub(crate) geckodriver_linux_arm64_sha256: String,
    pub(crate) geckodriver_version: String,
    pub(crate) git_windows_sha256: String,
    /// Named in full rather than built from a version: the release tag and the
    /// file name spell the same version differently.
    pub(crate) git_windows_url: String,
    pub(crate) gitlab_runner_version: String,
    pub(crate) gitleaks_linux_amd64_sha256: String,
    pub(crate) gitleaks_linux_arm64_sha256: String,
    pub(crate) gitleaks_version: String,
    /// The `CoreSimulator` device type the simulator lane creates its device
    /// from. It must be available in the installed Xcode simulator runtime.
    pub(crate) ios_simulator_device_type: String,
    pub(crate) kache_linux_amd64_sha256: String,
    pub(crate) kache_linux_arm64_sha256: String,
    pub(crate) kache_macos_arm64_sha256: String,
    pub(crate) kache_windows_amd64_sha256: String,
    pub(crate) libdrm_version: String,
    pub(crate) linux_base_digest: String,
    pub(crate) linux_android_image: String,
    pub(crate) linux_android_runner_image: String,
    pub(crate) linux_image: String,
    pub(crate) linux_runner_image: String,
    /// The LLVM whose `libclang` the Windows guest generates bindings with.
    pub(crate) llvm_version: String,
    pub(crate) llvm_windows_amd64_sha256: String,
    /// lockbud is a rustc driver rather than a crates.io package, so it is
    /// pinned by commit and by the nightly it links `rustc_driver` against.
    /// That nightly also has to compile the workspace it reads.
    pub(crate) lockbud_repo: String,
    pub(crate) lockbud_rev: String,
    pub(crate) lockbud_toolchain: String,
    /// Build the guest macOS must report. The CI VM is built locally from the
    /// matching Apple restore image instead of pulled from a registry.
    pub(crate) macos_guest_build: String,
    pub(crate) mesa_vulkan_drivers_version: String,
    pub(crate) monkeys_audio_version: String,
    pub(crate) monkeys_audio_source_sha256: String,
    pub(crate) monkeys_audio_source_url: String,
    pub(crate) msrv_toolchain: String,
    pub(crate) nightly_toolchain: String,
    pub(crate) rtsan_linux_amd64_sha256: String,
    pub(crate) rtsan_linux_arm64_sha256: String,
    /// Release tag of the prebuilt realtime-sanitizer runtimes the stable lane
    /// links. It tracks the LLVM the libraries were cut from, not a toolchain
    /// pinned here.
    pub(crate) rtsan_version: String,
    pub(crate) rustfs_version: String,
    pub(crate) rustfs_macos_arm64_sha256: String,
    pub(crate) rustup_version: String,
    pub(crate) rustup_windows_sha256: String,
    pub(crate) skillevaluator_version: String,
    pub(crate) skillspector_version: String,
    pub(crate) stable_toolchain: String,
    pub(crate) uv_linux_amd64_sha256: String,
    pub(crate) uv_linux_arm64_sha256: String,
    pub(crate) uv_version: String,
    pub(crate) windows_eval_iso_sha256: String,
    pub(crate) windows_eval_iso_url: String,
    pub(crate) xcbeautify_macos_universal_sha256: String,
    pub(crate) xcbeautify_version: String,
    /// Serialised last: TOML requires tables after plain values.
    pub(crate) cargo_tools: BTreeMap<String, String>,
}

impl CiPins {
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading CI pins {}", path.display()))?;
        let pins: Self =
            toml::from_str(&text).with_context(|| format!("parsing CI pins {}", path.display()))?;
        pins.validate()?;
        Ok(pins)
    }

    pub(crate) fn stage(&self, path: &Path) -> Result<super::StagedToml> {
        let text = toml::to_string_pretty(self).context("serializing CI pins")?;
        super::stage_toml(path, "CI pins", &text)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        for (name, value) in [
            (
                "actions_runner_linux_amd64_url",
                self.actions_runner_linux_amd64_url.as_str(),
            ),
            (
                "actions_runner_linux_arm64_url",
                self.actions_runner_linux_arm64_url.as_str(),
            ),
            (
                "actions_runner_version",
                self.actions_runner_version.as_str(),
            ),
            ("android_avd", self.android_avd.as_str()),
            (
                "android_build_tools_version",
                self.android_build_tools_version.as_str(),
            ),
            (
                "android_commandline_tools_version",
                self.android_commandline_tools_version.as_str(),
            ),
            ("android_ndk_version", self.android_ndk_version.as_str()),
            ("binaryen_version", self.binaryen_version.as_str()),
            ("cache_client_image", self.cache_client_image.as_str()),
            ("cache_server_image", self.cache_server_image.as_str()),
            ("cmake_version", self.cmake_version.as_str()),
            ("ffmpeg_windows_url", self.ffmpeg_windows_url.as_str()),
            ("geckodriver_version", self.geckodriver_version.as_str()),
            ("gitlab_runner_version", self.gitlab_runner_version.as_str()),
            ("gitleaks_version", self.gitleaks_version.as_str()),
            (
                "ios_simulator_device_type",
                self.ios_simulator_device_type.as_str(),
            ),
            ("libdrm_version", self.libdrm_version.as_str()),
            ("linux_android_image", self.linux_android_image.as_str()),
            (
                "linux_android_runner_image",
                self.linux_android_runner_image.as_str(),
            ),
            ("linux_image", self.linux_image.as_str()),
            ("linux_runner_image", self.linux_runner_image.as_str()),
            ("llvm_version", self.llvm_version.as_str()),
            ("lockbud_repo", self.lockbud_repo.as_str()),
            ("lockbud_rev", self.lockbud_rev.as_str()),
            ("lockbud_toolchain", self.lockbud_toolchain.as_str()),
            ("macos_guest_build", self.macos_guest_build.as_str()),
            (
                "mesa_vulkan_drivers_version",
                self.mesa_vulkan_drivers_version.as_str(),
            ),
            ("monkeys_audio_version", self.monkeys_audio_version.as_str()),
            (
                "monkeys_audio_source_url",
                self.monkeys_audio_source_url.as_str(),
            ),
            ("msrv_toolchain", self.msrv_toolchain.as_str()),
            ("nightly_toolchain", self.nightly_toolchain.as_str()),
            ("rtsan_version", self.rtsan_version.as_str()),
            ("rustfs_version", self.rustfs_version.as_str()),
            ("rustup_version", self.rustup_version.as_str()),
            (
                "skillevaluator_version",
                self.skillevaluator_version.as_str(),
            ),
            ("skillspector_version", self.skillspector_version.as_str()),
            ("stable_toolchain", self.stable_toolchain.as_str()),
            ("uv_version", self.uv_version.as_str()),
            ("windows_eval_iso_url", self.windows_eval_iso_url.as_str()),
            ("xcbeautify_version", self.xcbeautify_version.as_str()),
        ] {
            if value.trim().is_empty() {
                bail!("CI pin {name} must not be empty");
            }
        }
        if self.android_platform_version == 0 {
            bail!("android_platform_version must be non-zero");
        }
        if self.brew_formulae.is_empty()
            || self.cargo_tools.is_empty()
            || self
                .brew_formulae
                .iter()
                .chain(&self.brew_casks)
                .chain(self.cargo_tools.keys())
                .any(|value| value.trim().is_empty())
            || self
                .cargo_tools
                .values()
                .any(|value| value.trim().is_empty())
        {
            bail!("CI tool package names and versions must not be empty");
        }
        self.validate_hashes()
    }

    fn validate_hashes(&self) -> Result<()> {
        for (name, digest) in [
            (
                "xcbeautify_macos_universal_sha256",
                self.xcbeautify_macos_universal_sha256.as_str(),
            ),
            (
                "binaryen_linux_amd64_sha256",
                self.binaryen_linux_amd64_sha256.as_str(),
            ),
            (
                "binaryen_linux_arm64_sha256",
                self.binaryen_linux_arm64_sha256.as_str(),
            ),
            (
                "kache_linux_amd64_sha256",
                self.kache_linux_amd64_sha256.as_str(),
            ),
            (
                "kache_linux_arm64_sha256",
                self.kache_linux_arm64_sha256.as_str(),
            ),
            (
                "kache_macos_arm64_sha256",
                self.kache_macos_arm64_sha256.as_str(),
            ),
            (
                "kache_windows_amd64_sha256",
                self.kache_windows_amd64_sha256.as_str(),
            ),
            (
                "actions_runner_linux_amd64_sha256",
                self.actions_runner_linux_amd64_sha256.as_str(),
            ),
            (
                "actions_runner_linux_arm64_sha256",
                self.actions_runner_linux_arm64_sha256.as_str(),
            ),
            (
                "actions_runner_windows_sha256",
                self.actions_runner_windows_sha256.as_str(),
            ),
            (
                "android_commandline_tools_linux_sha256",
                self.android_commandline_tools_linux_sha256.as_str(),
            ),
            (
                "android_commandline_tools_sha256",
                self.android_commandline_tools_sha256.as_str(),
            ),
            (
                "cmake_linux_arm64_sha256",
                self.cmake_linux_arm64_sha256.as_str(),
            ),
            (
                "cmake_linux_amd64_sha256",
                self.cmake_linux_amd64_sha256.as_str(),
            ),
            (
                "cmake_windows_amd64_sha256",
                self.cmake_windows_amd64_sha256.as_str(),
            ),
            ("ffmpeg_windows_sha256", self.ffmpeg_windows_sha256.as_str()),
            (
                "geckodriver_linux_amd64_sha256",
                self.geckodriver_linux_amd64_sha256.as_str(),
            ),
            (
                "monkeys_audio_source_sha256",
                self.monkeys_audio_source_sha256.as_str(),
            ),
            ("git_windows_sha256", self.git_windows_sha256.as_str()),
            (
                "geckodriver_linux_arm64_sha256",
                self.geckodriver_linux_arm64_sha256.as_str(),
            ),
            (
                "gitleaks_linux_amd64_sha256",
                self.gitleaks_linux_amd64_sha256.as_str(),
            ),
            (
                "gitleaks_linux_arm64_sha256",
                self.gitleaks_linux_arm64_sha256.as_str(),
            ),
            ("linux_base_digest", self.linux_base_digest.as_str()),
            (
                "llvm_windows_amd64_sha256",
                self.llvm_windows_amd64_sha256.as_str(),
            ),
            (
                "rtsan_linux_amd64_sha256",
                self.rtsan_linux_amd64_sha256.as_str(),
            ),
            (
                "rtsan_linux_arm64_sha256",
                self.rtsan_linux_arm64_sha256.as_str(),
            ),
            (
                "rustfs_macos_arm64_sha256",
                self.rustfs_macos_arm64_sha256.as_str(),
            ),
            ("rustup_windows_sha256", self.rustup_windows_sha256.as_str()),
            ("uv_linux_amd64_sha256", self.uv_linux_amd64_sha256.as_str()),
            ("uv_linux_arm64_sha256", self.uv_linux_arm64_sha256.as_str()),
            (
                "windows_eval_iso_sha256",
                self.windows_eval_iso_sha256.as_str(),
            ),
        ] {
            if !is_sha256_hex(digest) {
                bail!("CI pin {name} must be a SHA-256 digest");
            }
        }
        Ok(())
    }

    pub(crate) fn cargo_tool_version(&self, name: &str) -> Result<&str> {
        self.cargo_tools
            .get(name)
            .map(String::as_str)
            .with_context(|| format!("CI pins have no cargo tool named {name}"))
    }

    /// Every role that claims a version pin has to name one this repository
    /// reviews. Without this the two files drift silently: a role keeps
    /// resolving while its pin no longer exists, and the pin guarantees
    /// nothing.
    pub(crate) fn validate_tool_pins(&self, tools: &ToolsConfig) -> Result<()> {
        for (role, pin) in tools.pinned_roles() {
            if !self.cargo_tools.contains_key(pin) {
                bail!(
                    "tool role {role} pins {pin}, which .config/ci-pins.toml \
                     [cargo_tools] does not declare"
                );
            }
        }
        Ok(())
    }
}

/// The pins of a revision a planner reads without building it.
///
/// The reviewed struct stays the contract of every job that builds: a planner
/// needs the toolchains it plans with and whatever a lane names as
/// `{pin.KEY}`, so a revision that predates a pin this build reviews still
/// plans instead of failing before it reads the first configuration.
pub(crate) fn planned_pins(path: &Path) -> Result<Value> {
    let text =
        fs::read_to_string(path).with_context(|| format!("reading CI pins {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing CI pins {}", path.display()))
}

/// A pin a plan cannot be rendered without.
pub(crate) fn required_pin<'a>(pins: &'a Value, key: &str) -> Result<&'a str> {
    pins.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .with_context(|| format!("{key} is not a pin in .config/ci-pins.toml"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{consts, testing::workspace::root as workspace_root};

    #[test]
    fn pinned_nightly_emits_the_apple_docgen_schema() {
        let pins = CiPins::load(&workspace_root().join(consts::PINS_PATH)).unwrap();
        assert!(pins.nightly_toolchain.starts_with("nightly-"));
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("probe.rs"), "pub fn probe() {}").unwrap();
        let output = std::process::Command::new("rustup")
            .current_dir(dir.path())
            .args([
                "run",
                &pins.nightly_toolchain,
                "rustdoc",
                "-Zunstable-options",
                "--output-format=json",
                "-o",
                ".",
                "probe.rs",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json = fs::read(dir.path().join("probe.json")).unwrap();
        let krate: rustdoc_types::Crate = serde_json::from_slice(&json).unwrap();
        assert_eq!(krate.format_version, rustdoc_types::FORMAT_VERSION);
    }

    #[test]
    fn native_and_container_stores_use_the_same_release() {
        let pins = CiPins::load(&workspace_root().join(consts::PINS_PATH)).unwrap();
        assert!(
            pins.cache_server_image
                .starts_with(&format!("rustfs/rustfs:{}@sha256:", pins.rustfs_version))
        );
    }

    #[test]
    fn digests_are_bounded() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"z".repeat(64)));
    }

    /// The Quality Lab checks the exact version of every tool it runs, and an
    /// unattended profile turns a missing one into a failure rather than a
    /// skip. The lab and the image declare their tools in different files, so
    /// without this the coverage profile reports a tool error on a machine
    /// nobody changed.
    #[test]
    fn the_image_carries_the_tools_the_coverage_profile_demands() {
        let lab: Value = toml::from_str(
            &fs::read_to_string(workspace_root().join(".config/quality-lab.toml")).unwrap(),
        )
        .unwrap();
        let pins = CiPins::load(&workspace_root().join(".config/ci-pins.toml")).unwrap();

        let demanded = lab["profiles"]["coverage"]["tools"].as_array().unwrap();
        assert!(!demanded.is_empty());
        for tool in demanded {
            let tool = tool.as_str().unwrap();
            let expected = lab["tools"][tool]["version"].as_str().unwrap();
            assert_eq!(pins.cargo_tool_version(tool).unwrap(), expected, "{tool}");
        }
    }

    #[test]
    fn a_role_naming_an_unknown_pin_is_refused() {
        let pins = CiPins::load(&workspace_root().join(".config/ci-pins.toml"))
            .expect("the tracked pins load");
        let tools: ToolsConfig = toml::from_str(
            r#"
            [ast-grep]
            pin = "ast-grepp"
            "#,
        )
        .expect("the tools table parses");

        let error = pins
            .validate_tool_pins(&tools)
            .expect_err("a pin that does not exist must fail at load");

        assert!(format!("{error:#}").contains("ast-grepp"));
    }

    #[test]
    fn the_tracked_tools_table_agrees_with_the_tracked_pins() {
        let root = workspace_root();
        let pins = CiPins::load(&root.join(".config/ci-pins.toml")).expect("pins load");
        let project =
            kithara_devtools::common::project::ProjectConfig::load(&root).expect("project loads");

        pins.validate_tool_pins(&project.tools)
            .expect("every configured role names a pin this repository reviews");
    }

    /// `ffmpeg-next` generates its bindings from the `FFmpeg` headers present
    /// on the build host, so the ABI line the workspace binds to is one fact
    /// stated twice: the formula the image installs, and the crate version
    /// itself. A disagreement surfaces deep inside generated code — a missing
    /// `AV_CODEC_ID_V408`, or a match that stopped being exhaustive — naming
    /// neither `FFmpeg` nor the pin. Where that formula sits on disk is the
    /// machine's answer rather than this repository's, so nothing here pins a
    /// path.
    #[test]
    fn the_installed_ffmpeg_line_matches_the_crate_that_binds_to_it() {
        let pins = CiPins::load(&workspace_root().join(consts::PINS_PATH)).unwrap();
        let line = pins
            .brew_formulae
            .iter()
            .find_map(|formula| formula.strip_prefix("ffmpeg@"))
            .expect("the pins install a versioned ffmpeg formula");

        let manifest: Value =
            toml::from_str(&fs::read_to_string(workspace_root().join("Cargo.toml")).unwrap())
                .unwrap();
        let declared = manifest["workspace"]["dependencies"]["ffmpeg-next"]
            .as_str()
            .unwrap();
        assert_eq!(
            declared.split('.').next().unwrap(),
            line,
            "ffmpeg-next {declared} binds to headers ffmpeg@{line} does not carry"
        );
    }

    /// The Windows guest has no package manager to ask, so its `FFmpeg` is a
    /// pinned build, and the line it carries is the fact above stated a third
    /// time. It is compared with the versioned formula, which the test above
    /// holds to the crate. The build is a shared one because the crate links
    /// `FFmpeg` as DLLs there.
    #[test]
    fn the_windows_ffmpeg_build_carries_the_line_the_formula_pins() {
        let pins = CiPins::load(&workspace_root().join(consts::PINS_PATH)).unwrap();
        let line = pins
            .brew_formulae
            .iter()
            .find_map(|formula| formula.strip_prefix("ffmpeg@"))
            .expect("the pins install a versioned ffmpeg formula");

        let build = pins.ffmpeg_windows_url.rsplit('/').next().unwrap();
        assert!(
            build.contains(&format!("-shared-{line}.")),
            "{build} is not a shared build of the {line}.x line"
        );
    }

    /// A package manager's prefix is machine state: Homebrew answers
    /// `/opt/homebrew` on Apple silicon, `/usr/local` on Intel and
    /// `/home/linuxbrew/.linuxbrew` on Linux, and an install built by hand
    /// answers none of them. Whoever needs an installed tool therefore asks
    /// where it lives and never writes the answer down, because a written one
    /// only holds on the machine it was copied from. The build configuration
    /// asks the package manager; the executor asks `CiHost::brew_root`, the
    /// field the machine's own profile fills in.
    #[test]
    fn nothing_writes_down_a_package_managers_prefix() {
        const DECLARED: [&str; 5] = [
            "/opt/homebrew",
            "/usr/local/opt",
            "/usr/local/Cellar",
            "linuxbrew",
            "/opt/local/bin",
        ];

        let root = workspace_root();
        let mut sources = vec![root.join(".cargo/config.toml"), root.join("justfile")];
        for entry in fs::read_dir(root.join(".config/just")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|kind| kind == "just") {
                sources.push(path);
            }
        }
        sources.extend(executor_sources(&root.join("xtask/src")));

        for source in sources {
            let text = fs::read_to_string(&source).unwrap();
            for prefix in DECLARED {
                assert!(
                    !production_text(&source, &text).contains(prefix),
                    "{} writes down {prefix}, which is only one machine's answer",
                    source.display()
                );
            }
        }
    }

    /// `just` evaluates every assignment before it knows which recipe was
    /// asked for, so a backtick assignment is on the clock of every
    /// invocation, the nested ones a test drives included. It may therefore
    /// read what is already on the machine, but never spawn a program that
    /// machine might answer slowly or not have at all: `brew --prefix` cost
    /// the public-runner test its whole timeout budget.
    #[test]
    fn no_assignment_in_the_command_surface_spawns_a_program() {
        const READS_THE_MACHINE: [&str; 7] =
            ["[", "command", "grep", "printf", "sed", "test", "true"];

        let justfile = fs::read_to_string(workspace_root().join("justfile")).unwrap();
        for command in assigned_commands(&justfile) {
            assert!(
                READS_THE_MACHINE.contains(&command.as_str()),
                "an assignment spawns `{command}`, which every invocation then waits for"
            );
        }
    }

    /// The leading word of every command a backtick assignment runs. Words
    /// carrying an `=` are the assignment's own locals, not programs.
    fn assigned_commands(justfile: &str) -> Vec<String> {
        let mut scripts = Vec::new();
        let mut lines = justfile.lines();
        while let Some(line) = lines.next() {
            let Some((_, value)) = line.split_once(":=") else {
                continue;
            };
            if let Some(opened) = value.trim().strip_prefix("```") {
                scripts.push(opened.to_owned());
                scripts.extend(
                    lines
                        .by_ref()
                        .take_while(|line| !line.contains("```"))
                        .map(str::to_owned),
                );
            } else if let Some(opened) = value.trim().strip_prefix('`') {
                scripts.push(opened.trim_end_matches('`').to_owned());
            }
        }

        scripts
            .iter()
            .map(|script| {
                script
                    .replace("&&", "\n")
                    .replace("||", "\n")
                    .replace("$(", "\n")
                    .replace(['|', '(', ')'], "\n")
            })
            .flat_map(|script| {
                script
                    .lines()
                    .filter_map(|command| command.split_whitespace().next())
                    .filter(|word| !word.contains('='))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Every `.rs` under the executor.
    fn executor_sources(directory: &Path) -> Vec<PathBuf> {
        let mut sources = Vec::new();
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources.extend(executor_sources(&path));
            } else if path.extension().is_some_and(|kind| kind == "rs") {
                sources.push(path);
            }
        }
        sources
    }

    /// A test states the answer one machine gave, which is its job: the mac
    /// fixture says `/opt/homebrew` and the launch agents built from it are
    /// asserted against that. So the claim is about production text, and a
    /// module's tests are its tail, from `#[cfg(test)] mod tests` to the end
    /// of the file. A test module living in a file of its own is `tests.rs`.
    fn production_text(source: &Path, text: &str) -> String {
        if source.file_stem().is_some_and(|stem| stem == "tests") {
            return String::new();
        }
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines.iter().enumerate().find_map(|(index, line)| {
            let opens_tests = lines
                .get(index + 1..)
                .unwrap_or_default()
                .iter()
                .find(|next| !next.starts_with("#["))
                .is_some_and(|next| next.starts_with("mod tests"));
            (*line == "#[cfg(test)]" && opens_tests).then_some(index)
        });
        lines[..tail.unwrap_or(lines.len())].join("\n")
    }

    #[cfg(unix)]
    #[test]
    fn writing_pins_replaces_atomically_preserving_open_readers() {
        use std::{io::Read as _, os::unix::fs::PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("pins.toml");
        let mut initial = crate::ci::config::fixture().pins;
        initial.stable_toolchain = "1.89.0".into();
        initial.stage(&target).unwrap().persist().unwrap();

        let mut reader = fs::File::open(&target).unwrap();
        let mut updated = initial.clone();
        updated.stable_toolchain = "1.99.0".into();
        updated.stage(&target).unwrap().persist().unwrap();

        let mut old_text = String::new();
        reader.read_to_string(&mut old_text).unwrap();
        let old_pins: CiPins = toml::from_str(&old_text).unwrap();
        assert_eq!(
            old_pins.stable_toolchain, "1.89.0",
            "atomic rename must leave an already-open reader on the previous complete inode"
        );
        let new_pins = CiPins::load(&target).unwrap();
        assert_eq!(new_pins.stable_toolchain, "1.99.0");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::read_dir(directory.path()).unwrap().count(),
            1,
            "atomic write must not leave staged temp files beside pins.toml"
        );
    }
}
