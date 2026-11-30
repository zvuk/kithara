use std::{collections::BTreeSet, path::PathBuf};

use cargo_metadata::{Metadata, MetadataCommand};
use kithara_devtools_context::common::project::TestCargoOptions;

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

pub(crate) fn this_workspace() -> Metadata {
    MetadataCommand::new()
        .manifest_path(root().join("Cargo.toml"))
        .no_deps()
        .exec()
        .expect("cargo metadata for this workspace")
}

pub(crate) fn selected_by<'a>(
    cargo: &TestCargoOptions,
    metadata: &'a Metadata,
) -> BTreeSet<&'a str> {
    metadata
        .workspace_packages()
        .into_iter()
        .map(|package| package.name.as_str())
        .filter(|name| {
            if cargo.workspace {
                !cargo.exclude.iter().any(|excluded| excluded == name)
            } else {
                cargo.packages.iter().any(|package| package == name)
            }
        })
        .collect()
}
