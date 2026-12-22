use std::{collections::BTreeMap, fs, path::Path};

use cargo_metadata::MetadataCommand;
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{SharedIndexes, scan::Scan, violation::Violation};

use super::{
    FacadeBypass,
    check::{bypass_hits, collect_items},
    consts,
};
use crate::{
    checks::{Check, Context},
    config::ArchConfig,
};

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

#[test]
fn flags_absolute_macro_paths_after_arrows_and_comparisons() {
    for expression in [
        "match x { _ => ::kithara_stream::load() }",
        "move || -> ::kithara_stream::MediaInfo { todo!() }",
        "value > ::kithara_stream::LIMIT",
        "value >= ::kithara_stream::LIMIT",
        "value < ::kithara_stream::LIMIT",
        "value >> ::kithara_stream::SHIFT",
    ] {
        let source = format!("fn load() {{ check!({expression}); }}");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{expression}"
        );
    }
}

#[test]
fn macro_imports_keep_their_enclosing_roots() {
    for import in [
        "use other::{kithara_stream::MediaInfo};",
        "use other::{nested::{kithara_stream::MediaInfo}};",
        "use ::other::{kithara_stream as stream, nested::{kithara_render::*}};",
        "pub(crate) use kithara::{stream::{MediaInfo}, render::*};",
    ] {
        let source = format!("check!({{ {import} }});");
        assert!(hits(&source, &render_exports()).is_empty(), "{import}");
    }
    for import in [
        "use kithara_stream::{MediaInfo};",
        "use {other::Thing, kithara_stream::{MediaInfo}};",
        "use ::{kithara_stream as stream, other::Thing};",
        "pub(crate) use kithara_stream as stream;",
        "extern crate kithara_stream as stream;",
    ] {
        let source = format!("check!({{ {import} }});");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{import}"
        );
    }
}

#[test]
fn macro_generic_paths_keep_their_roots_and_scan_arguments() {
    for path in [
        "other::<T>::kithara_stream::MediaInfo",
        "other<T>::kithara_stream::MediaInfo",
        "other::<Vec<T>>::kithara_stream::MediaInfo",
        "<other::Type as other::Trait>::kithara_stream::MediaInfo",
        "$kithara_stream::MediaInfo",
        "kithara_stream",
    ] {
        let source = format!("check!({path});");
        assert!(hits(&source, &render_exports()).is_empty(), "{path}");
    }
    for path in [
        "other::<kithara_stream::MediaInfo>::load()",
        "other<kithara_stream::MediaInfo>::load()",
        "<kithara_stream::MediaInfo as other::Trait>::load()",
        "$other::<kithara_stream::MediaInfo>::load()",
    ] {
        let source = format!("check!({path});");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{path}"
        );
    }
}

#[test]
fn macro_comparisons_keep_paths_on_both_sides_of_argument_separators() {
    for arguments in [
        "kithara_stream::LIMIT < value",
        "kithara_stream::LIMIT < $value",
        "a < b, c > ::kithara_stream::LIMIT",
        "kithara_stream::LIMIT < a, b > c",
        "kithara_stream::LIMIT << shift",
    ] {
        let source = format!("check!({arguments});");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{arguments}"
        );
    }
}

#[test]
fn macro_import_roots_survive_metavariables_and_repetitions() {
    for import in [
        "use other::{$name, kithara_stream::MediaInfo};",
        "use other::{$($name,)* kithara_stream::MediaInfo};",
        "use $kithara_stream::MediaInfo;",
        "use $($root)::+::kithara_stream::MediaInfo;",
        "extern crate $kithara_stream as stream;",
    ] {
        let source = format!("macro_rules! m {{ ($name:ident) => {{ {import} }}; }}");
        assert!(hits(&source, &render_exports()).is_empty(), "{import}");
    }
    for import in [
        "use kithara_stream::{$name};",
        "use {$name, kithara_stream::MediaInfo};",
        "use {$($name,)* kithara_stream::MediaInfo};",
        "use {$(kithara_stream::$name),*};",
        "use kithara_stream::{$($name),*};",
        "extern crate kithara_stream as $name;",
    ] {
        let source = format!("macro_rules! m {{ ($name:ident) => {{ {import} }}; }}");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{import}"
        );
    }
}

#[test]
fn macro_path_roots_survive_dynamic_segments() {
    for path in [
        "kithara_stream::$ty",
        "::kithara_stream::$ty::$member",
        "kithara_stream::<T>::$ty",
        "other::<kithara_stream::$ty>::load()",
        "kithara_stream::LIMIT < $value",
    ] {
        let source = format!("macro_rules! m {{ ($ty:ident) => {{ {path} }}; }}");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{path}"
        );
    }
    for path in [
        "other::kithara_stream::$ty",
        "other::<T>::kithara_stream::$ty",
        "other<T>::kithara_stream::$ty",
        "$root::kithara_stream::$ty",
        "$root<T>::kithara_stream::$ty",
    ] {
        let source = format!("macro_rules! m {{ ($ty:ident) => {{ {path} }}; }}");
        assert!(hits(&source, &render_exports()).is_empty(), "{path}");
    }
}

#[test]
fn macro_path_roots_survive_repetitions() {
    for path in [
        "kithara_stream::$($seg)+",
        "::kithara_stream::$($seg::)*MediaInfo",
        "kithara_stream::$($seg)::+",
        "kithara_stream::$($($seg)::+)+",
        "other::<kithara_stream::$($seg)+>::load()",
        "$(kithara_stream::LIMIT),*",
    ] {
        let source = format!("macro_rules! m {{ ($($seg:tt)+) => {{ {path} }}; }}");
        assert_eq!(
            hits(&source, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{path}"
        );
    }
    for path in [
        "$($seg::)+kithara_stream::MediaInfo",
        "$($seg)::+::kithara_stream::MediaInfo",
        "other::$($seg::)*kithara_stream::MediaInfo",
        "$($($seg)::+)::+::kithara_stream::MediaInfo",
    ] {
        let source = format!("macro_rules! m {{ ($($seg:tt)+) => {{ {path} }}; }}");
        assert!(hits(&source, &render_exports()).is_empty(), "{path}");
    }
}

#[test]
fn macro_rules_scan_transcribers_and_ignore_matchers() {
    for definition in [
        "macro_rules! m { (kithara_stream::MediaInfo) => { kithara::stream::MediaInfo }; }",
        "wrap! { macro_rules! m { (kithara_stream::MediaInfo) => { kithara::stream::MediaInfo }; } }",
        "macro_rules! m { (kithara_stream::MediaInfo) => [kithara::stream::MediaInfo]; [$ty:ty] => ($ty); }",
        "macro_rules! outer { () => { macro_rules! inner { (kithara_stream::MediaInfo) => { kithara::stream::MediaInfo }; } }; }",
    ] {
        assert!(
            hits(definition, &render_exports()).is_empty(),
            "{definition}"
        );
    }
    for definition in [
        "macro_rules! m { (kithara::stream::MediaInfo) => { kithara_stream::MediaInfo }; }",
        "wrap! { macro_rules! m { (kithara::stream::MediaInfo) => { kithara_stream::MediaInfo }; } }",
        "macro_rules! m { (kithara::stream::MediaInfo) => [kithara::stream::MediaInfo]; [$ty:ty] => (kithara_stream::MediaInfo); }",
        "macro_rules! outer { () => { macro_rules! inner { (kithara::stream::MediaInfo) => { kithara_stream::MediaInfo }; } }; }",
    ] {
        assert_eq!(
            hits(definition, &render_exports()),
            [(1, "kithara_stream".into(), "kithara::stream".into())],
            "{definition}"
        );
    }
}

fn write_pkg(root: &Path, rel: &str, name: &str, source_rel: &str, source: &str) {
    let dir = root.join(rel);
    fs::create_dir_all(
        dir.join(
            Path::new(source_rel)
                .parent()
                .unwrap_or_else(|| Path::new(".")),
        ),
    )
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

#[test]
fn maps_raw_identifier_glob_reexports_to_canonical_crate_names() {
    let exports = parse_exports(
        "\
pub mod render {
    pub use r#kithara_render::*;
}
pub mod stream {
    pub use {r#kithara_stream::*};
}
",
    );
    assert_eq!(
        exports.get("kithara_render").map(String::as_str),
        Some("render")
    );
    assert_eq!(
        exports.get("kithara_stream").map(String::as_str),
        Some("stream")
    );
    assert!(!exports.contains_key("r#kithara_render"));
    assert!(!exports.contains_key("r#kithara_stream"));
    assert_eq!(
        hits("use kithara_stream::MediaInfo;\n", &exports),
        [(1, "kithara_stream".into(), "kithara::stream".into())]
    );
    assert_eq!(
        hits("use kithara_render::TrackConfig;\n", &exports),
        [(1, "kithara_render".into(), "kithara::render".into())]
    );
}

#[test]
fn flags_raw_identifier_imports_paths_extern_crates() {
    let source = "\
use r#kithara_render::TrackConfig;
use r#kithara_render::{Dispatched, LaneStart};
use {r#kithara_stream::MediaInfo, r#kithara_render as render};
use r#kithara_stream;
use ::r#kithara_stream as stream;
fn load() {
    let _ = r#kithara_stream::MediaInfo::default();
    let _: r#kithara_render::LaneStart = todo!();
    let _ = <r#kithara_stream::MediaInfo as Clone>::clone;
    let _ = <u8 as r#kithara_render::Trait>::load;
    let _: <u8 as r#kithara_stream::Trait>::Item = todo!();
}
extern crate r#kithara_stream as stream_crate;
";
    assert_eq!(
        hits(source, &render_exports()),
        [
            (1, "kithara_render".into(), "kithara::render".into()),
            (2, "kithara_render".into(), "kithara::render".into()),
            (3, "kithara_stream".into(), "kithara::stream".into()),
            (3, "kithara_render".into(), "kithara::render".into()),
            (4, "kithara_stream".into(), "kithara::stream".into()),
            (5, "kithara_stream".into(), "kithara::stream".into()),
            (7, "kithara_stream".into(), "kithara::stream".into()),
            (8, "kithara_render".into(), "kithara::render".into()),
            (9, "kithara_stream".into(), "kithara::stream".into()),
            (10, "kithara_render".into(), "kithara::render".into()),
            (11, "kithara_stream".into(), "kithara::stream".into()),
            (13, "kithara_stream".into(), "kithara::stream".into()),
        ]
    );
}

#[test]
fn flags_raw_identifier_paths_in_macro_arguments() {
    let source = "\
fn load() {
    check!(r#kithara_stream::MediaInfo, ::r#kithara_render::LaneStart);
    check!({ use r#kithara_stream::MediaInfo; });
    check!({ extern crate r#kithara_render as render; });
}
";
    assert_eq!(
        hits(source, &render_exports()),
        [
            (2, "kithara_stream".into(), "kithara::stream".into()),
            (2, "kithara_render".into(), "kithara::render".into()),
            (3, "kithara_stream".into(), "kithara::stream".into()),
            (4, "kithara_render".into(), "kithara::render".into()),
        ]
    );
}

#[test]
fn leaves_raw_identifier_facade_paths_and_other_roots_alone() {
    let source = r#"
use kithara::r#stream::MediaInfo;
use other::r#kithara_stream::MediaInfo;
use r#kithara_test_utils::bufpool::TestPools;
fn load() {
    let _ = kithara::r#render::TrackConfig;
    let _ = other::r#kithara_render::LaneStart;
    let _ = <T as other::r#kithara_stream::Trait>::load;
    check!(r#kithara::stream::MediaInfo, "r#kithara_stream::MediaInfo");
}
extern crate r#kithara_test_utils;
"#;
    assert!(hits(source, &render_exports()).is_empty());
}

#[test]
fn flags_direct_crate_paths_in_list_attribute_arguments() {
    let source = "\
#[case(kithara_stream::MediaInfo)]
fn load() {}
#[case(wrap(kithara_render::LaneStart), [r#kithara_stream::LIMIT])]
fn nested() {}
#[case(kithara_render::TrackConfig)]
use kithara::stream::MediaInfo;
#[case(kithara_stream::MediaInfo)]
extern crate kithara;
";
    assert_eq!(
        hits(source, &render_exports()),
        [
            (1, "kithara_stream".into(), "kithara::stream".into()),
            (3, "kithara_render".into(), "kithara::render".into()),
            (3, "kithara_stream".into(), "kithara::stream".into()),
            (5, "kithara_render".into(), "kithara::render".into()),
            (7, "kithara_stream".into(), "kithara::stream".into()),
        ]
    );
}

#[test]
fn ignores_list_attribute_literals_other_roots_and_facade_paths() {
    let source = r#"
#[case("kithara_stream::MediaInfo", 'k', b"kithara_render::load")]
fn literals() {}
#[case(feature = "render")]
fn cfg_string() {}
#[case(kithara::stream::MediaInfo, ::kithara::render::LaneStart)]
fn facade() {}
#[case(other::kithara_stream::MediaInfo, crate::kithara_render::LaneStart)]
fn other_roots() {}
#[case(kithara_test_utils::bufpool::TestPools)]
fn unexported() {}
#[case("kithara_stream::MediaInfo")]
use kithara::render::TrackConfig;
#[case(kithara::stream::MediaInfo)]
extern crate kithara;
"#;
    assert!(hits(source, &render_exports()).is_empty());
}
