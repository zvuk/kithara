use std::{collections::BTreeMap, fs, path::Path};

use cargo_metadata::MetadataCommand;
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{SharedIndexes, scan::Scan, violation::Violation};

use super::*;
use crate::config::ArchConfig;

fn parse_exports(source: &str) -> BTreeMap<String, String> {
    let file = syn::parse_file(source).expect("facade fixture parses");
    let mut exports = BTreeMap::new();
    collect_items(
        &file.items,
        Path::new("."),
        Path::new("lib.rs"),
        "",
        &mut exports,
    )
    .expect("collect facade exports");
    exports
}

fn hits(source: &str, exports: &BTreeMap<String, String>) -> Vec<(usize, String, String)> {
    let file = syn::parse_file(source).expect("test fixture parses");
    bypass_hits(&file, exports)
        .into_iter()
        .map(|hit| (hit.line, hit.crate_ident, hit.facade_path))
        .collect()
}

fn render_exports() -> BTreeMap<String, String> {
    parse_exports(
        "\
#[cfg(feature = \"render\")]
pub mod render {
    pub use kithara_render::*;
}
pub mod stream {
    pub use kithara_stream::*;
}
pub mod usdt {
    pub use kithara_test_utils::probe::operation_id;
}
",
    )
}

#[test]
fn maps_glob_reexports_and_ignores_item_only_facade_uses() {
    let exports = render_exports();
    assert_eq!(
        exports.get("kithara_render").map(String::as_str),
        Some("render")
    );
    assert_eq!(
        exports.get("kithara_stream").map(String::as_str),
        Some("stream")
    );
    assert!(!exports.contains_key("kithara_test_utils"));
}

#[test]
fn flags_direct_grouped_and_path_imports_of_exported_crates() {
    let source = "\
use kithara_render::TrackConfig;
use kithara_render::{Dispatched, LaneStart};
use {kithara_stream::MediaInfo, kithara_render as render};
fn load() { let _ = kithara_stream::MediaInfo::default(); }
";
    assert_eq!(
        hits(source, &render_exports()),
        [
            (1, "kithara_render".into(), "kithara::render".into()),
            (2, "kithara_render".into(), "kithara::render".into()),
            (3, "kithara_stream".into(), "kithara::stream".into()),
            (3, "kithara_render".into(), "kithara::render".into()),
            (4, "kithara_stream".into(), "kithara::stream".into()),
        ]
    );
}

#[test]
fn leaves_facade_paths_and_unexported_crates_alone() {
    let source = "\
use kithara::render::TrackConfig;
use kithara_test_utils::bufpool::TestPools;
use kithara_devtools_arch::ArchArgs;
";
    assert!(hits(source, &render_exports()).is_empty());
}

#[test]
fn flags_exported_crate_paths_in_nested_macro_arguments() {
    let source = "\
fn load() {
    assert_eq!(kithara_stream::MediaInfo::default(), value);
    assert!(matches!(value, kithara_render::LaneStart { .. }));
    check!([::kithara_stream::MediaInfo], { kithara_render::load!() });
    check!(::kithara_stream::MediaInfo, ::kithara_stream::MediaInfo);
}
";
    assert_eq!(
        hits(source, &render_exports()),
        [
            (2, "kithara_stream".into(), "kithara::stream".into()),
            (3, "kithara_render".into(), "kithara::render".into()),
            (4, "kithara_stream".into(), "kithara::stream".into()),
            (4, "kithara_render".into(), "kithara::render".into()),
            (5, "kithara_stream".into(), "kithara::stream".into()),
        ]
    );
}

#[test]
fn ignores_macro_literals_and_paths_under_other_roots() {
    let source = r#"
fn load() {
    check!("kithara_stream::MediaInfo", 'k', b"kithara_render::load");
    check!(kithara::stream::MediaInfo, ::kithara::render::LaneStart);
    check!(crate::kithara_stream::MediaInfo, other::kithara_render::LaneStart);
    check!(other::<T>::kithara_stream::MediaInfo);
    check!(kithara_test_utils::bufpool::TestPools);
}
macro_rules! path { ($kithara_stream:ident) => { $kithara_stream::MediaInfo }; }
"#;
    assert!(hits(source, &render_exports()).is_empty());
}

fn write_pkg(root: &Path, rel: &str, name: &str, source_rel: &str, source: &str) {
    let dir = root.join(rel);
    fs::create_dir_all(dir.join(Path::new(source_rel).parent().unwrap_or(Path::new("."))))
        .expect("package directory");
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = {name:?}\nversion = \"0.0.0\"\nedition = \"2024\"\n"),
    )
    .expect("package manifest");
    fs::write(dir.join(source_rel), source).expect("package source");
}

fn run_fixture(root: &Path) -> Vec<Violation> {
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .other_options(vec!["--offline".into()])
        .exec()
        .expect("fixture metadata");
    let config = ArchConfig::default();
    let scope = Scope::default();
    let scan = Scan::new(root);
    let indexes = SharedIndexes::default();
    FacadeBypass
        .run(&Context::new(
            &config, &metadata, root, &scope, &scan, &indexes,
        ))
        .expect("facade_bypass")
}

#[test]
fn run_flags_product_tests_and_skips_infra_crates() {
    let dir = tempfile::tempdir().expect("temporary workspace");
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/kithara\", \"tests/crates/play\", \
         \"tests/crates/support\", \"tests/integration\"]\nresolver = \"2\"\n",
    )
    .expect("workspace manifest");
    write_pkg(
        root,
        "crates/kithara",
        "kithara",
        "src/lib.rs",
        "pub mod render {\n    pub use kithara_render::*;\n}\n",
    );
    write_pkg(
        root,
        "tests/crates/play",
        "kithara-play-tests",
        "tests/suite.rs",
        "use kithara_render::{TrackConfig, LaneStart};\n",
    );
    write_pkg(
        root,
        "tests/crates/support",
        "kithara-test-support",
        "src/lib.rs",
        "use kithara_render::TrackConfig;\n",
    );
    write_pkg(
        root,
        "tests/integration",
        "kithara-integration-tests",
        "src/lib.rs",
        "use kithara_render::TrackConfig;\n",
    );

    let violations = run_fixture(root);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].check, consts::ID);
    assert_eq!(
        violations[0].key,
        "tests/crates/play/tests/suite.rs:1:kithara_render"
    );
    assert!(violations[0].message.contains("kithara::render"));
}
