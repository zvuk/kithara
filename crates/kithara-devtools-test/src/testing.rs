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
