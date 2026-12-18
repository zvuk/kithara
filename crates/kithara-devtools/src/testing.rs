use std::{path::PathBuf, process::Command};

pub(crate) fn package() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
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

pub(crate) fn args_of(command: &Command) -> Vec<String> {
    command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}
