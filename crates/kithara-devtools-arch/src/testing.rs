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
