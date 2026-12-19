use std::{collections::BTreeMap, env, fs, path::Path, process::Command, sync::LazyLock};

use anyhow::{Context, Result, bail};
use cargo_metadata::MetadataCommand;
use kithara_devtools::{
    Ctx,
    common::tools::ToolsConfig,
    util::{check_tool, nightly_toolchain},
};
use regex::Regex;

use super::browser;
use crate::{ci::process::Process, config::KitharaExt, consts};

#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub(crate) enum WebPackage {
    /// The player's web build and its demo page.
    #[default]
    KitharaFfi,
    /// The DJ application.
    KitharaApp,
}

impl WebPackage {
    const APP_BUILD_STD: &'static str = "std,panic_abort";

    const fn name(self) -> &'static str {
        match self {
            Self::KitharaFfi => "kithara-ffi",
            Self::KitharaApp => "kithara-app",
        }
    }

    fn features(self) -> Option<String> {
        match self {
            Self::KitharaFfi => {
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
    /// Build a web package via Trunk.
    Build {
        /// Build profile.
        #[arg(long, default_value_t = crate::BuildProfile::Release)]
        profile: crate::BuildProfile,
        /// The package whose web shell Trunk builds.
        #[arg(long, value_enum, default_value_t)]
        package: WebPackage,
    },
    /// Build the bundle and weigh it against the budget it declares.
    SizeCheck {
        /// Build profile.
        #[arg(long, default_value_t = crate::BuildProfile::Release)]
        profile: crate::BuildProfile,
    },
    /// Render the API documentation of the wasm build into the web docs
    /// archive the release publishes.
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
        WasmCommand::Build { profile, package } => run_build(profile, package, tools, &process),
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

/// The parts of the pinned nightly that rebuild `std` for WASM: the sources,
/// and the standard library of the WASM target.
const NIGHTLY_WASM_PARTS: [&str; 2] = ["rust-src", "rust-std-wasm32-unknown-unknown"];

/// Make the pinned nightly able to rebuild `std` for WASM.
///
/// A CI host gets its toolchains from its default branch, so a review ref that
/// moves the pin cannot wait for `host:provision`. `rustup` auto-installs the
/// new nightly bare, without these parts. `rustup` adds the missing parts
/// here, so a complete nightly costs one read-only query.
pub(super) fn ensure_wasm_toolchain(process: &Process) -> Result<()> {
    let toolchain = nightly_toolchain();
    // `rustup` refuses the query for a nightly it does not have, and that
    // nightly is incomplete too. The installer reports any other failure.
    let complete = process
        .capture(
            "rustup",
            &[
                "component",
                "list",
                "--installed",
                "--toolchain",
                &toolchain,
            ],
            "list installed Rust components",
        )
        .is_ok_and(|installed| {
            NIGHTLY_WASM_PARTS
                .iter()
                .all(|part| installed.lines().any(|line| line.starts_with(*part)))
        });
    if !complete {
        process.run(
            "rustup",
            &[
                "toolchain",
                "install",
                &toolchain,
                "--component",
                "rust-src",
                "--target",
                "wasm32-unknown-unknown",
                "--no-self-update",
            ],
            "install the pinned nightly for WASM",
        )?;
    }
    Ok(())
}

fn run_build(
    profile: crate::BuildProfile,
    package: WebPackage,
    tools: &ToolsConfig,
    process: &Process,
) -> Result<()> {
    let program = tools.program("trunk");
    check_tool(
        program,
        &["--version"],
        tools.install_hint("trunk", "cargo install trunk"),
    )?;
    ensure_wasm_toolchain(process)?;

    let metadata = MetadataCommand::new().exec().context("cargo metadata")?;
    let root = metadata.workspace_root.as_std_path();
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
    if matches!(package, WebPackage::KitharaApp) {
        cmd.env("CARGO_UNSTABLE_BUILD_STD", WebPackage::APP_BUILD_STD);
    }
    cmd.env("RUSTUP_TOOLCHAIN", nightly_toolchain());
    cmd.current_dir(&wasm_dir);

    let status = cmd.status().context("failed to run trunk build")?;
    if !status.success() {
        bail!("trunk build failed");
    }

    println!("==> Done! Output in {}/dist/", wasm_dir.display());
    Ok(())
}

/// Render the rustdoc of `kithara-ffi` as the browser build compiles it, and
/// put it at `archive`. Cargo runs from the package, as Trunk runs it, so the
/// package's own configuration rebuilds the standard library the same way.
fn render_docs(archive: &Path, process: &Process) -> Result<()> {
    ensure_wasm_toolchain(process)?;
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

/// The budget in `.wasm-slim.toml`, which the file itself describes in terms of
/// the `dist` bundle.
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

/// Measure the bundle the browser downloads. `wasm-slim build --check` used to
/// do this, but it drives Cargo with the package's default features, and on
/// wasm this package must drop them — `uniffi` does not build for the target
/// and the crate declares it for every other one. Trunk already carries the
/// right selection in `index.html`, so the check builds what ships and weighs
/// that.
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
    run_build(profile, WebPackage::KitharaFfi, tools, process)?;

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

    /// What `rustup component list --installed` prints for a nightly that
    /// rebuilds `std` for WASM.
    const COMPLETE_NIGHTLY: &str = "rust-src\nrust-std-wasm32-unknown-unknown\n";

    fn nightly_query(reply: &str) -> Recording {
        Recording::default().with_reply(
            &["rustup", "component", "list", "--installed", "--toolchain"],
            reply,
        )
    }

    /// A provisioned host must not reach the installer: the query is read-only,
    /// and the installer needs the network.
    #[test]
    fn a_complete_nightly_costs_one_read_only_query() {
        let process = Process::recording(Path::new("checkout"), nightly_query(COMPLETE_NIGHTLY));

        ensure_wasm_toolchain(&process).unwrap();

        let recording = process.recorded().unwrap();
        let steps = recording.steps();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0].program, "rustup");
        assert_eq!(
            steps[0].args,
            [
                "component",
                "list",
                "--installed",
                "--toolchain",
                nightly_toolchain().as_str(),
            ]
        );
    }

    /// A host meets a new pin with a bare nightly, or with none. The lane
    /// completes the nightly itself: a host is provisioned from the default
    /// branch, so a review ref cannot wait for that.
    #[test]
    fn a_nightly_without_the_wasm_parts_is_completed() {
        for installed in [
            "",
            "rustc-aarch64-apple-darwin\nrust-src\n",
            "rustc-aarch64-apple-darwin\nrust-std-wasm32-unknown-unknown\n",
        ] {
            let process = Process::recording(Path::new("checkout"), nightly_query(installed));

            ensure_wasm_toolchain(&process).unwrap();

            let recording = process.recorded().unwrap();
            let steps = recording.steps();
            assert_eq!(steps.len(), 2, "installed: {installed:?}");
            assert_eq!(steps[0].program, "rustup");
            assert_eq!(steps[1].program, "rustup");
            assert_eq!(
                steps[1].args,
                [
                    "toolchain",
                    "install",
                    nightly_toolchain().as_str(),
                    "--component",
                    "rust-src",
                    "--target",
                    "wasm32-unknown-unknown",
                    "--no-self-update",
                ]
            );
        }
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
