use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) use kithara_devtools_context::common::libtest::{args_of, package};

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

#[test]
fn active_toolchain_ignores_whitespace_only_override() {
    let output = Command::new(std::env::current_exe().expect("current test binary"))
        .args(kithara_devtools_context::common::child_test_args(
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
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-test) & test(=testing::active_toolchain_ignores_whitespace_only_override)'"]
fn active_toolchain_whitespace_override_falls_back() {
    let toolchain = active_toolchain(&root());
    assert!(
        !toolchain.is_empty() && !toolchain.chars().any(char::is_whitespace),
        "whitespace override must fall back to a resolved toolchain: {toolchain:?}"
    );
}
