use std::path::PathBuf;

pub(crate) fn package() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
}

pub(crate) fn root() -> PathBuf {
    package().join("../..")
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
