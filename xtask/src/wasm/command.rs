use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::MetadataCommand;
use kithara_devtools::{
    Ctx,
    common::tools::ToolsConfig,
    util::{check_tool, nightly_toolchain},
};
use regex::Regex;

use super::browser;
use crate::{
    ci::{planned_pins, process::Process, required_pin},
    config::KitharaExt,
    consts,
};

#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub(crate) enum WebPackage {
    /// The player's web build and its demo page.
    #[default]
    KitharaFfi,
    /// The DJ application.
    KitharaApp,
    /// The player bindings with declarations for the npm package.
    PlayerSdk,
}

impl WebPackage {
    const APP_BUILD_STD: &'static str = "std,panic_abort";

    const fn name(self) -> &'static str {
        match self {
            Self::KitharaFfi | Self::PlayerSdk => "kithara-ffi",
            Self::KitharaApp => "kithara-app",
        }
    }

    fn toolchain(self, ctx: &Ctx) -> Result<String> {
        if matches!(self, Self::PlayerSdk) {
            let ext = KitharaExt::from_ctx(ctx)?;
            let pins = planned_pins(&ctx.root.join(ext.ci.pins))?;
            return Ok(required_pin(&pins, "nightly_toolchain")?.to_owned());
        }
        Ok(nightly_toolchain())
    }

    fn features(self) -> Option<String> {
        match self {
            Self::KitharaFfi | Self::PlayerSdk => {
                let selected = env::var("KITHARA_FFI_FEATURES").unwrap_or_default();
                Some(if selected.trim().is_empty() {
                    "wasm".to_owned()
                } else {
                    format!("wasm,{}", selected.trim())
                })
            }
            Self::KitharaApp => None,
        }
    }
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum WasmCommand {
    /// Run the browser test suites with their prebuilt native runner.
    Test(browser::TestArgs),
    /// Build a web package with Trunk.
    Build {
        /// Build profile.
        #[arg(long, default_value_t = crate::BuildProfile::Release)]
        profile: crate::BuildProfile,
        /// The package whose web shell Trunk builds.
        #[arg(long, value_enum, default_value_t)]
        package: WebPackage,
    },
    /// Pack the npm SDK and type-check a consumer of the archive.
    Pack {
        /// Directory for the verified tarball.
        #[arg(long)]
        output: PathBuf,
    },
    /// Build the bundle and weigh it against the budget it declares.
    SizeCheck {
        /// Build profile.
        #[arg(long, default_value_t = crate::BuildProfile::Release)]
        profile: crate::BuildProfile,
    },
    /// Render wasm API docs into the release web docs archive.
    Doc,
    /// Trunk post-build hook: patch generated files for COEP compatibility.
    Postbuild {
        /// Trunk staging directory (defaults to `TRUNK_STAGING_DIR` env).
        #[arg(long, env = "TRUNK_STAGING_DIR")]
        staging_dir: String,
        /// The package whose bundle is staged; its name is the bundle's stem.
        #[arg(long, value_enum)]
        package: WebPackage,
    },
}

pub(crate) fn run(cmd: WasmCommand, ctx: &Ctx) -> Result<()> {
    let tools = &ctx.config.tools;
    let process = Process::new(&ctx.root, BTreeMap::new());
    match cmd {
        WasmCommand::Test(args) => browser::execute(&args, ctx, &process),
        WasmCommand::Build { profile, package } => {
            run_build(profile, package, tools, &process, &package.toolchain(ctx)?)
        }
        WasmCommand::Pack { output } => pack(&process, tools.program("npm"), &output),
        WasmCommand::SizeCheck { profile } => run_size_check(profile, tools, &ctx.root, &process),
        WasmCommand::Doc => {
            let ext = KitharaExt::from_ctx(ctx)?;
            render_docs(
                &ctx.root.join(&ext.release.docs_channel("web")?.archive),
                &process,
            )
        }
        WasmCommand::Postbuild {
            staging_dir,
            package,
        } => run_postbuild(&staging_dir, package),
    }
}

fn pack(process: &Process, npm: &str, output: &Path) -> Result<()> {
    let mut install = process.command_in(npm, "web");
    install.args([
        "install",
        "--ignore-scripts",
        "--include=dev",
        "--no-audit",
        "--no-fund",
        "--no-package-lock",
    ]);
    process.run_command(&mut install, "install SDK build tools")?;
    let mut verify = process.command_in(npm, "web");
    verify.args(["test", "--"]).arg(process.root().join(output));
    process.run_command(&mut verify, "pack and verify @kithara/player")
}

fn run_build(
    profile: crate::BuildProfile,
    package: WebPackage,
    tools: &ToolsConfig,
    process: &Process,
    toolchain: &str,
) -> Result<()> {
    let program = tools.program("trunk");
    check_tool(
        program,
        &["--version"],
        tools.install_hint("trunk", "cargo install trunk"),
    )?;
    crate::ci::ensure_nightly(process, toolchain)?;

    let root = process.root();
    let wasm_dir = root.join("crates").join(package.name());

    println!("==> Building {} (wasm32)", package.name());
    let mut cmd = Command::new(program);
    cmd.args(["build", "--config", "Trunk.toml"]);
    if let Some(features) = package.features() {
        cmd.args(["--no-default-features", "--features", &features]);
    }
    if matches!(profile, crate::BuildProfile::Release) {
        cmd.arg("--release");
    }
    let dist = match package {
        WebPackage::PlayerSdk => {
            let dist = root.join("web/dist");
            cmd.arg("--dist")
                .arg(&dist)
                .arg(root.join("web/index.html"));
            dist
        }
        WebPackage::KitharaApp => {
            cmd.env("CARGO_UNSTABLE_BUILD_STD", WebPackage::APP_BUILD_STD);
            wasm_dir.join("dist")
        }
        WebPackage::KitharaFfi => wasm_dir.join("dist"),
    };
    cmd.env("RUSTUP_TOOLCHAIN", toolchain);
    cmd.current_dir(&wasm_dir);

    let status = cmd.status().context("failed to run trunk build")?;
    if !status.success() {
        bail!("trunk build failed");
    }

    if matches!(package, WebPackage::PlayerSdk) {
        for license in ["LICENSE-MIT", "LICENSE-APACHE"] {
            fs::copy(root.join(license), dist.join(license))
                .with_context(|| format!("copying {license} into the npm package"))?;
        }
    }
    tracing::info!(path = %dist.display(), "built web package");
    Ok(())
}

/// Render the rustdoc of `kithara-ffi` as the browser build compiles it, and
/// put it at `archive`. Cargo runs from the package, as Trunk runs it, so the
/// package's own configuration rebuilds the standard library the same way.
fn render_docs(archive: &Path, process: &Process) -> Result<()> {
    crate::ci::ensure_nightly(process, &nightly_toolchain())?;
    let metadata = MetadataCommand::new().exec().context("cargo metadata")?;
    let package = metadata
        .workspace_root
        .as_std_path()
        .join("crates/kithara-ffi");

    println!("==> Rendering the wasm API documentation");
    let status = Command::new("cargo")
        .args([
            "doc",
            "-p",
            "kithara-ffi",
            "--target",
            "wasm32-unknown-unknown",
            "--no-default-features",
            "--features",
            "wasm",
            "--no-deps",
        ])
        .env("RUSTUP_TOOLCHAIN", nightly_toolchain())
        .current_dir(&package)
        .status()
        .context("failed to run cargo doc")?;
    if !status.success() {
        bail!("cargo doc for the wasm build failed");
    }

    let docs = metadata
        .target_directory
        .as_std_path()
        .join("wasm32-unknown-unknown/doc");
    if !docs.join("kithara_ffi/index.html").is_file() {
        bail!(
            "expected documentation was not produced: {}",
            docs.display()
        );
    }
    if archive.exists() {
        fs::remove_dir_all(archive).with_context(|| format!("removing {}", archive.display()))?;
    }
    crate::apple::copy_dir_all(&docs, archive)?;
    println!("==> Documentation: {}", archive.display());
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
struct SizeBudget {
    #[serde(rename = "target-size-kb")]
    target_kb: u64,
    #[serde(rename = "warn-threshold-kb")]
    warn_kb: u64,
    #[serde(rename = "max-size-kb")]
    max_kb: u64,
}

#[derive(Debug, serde::Deserialize)]
struct SlimConfig {
    #[serde(rename = "size-budget")]
    size_budget: SizeBudget,
}

/// Builds and weighs the browser bundle with Trunk instead of `wasm-slim`,
/// because default features pull in `uniffi` which does not build on wasm.
fn run_size_check(
    profile: crate::BuildProfile,
    tools: &ToolsConfig,
    root: &Path,
    process: &Process,
) -> Result<()> {
    let report = root.join("target/wasm-slim-result.json");
    if let Err(error) = fs::remove_file(&report)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).with_context(|| format!("removing previous {}", report.display()));
    }
    run_build(
        profile,
        WebPackage::KitharaFfi,
        tools,
        process,
        &nightly_toolchain(),
    )?;

    let wasm_dir = root.join("crates/kithara-ffi");
    let config_path = wasm_dir.join(".wasm-slim.toml");
    let text = fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config: SlimConfig =
        toml::from_str(&text).with_context(|| format!("parsing {}", config_path.display()))?;

    let dist = wasm_dir.join("dist");
    let bytes = directory_bytes(&dist)?;
    let kilobytes = bytes / 1024;

    if let Some(parent) = report.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let json = format!(
        "{{\"bundle_kb\":{kilobytes},\"target_kb\":{},\"warn_kb\":{},\"max_kb\":{}}}\n",
        config.size_budget.target_kb, config.size_budget.warn_kb, config.size_budget.max_kb
    );
    fs::write(&report, json).with_context(|| format!("writing {}", report.display()))?;

    println!(
        "==> Bundle {kilobytes} KiB (target {}, warn {}, max {})",
        config.size_budget.target_kb, config.size_budget.warn_kb, config.size_budget.max_kb
    );
    if kilobytes > config.size_budget.max_kb {
        bail!(
            "wasm bundle is {kilobytes} KiB, over the {} KiB ceiling",
            config.size_budget.max_kb
        );
    }
    if kilobytes > config.size_budget.warn_kb {
        println!("==> Warning: past the warning threshold");
    }
    Ok(())
}

fn directory_bytes(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(path).with_context(|| format!("reading {}", path.display()))? {
        let entry = entry.with_context(|| format!("reading {}", path.display()))?;
        let kind = entry
            .file_type()
            .context("reading a directory entry type")?;
        total += if kind.is_dir() {
            directory_bytes(&entry.path())?
        } else {
            entry.metadata().context("reading file size")?.len()
        };
    }
    Ok(total)
}

mod wasm_patcher_regex {
    use super::*;

    pub(super) static RE_INTEGRITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#" integrity="[^"]*""#).expect("valid regex"));
    pub(super) static RE_CROSSORIGIN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#" crossorigin="[^"]*""#).expect("valid regex"));
    pub(super) static RE_MODULEPRELOAD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<link rel="modulepreload"[^>]*>"#).expect("valid regex"));
    pub(super) static RE_PRELOAD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<link rel="preload"[^>]*>"#).expect("valid regex"));
}

fn strip_html_attrs(content: &str) -> String {
    let s = wasm_patcher_regex::RE_INTEGRITY.replace_all(content, "");
    let s = wasm_patcher_regex::RE_CROSSORIGIN.replace_all(&s, "");
    let s = wasm_patcher_regex::RE_MODULEPRELOAD.replace_all(&s, "");
    wasm_patcher_regex::RE_PRELOAD
        .replace_all(&s, "")
        .into_owned()
}

fn rewrite_paths(content: &str, stem: &str) -> String {
    content
        .replace(
            &format!("from '/{stem}.js'"),
            &format!("from './{stem}.js'"),
        )
        .replace(
            &format!("module_or_path: '/{stem}_bg.wasm'"),
            &format!("module_or_path: './{stem}_bg.wasm'"),
        )
}

fn apply_text_decoder_polyfill(content: &str) -> String {
    content.replace(
        "let cachedTextDecoder",
        &format!("{}let cachedTextDecoder", consts::TEXT_DECODER_POLYFILL),
    )
}

fn apply_inline_patches(content: &str) -> String {
    content
        .replace(
            "__cleanup_handler(exitStatePtr);",
            "/* cleanup disabled: 8-byte leak per thread */",
        )
        .replace(
            "throw err;",
            "if (typeof close === \"function\") { close(); }",
        )
        .replace(
            "let __wstExitStatePtr = 0;",
            &format!("let __wstExitStatePtr = 0; {}", consts::BOOT_LOCK_FN),
        )
        .replace(
            "shim.initSync({ module, memory, thread_stack_size: 1048576 });",
            "__wstLockedInit(shim, module, memory, meta);",
        )
        .replace(
            "__wst_parent_managed: true",
            "__wst_parent_managed: true, __wst_boot_lock_ptr: (globalThis.__wst_boot_lock_ptr || 0)",
        )
}

fn run_postbuild(staging_dir: &str, package: WebPackage) -> Result<()> {
    let dir = Path::new(staging_dir);
    anyhow::ensure!(dir.is_dir(), "staging dir does not exist: {staging_dir}");

    let stem = package.name();
    let js_name = format!("{stem}.js");

    let index = dir.join("index.html");
    let content = fs::read_to_string(&index).context("read index.html")?;
    let content = strip_html_attrs(&content);
    let content = rewrite_paths(&content, stem);
    fs::write(&index, content).context("write index.html")?;

    let js = dir.join(&js_name);
    anyhow::ensure!(
        js.is_file(),
        "the bundle has no {js_name}; Trunk output a stem other than `{stem}`"
    );
    let content = fs::read_to_string(&js).with_context(|| format!("read {js_name}"))?;
    let content = apply_text_decoder_polyfill(&content);
    let content = content + consts::CHECK_RUNTIME_JS;
    fs::write(&js, content).with_context(|| format!("write {js_name}"))?;
    println!("post-build: {js_name} patched");

    let pattern = format!("{}/snippets/wasm_safe_thread-*/inline0.js", dir.display());
    for entry in glob::glob(&pattern).context("glob inline0.js")? {
        let path = entry.context("glob entry")?;
        let content = fs::read_to_string(&path)?;
        let content = apply_inline_patches(&content);
        fs::write(&path, content)?;
        println!("post-build: patched {}", path.display());
    }

    println!("post-build: done");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::process::Recording;

    #[test]
    fn sdk_build_requires_the_configured_nightly() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = toml::from_str("[ext.ci]\npins = \"pins.toml\"\n")?;
        let ctx = Ctx::new(directory.path().to_path_buf(), config);
        let pins = ctx.root.join("pins.toml");
        fs::write(&pins, "nightly_toolchain = \"nightly-2026-01-02\"\n")?;
        assert_eq!(WebPackage::PlayerSdk.toolchain(&ctx)?, "nightly-2026-01-02");
        fs::write(&pins, "")?;
        assert!(WebPackage::PlayerSdk.toolchain(&ctx).is_err());
        Ok(())
    }

    #[test]
    fn pack_checks_the_consumer_before_exporting_the_archive() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        let process = Process::recording(root, Recording::default());
        pack(&process, "npm", Path::new("artifacts"))?;
        let recording = process.recorded().expect("recorded package commands");
        let steps = recording.steps();
        assert_eq!(steps.len(), 2);
        assert!(
            steps
                .iter()
                .all(|step| step.relative_dir == "web" && step.program == "npm")
        );
        assert_eq!(steps[0].args[0], "install");
        assert!(steps[0].args.iter().any(|arg| arg == "--include=dev"));
        assert!(steps[0].args.iter().any(|arg| arg == "--ignore-scripts"));
        assert_eq!(steps[1].args[..2], ["test", "--"]);
        assert_eq!(Path::new(&steps[1].args[2]), root.join("artifacts"));
        Ok(())
    }

    #[test]
    fn a_failed_size_build_removes_the_previous_measurement() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let report = root.join("target/wasm-slim-result.json");
        fs::create_dir_all(report.parent().unwrap()).unwrap();
        fs::write(&report, "{\"bundle_kb\":4201}").unwrap();
        let tools: ToolsConfig = serde_json::from_value(serde_json::json!({
            "trunk": { "program": root.join("missing-trunk") }
        }))
        .unwrap();

        let process = Process::new(root, BTreeMap::new());
        assert!(run_size_check(crate::BuildProfile::Release, &tools, root, &process).is_err());
        assert!(
            !report.exists(),
            "failed build retained an earlier size verdict"
        );
    }

    #[test]
    fn strip_integrity_and_crossorigin_attrs() {
        let input = r#"<link rel="stylesheet" href="s.css" integrity="sha384-abc" crossorigin="anonymous">"#;
        let result = strip_html_attrs(input);
        assert_eq!(result, r#"<link rel="stylesheet" href="s.css">"#);
    }

    #[test]
    fn strip_modulepreload_and_preload_tags() {
        let input = r#"<link rel="modulepreload" href="foo.js"><p>keep</p><link rel="preload" href="bar.wasm" as="fetch">"#;
        let result = strip_html_attrs(input);
        assert_eq!(result, "<p>keep</p>");
    }

    #[test]
    fn rewrite_absolute_to_relative_paths() {
        let input = "from '/kithara-ffi.js'\nmodule_or_path: '/kithara-ffi_bg.wasm'";
        let result = rewrite_paths(input, WebPackage::KitharaFfi.name());
        assert_eq!(
            result,
            "from './kithara-ffi.js'\nmodule_or_path: './kithara-ffi_bg.wasm'"
        );
    }

    #[test]
    fn rewrite_the_app_bundle_to_relative_paths() {
        let input = "from '/kithara-app.js'\nmodule_or_path: '/kithara-app_bg.wasm'";
        let result = rewrite_paths(input, WebPackage::KitharaApp.name());
        assert_eq!(
            result,
            "from './kithara-app.js'\nmodule_or_path: './kithara-app_bg.wasm'"
        );
    }

    #[test]
    fn rewrite_leaves_another_package_bundle_alone() {
        let input = "from '/kithara-ffi.js'";
        assert_eq!(rewrite_paths(input, WebPackage::KitharaApp.name()), input);
    }

    #[test]
    fn polyfill_text_decoder() {
        let input = "let cachedTextDecoder = new TextDecoder();";
        let result = apply_text_decoder_polyfill(input);
        assert!(result.starts_with("if(typeof TextDecoder===\"undefined\")"));
        assert!(result.contains("let cachedTextDecoder"));
    }

    #[test]
    fn disable_cleanup_handler() {
        let input = "something;\n__cleanup_handler(exitStatePtr);\nmore;";
        let result = apply_inline_patches(input);
        assert!(result.contains("/* cleanup disabled: 8-byte leak per thread */"));
        assert!(!result.contains("__cleanup_handler"));
    }

    #[test]
    fn fix_double_decrement() {
        let input = "catch(err) { postMessage(err); throw err; }";
        let result = apply_inline_patches(input);
        assert!(result.contains("if (typeof close === \"function\") { close(); }"));
        assert!(!result.contains("throw err;"));
    }

    #[test]
    fn inject_boot_lock() {
        let input = "let __wstExitStatePtr = 0;\nself.onmessage = ...";
        let result = apply_inline_patches(input);
        assert!(result.contains("function __wstLockedInit"));
    }

    #[test]
    fn replace_init_sync_with_locked() {
        let input = "shim.initSync({ module, memory, thread_stack_size: 1048576 });";
        let result = apply_inline_patches(input);
        assert!(result.contains("__wstLockedInit(shim, module, memory, meta);"));
    }

    #[test]
    fn pass_boot_lock_ptr_to_workers() {
        let input = "{ __wst_parent_managed: true }";
        let result = apply_inline_patches(input);
        assert!(result.contains("__wst_boot_lock_ptr: (globalThis.__wst_boot_lock_ptr || 0)"));
    }
}
