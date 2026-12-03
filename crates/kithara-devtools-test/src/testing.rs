use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) fn package() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
}

pub(crate) fn root() -> PathBuf {
    package().join("../..")
}

pub(crate) fn active_toolchain(root: &Path) -> String {
    if let Some(toolchain) = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return toolchain;
    }
    let output = Command::new("rustup")
        .env_remove("RUSTUP_TOOLCHAIN")
        .args(["show", "active-toolchain"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

pub(crate) fn child_test_args(module: &str, name: &str) -> Vec<String> {
    let module = module.split_once("::").map_or(module, |(_, module)| module);
    vec![
        format!("{module}::{name}"),
        "--exact".to_owned(),
        "--ignored".to_owned(),
        "--nocapture".to_owned(),
    ]
}

#[test]
fn active_toolchain_ignores_whitespace_only_override() {
    let output = Command::new(std::env::current_exe().expect("current test binary"))
        .args(child_test_args(
            module_path!(),
            "active_toolchain_whitespace_override_falls_back",
        ))
        .env("RUSTUP_TOOLCHAIN", " ")
        .output()
        .expect("run active toolchain resolution with a whitespace override");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "whitespace-only RUSTUP_TOOLCHAIN leaked into rustup: {stdout} {stderr}"
    );
}

#[test]
#[ignore = "executed by the whitespace-override subprocess"]
fn active_toolchain_whitespace_override_falls_back() {
    let toolchain = active_toolchain(&root());
    assert!(
        !toolchain.is_empty() && !toolchain.chars().any(char::is_whitespace),
        "whitespace override must fall back to a resolved toolchain: {toolchain:?}"
    );
}
