pub(crate) fn build_index_from_source(
    src: &str,
) -> std::sync::Arc<kithara_devtools_ratchet::struct_index::WorkspaceStructIndex> {
    const REL: &str = "crates/fixture/src/lib.rs";
    let dir = tempfile::tempdir().expect("temporary workspace");
    let source = dir.path().join(REL);
    std::fs::create_dir_all(source.parent().expect("source directory"))
        .expect("create source directory");
    std::fs::write(&source, src).expect("fixture source");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/fixture\"]\nresolver = \"2\"\n",
    )
    .expect("workspace manifest");
    std::fs::write(
        dir.path().join("crates/fixture/Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )
    .expect("package manifest");
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(dir.path().join("Cargo.toml"))
        .no_deps()
        .exec()
        .expect("fixture metadata");
    let config = kithara_devtools_ratchet::thresholds::Thresholds::default();
    let scan = kithara_devtools_ratchet::scan::Scan::new(dir.path());
    let indexes = kithara_devtools_ratchet::SharedIndexes::default();
    let scope = kithara_devtools_context::common::scope::Scope::default();
    kithara_devtools_ratchet::struct_index::build_index(
        &kithara_devtools_ratchet::CheckContext::new(
            &config,
            &metadata,
            dir.path(),
            &scope,
            &scan,
            &indexes,
        ),
        &[],
    )
    .expect("workspace struct index")
}

#[must_use]
pub(crate) fn workspace() -> (tempfile::TempDir, cargo_metadata::Metadata) {
    let directory = tempfile::tempdir().expect("temporary policy workspace");
    std::fs::write(
        directory.path().join("Cargo.toml"),
        "[workspace]\nmembers=['client','bridge','engine','tool']\nresolver='3'\n",
    )
    .expect("workspace manifest");
    for name in ["client", "bridge", "engine", "tool"] {
        let member = directory.path().join(name);
        std::fs::create_dir_all(member.join("src")).expect("source directory");
        let mut manifest = format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n");
        let source = if name == "client" {
            manifest.push_str("[dependencies]\nrenamed={package='bridge',path='../bridge',optional=true}\n[features]\ndefault=['dep:renamed']\n[build-dependencies]\ntool={path='../tool'}\n[dev-dependencies]\ntool={path='../tool'}\n");
            std::fs::write(
                member.join("build.rs"),
                "fn main() { if cfg!(any()) { return; } println!(\"REVISION_ID\"); }\n",
            )
            .expect("build script");
            "pub fn construct() { Restricted::new(); }\n#[cfg(test)] fn probe() { Restricted::new(); }\n"
        } else {
            if name == "bridge" {
                manifest.push_str("[dependencies]\nengine={path='../engine'}\n");
            }
            "pub fn construct() {}\n"
        };
        std::fs::write(member.join("src/lib.rs"), source).expect("member source");
        std::fs::write(member.join("Cargo.toml"), manifest).expect("member manifest");
    }
    let metadata = cargo_metadata::MetadataCommand::new()
        .current_dir(directory.path())
        .manifest_path(directory.path().join("Cargo.toml"))
        .other_options(vec!["--offline".into()])
        .exec()
        .expect("resolved local metadata");
    (directory, metadata)
}

#[must_use]
pub(crate) fn run_check(
    check: &dyn crate::checks::Check<crate::config::ArchConfig>,
    config: &crate::config::ArchConfig,
    metadata: &cargo_metadata::Metadata,
    scope: kithara_devtools_context::common::scope::Scope,
) -> Vec<kithara_devtools_ratchet::violation::Violation> {
    let root = metadata.workspace_root.as_std_path();
    let scope = scope.with_metadata(metadata);
    let scan = kithara_devtools_ratchet::scan::Scan::new(root);
    let indexes = kithara_devtools_ratchet::SharedIndexes::default();
    check
        .run(&crate::checks::Context::new(
            config, metadata, root, &scope, &scan, &indexes,
        ))
        .expect("configured policy check")
}
