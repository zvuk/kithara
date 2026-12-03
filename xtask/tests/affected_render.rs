#![cfg(unix)]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tempfile::TempDir;

const JUSTFILE: &str = "\
mod test '.config/just/test.just'

_xtask:
    @true

_xtask-unleased:
    @true

_xtask-ready:
    @true

_xtask-bootstrap:
    @true
";

const TEST_JUST: &str = "\
run *args:
    @true

top *args:
    @true
";

const CONFIG_TEMPLATE: &str = r#"
[test]
default_backend = "none"
default_lane = "top"
nextest_config = ".config/nextest.toml"

[test.net_backends.none]

[test.lanes.top]
cargo.packages = ["top"]
cargo.tests = ["case"]

[test.lanes.independent]
cargo.packages = ["independent"]
cargo.tests = ["case"]

[ext.ci]
pins = ".config/ci-pins.toml"

[ext.ci.lanes.top]
cache_group = "host"
label = "Top"
os = ["macos", "linux"]
role = "gate"
timeout_minutes = 10
program = "just"
kinds_github = ["main"]
steps = [{ args = ["test", "run", "--lane=top"], label = "top tests" }]

[ext.ci.lanes.independent]
cache_group = "host"
label = "Independent"
os = ["macos", "linux"]
role = "gate"
timeout_minutes = 10
program = "just"
kinds_github = ["main"]
steps = [{ args = ["test", "run", "--lane=independent"], label = "independent tests" }]
"#;

struct TempRepo {
    _directory: TempDir,
    _cargo_home_dir: TempDir,
    root: PathBuf,
    cargo_home: PathBuf,
}

impl TempRepo {
    fn new(config: &str) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let cargo_home_dir = tempfile::tempdir()?;
        let cargo_home = cargo_home_dir.path().canonicalize()?;
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"independent\", \"top\", \"xtask\"]\n",
        )?;
        let mut lock = String::from("version = 4\n");
        for name in ["independent", "top", "xtask"] {
            let package = root.join(name);
            fs::create_dir_all(package.join("src"))?;
            fs::write(
                package.join("Cargo.toml"),
                format!("[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
            )?;
            lock.push_str(&format!(
                "\n[[package]]\nname = {name:?}\nversion = \"0.1.0\"\n"
            ));
            if name == "xtask" {
                fs::write(package.join("src/main.rs"), "fn main() {}\n")?;
            } else {
                fs::write(package.join("src/lib.rs"), "pub fn example() {}\n")?;
                let tests = package.join("tests");
                fs::create_dir(&tests)?;
                fs::write(tests.join("case.rs"), "#[test]\nfn it_runs() {}\n")?;
            }
        }
        fs::write(root.join("Cargo.lock"), lock)?;
        fs::write(root.join(".gitignore"), "/target\n")?;
        fs::create_dir_all(root.join(".config/just"))?;
        fs::write(
            root.join(".config/ci-pins.toml"),
            include_str!("../../.config/ci-pins.toml"),
        )?;
        fs::write(
            root.join(".config/nextest.toml"),
            "[profile.default]\nretries = 0\n\n[profile.default.junit]\npath = \"junit.xml\"\n",
        )?;
        fs::write(root.join(".config/xtask.toml"), config)?;
        fs::write(root.join("justfile"), JUSTFILE)?;
        fs::write(root.join(".config/just/test.just"), TEST_JUST)?;
        git(&root, &["init", "--quiet"])?;
        git(&root, &["config", "user.name", "Affected Render Test"])?;
        git(
            &root,
            &["config", "user.email", "affected-render@example.com"],
        )?;
        Ok(Self {
            _directory: directory,
            _cargo_home_dir: cargo_home_dir,
            root,
            cargo_home,
        })
    }

    fn commit(&self, message: &str) -> Result<String> {
        git(&self.root, &["add", "."])?;
        git(&self.root, &["commit", "--quiet", "-m", message])?;
        Ok(git(&self.root, &["rev-parse", "HEAD"])?
            .trim_end()
            .to_owned())
    }

    fn run_xtask(&self, args: &[&str]) -> Result<Output> {
        self.run_binary(Path::new(env!("CARGO_BIN_EXE_xtask")), args)
    }

    fn run_binary(&self, binary: &Path, args: &[&str]) -> Result<Output> {
        let mut command = Command::new(binary);
        command
            .current_dir(&self.root)
            .args(args)
            .env("CARGO_HOME", &self.cargo_home)
            .env("CARGO_NET_OFFLINE", "true")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("KITHARA_AFFECTED")
            .env_remove("KITHARA_AFFECTED_BASE")
            .env_remove("KITHARA_PIPELINE_KIND")
            .env_remove("GITLAB_CI")
            .env_remove("GITHUB_ACTIONS");
        let output = command.output().context("execute xtask affected")?;
        ensure!(
            output.status.success(),
            "xtask {args:?} failed ({}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    fn plan(&self, args: &[&str]) -> Result<BTreeMap<String, Value>> {
        self.run_xtask(args)?;
        let raw = fs::read(self.root.join("target/affected-plan.json"))?;
        let plan: Value = serde_json::from_slice(&raw)?;
        let entries = plan["entries"]
            .as_array()
            .context("affected-plan.json must contain entries")?;
        let mut by_id = BTreeMap::new();
        for entry in entries {
            let id = entry["configuration"]
                .as_str()
                .context("entry must name configuration")?
                .to_owned();
            by_id.insert(id, entry.clone());
        }
        Ok(by_id)
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .with_context(|| format!("run git {args:?}"))?;
    ensure!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn render_flag_prints_portable_rendered_commands_for_the_revision() -> Result<()> {
    let repo = TempRepo::new(CONFIG_TEMPLATE)?;
    repo.commit("base")?;
    let output = repo.run_xtask(&["affected", "--render", "--pipeline", "main"])?;
    let rendered: BTreeMap<String, Value> = serde_json::from_slice(&output.stdout)?;
    assert_eq!(rendered.len(), 2, "{rendered:?}");
    assert_eq!(rendered["top/1"]["cwd"], "{root}");
    assert_eq!(rendered["independent/1"]["cwd"], "{root}");
    assert!(
        rendered["top/1"]["args"]
            .as_array()
            .context("args array")?
            .iter()
            .any(|arg| arg == "top"),
        "{:?}",
        rendered["top/1"]
    );
    Ok(())
}

#[test]
fn lane_config_edit_marks_only_that_lane_full_with_base_renderer() -> Result<()> {
    let repo = TempRepo::new(CONFIG_TEMPLATE)?;
    let base = repo.commit("base")?;
    let edited = CONFIG_TEMPLATE.replace(
        "[test.lanes.top]",
        "[test.lanes.top]\ncargo.profile = \"dev\"",
    );
    fs::write(repo.root.join(".config/xtask.toml"), edited)?;
    let _head = repo.commit("edit top lane profile")?;
    let entries = repo.plan(&[
        "affected",
        "--pipeline",
        "local",
        "--base",
        &base,
        "--base-renderer",
        env!("CARGO_BIN_EXE_xtask"),
    ])?;
    assert_eq!(entries["independent/1"]["decision"], "skip");
    assert_eq!(entries["top/1"]["decision"], "full");
    assert_eq!(
        entries["top/1"]["reason"],
        "rendered command changed: .config/xtask.toml"
    );
    Ok(())
}

#[test]
fn just_recipe_edit_marks_only_that_lane_full_with_base_renderer() -> Result<()> {
    let config = CONFIG_TEMPLATE.replace(
        r#"steps = [{ args = ["test", "run", "--lane=top"], label = "top tests" }]"#,
        r#"steps = [{ args = ["test", "top"], label = "top recipe" }]"#,
    );
    let repo = TempRepo::new(&config)?;
    let base = repo.commit("base")?;
    fs::write(
        repo.root.join(".config/just/test.just"),
        TEST_JUST.replace("top *args:\n    @true", "top *args:\n    @false"),
    )?;
    let _head = repo.commit("edit top recipe")?;
    let entries = repo.plan(&[
        "affected",
        "--pipeline",
        "local",
        "--base",
        &base,
        "--base-renderer",
        env!("CARGO_BIN_EXE_xtask"),
    ])?;
    assert_eq!(entries["independent/1"]["decision"], "skip");
    assert_eq!(entries["top/1"]["decision"], "full");
    assert_eq!(
        entries["top/1"]["reason"],
        "rendered command changed: .config/just/test.just"
    );
    Ok(())
}

#[test]
fn separately_built_revision_renderers_detect_a_renderer_change_with_identical_lane_inputs()
-> Result<()> {
    let repo = TempRepo::new(CONFIG_TEMPLATE)?;
    let base_output = repo.run_xtask(&["affected", "--render", "--pipeline", "local"])?;
    let mut base_rendered: BTreeMap<String, Value> = serde_json::from_slice(&base_output.stdout)?;
    base_rendered.get_mut("top/1").context("top/1 entry")?["args"]
        .as_array_mut()
        .context("top args array")?
        .extend([Value::from("--profile"), Value::from("dev")]);
    let base_json = serde_json::to_string(&base_rendered)?;
    let base_main = format!(
        "fn main() {{\n    assert_eq!(\n        std::env::args().skip(1).collect::<Vec<_>>(),\n        [\"affected\", \"--render\", \"--pipeline\", \"local\"]\n    );\n    print!(\"{{}}\", \"{}\");\n}}\n",
        base_json.escape_default()
    );
    fs::write(repo.root.join("xtask/src/main.rs"), &base_main)?;
    let base = repo.commit("base renderer")?;

    let base_binary = repo.root.join("base-xtask");
    let compile = Command::new("rustc")
        .current_dir(&repo.root)
        .args(["xtask/src/main.rs", "-o"])
        .arg(&base_binary)
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .output()
        .context("compile base renderer")?;
    ensure!(
        compile.status.success(),
        "rustc base renderer failed: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    // Keep the compiled artifact outside the tracked git tree so local mode
    // only sees the committed source edit between base and head.
    let external_dir = tempfile::tempdir()?;
    let external_binary = external_dir.path().join("base-xtask");
    fs::rename(&base_binary, &external_binary)?;

    fs::write(repo.root.join("xtask/src/main.rs"), "fn main() {}\n")?;
    let _head = repo.commit("head renderer")?;

    let renderer_arg = external_binary.to_string_lossy().into_owned();
    let entries = repo.plan(&[
        "affected",
        "--pipeline",
        "local",
        "--base",
        &base,
        "--base-renderer",
        &renderer_arg,
    ])?;
    assert_eq!(entries["independent/1"]["decision"], "skip");
    assert_eq!(entries["top/1"]["decision"], "full");
    assert_eq!(
        entries["top/1"]["reason"],
        "rendered command changed: xtask/src/main.rs"
    );

    let fallback = repo.plan(&["affected", "--pipeline", "local", "--base", &base])?;
    for id in ["independent/1", "top/1"] {
        assert_eq!(fallback[id]["decision"], "full");
        assert_eq!(
            fallback[id]["reason"],
            "runner source changed: xtask/src/main.rs"
        );
    }
    Ok(())
}

#[test]
fn self_cached_base_renderer_runs_against_extracted_archive_checkout() -> Result<()> {
    let repo = TempRepo::new(CONFIG_TEMPLATE)?;
    let base = repo.commit("base")?;
    let edited = CONFIG_TEMPLATE.replace(
        "[test.lanes.top]",
        "[test.lanes.top]\ncargo.profile = \"dev\"",
    );
    fs::write(repo.root.join(".config/xtask.toml"), edited)?;
    let _head = repo.commit("edit top lane profile")?;

    let cache_dir = tempfile::tempdir()?;
    let generation_dir = cache_dir.path().join("generation-base");
    fs::create_dir_all(&generation_dir)?;
    let cached_binary = generation_dir.join("xtask");
    fs::copy(env!("CARGO_BIN_EXE_xtask"), &cached_binary)?;
    fs::write(generation_dir.join("manifest.json"), "{}\n")?;
    fs::write(generation_dir.join("lease.lock"), "")?;

    let renderer_arg = cached_binary.to_string_lossy().into_owned();
    let entries = repo.plan(&[
        "affected",
        "--pipeline",
        "local",
        "--base",
        &base,
        "--base-renderer",
        &renderer_arg,
    ])?;
    assert_eq!(entries["independent/1"]["decision"], "skip");
    assert_eq!(entries["top/1"]["decision"], "full");
    assert_eq!(
        entries["top/1"]["reason"],
        "rendered command changed: .config/xtask.toml"
    );
    Ok(())
}

#[test]
fn self_program_entries_normalize_current_exe_and_compare_equal_across_binary_paths() -> Result<()>
{
    let config = format!(
        "{CONFIG_TEMPLATE}\n\
         [test.lanes.top_doc]\n\
         cargo.packages = [\"top\"]\n\
         runner.cargo.doc = true\n\n\
         [ext.ci.lanes.self_doc]\n\
         cache_group = \"host\"\n\
         label = \"Self Doc\"\n\
         os = [\"macos\", \"linux\"]\n\
         role = \"gate\"\n\
         timeout_minutes = 10\n\
         program = \"<xtask>\"\n\
         kinds_github = [\"main\"]\n\
         steps = [{{ args = [\"test\", \"--lane=top_doc\"], label = \"self doc tests\" }}]\n"
    );
    let repo = TempRepo::new(&config)?;
    let base = repo.commit("base")?;

    let alt_dir = tempfile::tempdir()?;
    let alt_binary = alt_dir.path().join("xtask-copy");
    fs::copy(env!("CARGO_BIN_EXE_xtask"), &alt_binary)?;

    let render_args = ["affected", "--render", "--pipeline", "main"];
    let rendered_a: BTreeMap<String, Value> =
        serde_json::from_slice(&repo.run_xtask(&render_args)?.stdout)?;
    let rendered_b: BTreeMap<String, Value> =
        serde_json::from_slice(&repo.run_binary(&alt_binary, &render_args)?.stdout)?;
    assert_eq!(rendered_a["self_doc/1"]["program"], "<xtask>");
    assert_eq!(rendered_b["self_doc/1"]["program"], "<xtask>");
    assert_eq!(rendered_a, rendered_b);

    let edited = config.replace(
        "[test.lanes.top]",
        "[test.lanes.top]\ncargo.profile = \"dev\"",
    );
    fs::write(repo.root.join(".config/xtask.toml"), edited)?;
    let _head = repo.commit("edit top lane profile")?;

    let alt_arg = alt_binary.to_string_lossy().into_owned();
    let entries = repo.plan(&[
        "affected",
        "--pipeline",
        "local",
        "--base",
        &base,
        "--base-renderer",
        &alt_arg,
    ])?;
    assert_eq!(entries["independent/1"]["decision"], "skip");
    assert_eq!(entries["top/1"]["decision"], "full");
    assert_eq!(
        entries["top/1"]["reason"],
        "rendered command changed: .config/xtask.toml"
    );
    assert_eq!(entries["self_doc/1"]["decision"], "full");
    assert_eq!(entries["self_doc/1"]["reason"], "native test entrypoint");
    Ok(())
}
