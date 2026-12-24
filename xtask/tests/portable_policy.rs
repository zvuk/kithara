//! Kithara policy contracts belong to the workspace that declares them.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use clap::Parser;
use kithara_devtools::{CoreCommand, Ctx, common::project::ProjectConfig, verdict::NotClean};
use serde_json::Value;
use tempfile::{TempDir, tempdir};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: CoreCommand,
}

fn root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

fn config(namespace: &str) -> toml::Value {
    let path = root()
        .join(".config")
        .join(namespace)
        .join("thresholds.toml");
    toml::from_str(&fs::read_to_string(path).expect("workspace policy")).expect("valid policy")
}

fn strings(value: &toml::Value) -> Vec<&str> {
    value
        .as_array()
        .expect("policy list")
        .iter()
        .map(|v| v.as_str().expect("policy subject"))
        .collect()
}

#[test]
fn kithara_ownership_policy_keeps_its_declared_subjects() {
    let arch = config("arch");
    for (section, field, expected) in [
        (
            "cancel_root_sites",
            "patterns",
            vec!["CancelToken::root", "CancelToken::never"],
        ),
        (
            "smoothing_primitive_sites",
            "patterns",
            vec!["SmoothingFilter", "smoothing_coeff"],
        ),
        (
            "smoothing_primitive_sites",
            "allowed_files",
            vec![
                "crates/kithara-effects/src/dsp/gain.rs",
                "crates/kithara-dsp/src/param.rs",
            ],
        ),
        (
            "smoothing_primitive_sites",
            "exempt_crates",
            vec![
                "kithara-test-utils",
                "kithara-test-macros",
                "xtask",
                "kithara-abr",
            ],
        ),
        (
            "firewheel_dsp_facade",
            "modules",
            vec![
                "dsp::fade",
                "dsp::mix",
                "dsp::filter::smoothing_filter",
                "param::smoother",
            ],
        ),
        (
            "tokio_dep_quarantine",
            "quarantined",
            vec!["tokio", "tokio-util", "tokio-stream"],
        ),
        (
            "platform_layer_hygiene",
            "arc_owner_files",
            vec![
                "crates/kithara-platform/src/system/ownership.rs",
                "crates/kithara-platform/src/wasm/sync/mod.rs",
            ],
        ),
        (
            "platform_layer_hygiene",
            "excluded_subtrees",
            vec!["backend/", "system/", "loom/", "wasm/"],
        ),
        (
            "platform_layer_hygiene",
            "impl_subtrees",
            vec![
                "flash/sync/",
                "flash/tokio/",
                "flash/system/",
                "common/cancel/",
                "common/time.rs",
            ],
        ),
    ] {
        assert_eq!(
            strings(&arch[section][field]),
            expected,
            "{section}.{field}"
        );
    }
    assert_eq!(
        arch["platform_layer_hygiene"]["enabled"].as_bool(),
        Some(true)
    );
    assert_eq!(
        arch["platform_layer_hygiene"]["root"].as_str(),
        Some("crates/kithara-platform/src/")
    );
    let idioms = config("idioms");
    assert_eq!(idioms["derivable_event"]["enabled"].as_bool(), Some(true));
    assert_eq!(
        idioms["derivable_event"]["owner_path"].as_str(),
        Some("crates/kithara-events")
    );
    for derive in [
        "built_default",
        "control",
        "control_painter",
        "enum_str",
        "into_probe_arg",
        "mirror",
        "patch",
        "phase",
        "ranged",
        "skin_walk",
        "variants",
    ] {
        let key = format!("derivable_{derive}");
        let section = &idioms[key.as_str()];
        assert_eq!(section["enabled"].as_bool(), Some(true), "{derive}");
        assert_eq!(section["severity"].as_str(), Some("deny"), "{derive}");
    }
}

fn target_fixture() -> TempDir {
    let directory = tempdir().expect("policy fixture");
    fs::create_dir_all(directory.path().join(".config/ast-grep")).expect("rule directory");
    fs::copy(
        root().join(".config/ast-grep/arch.no-target-os-outside-platform.yml"),
        directory
            .path()
            .join(".config/ast-grep/arch.no-target-os-outside-platform.yml"),
    )
    .expect("workspace target rule");
    fs::write(
        directory.path().join("sgconfig.yml"),
        "ruleDirs: [.config/ast-grep]\n",
    )
    .expect("fixture config");
    directory
}

fn write_source(root: &Path, path: &str, source: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().expect("source parent")).expect("source directory");
    fs::write(path, source).expect("policy source");
}

fn target_scan(root: &Path, path: &str) -> Vec<Value> {
    let output = Command::new("ast-grep")
        .current_dir(root)
        .args([
            "scan",
            "--config",
            "sgconfig.yml",
            "--include-metadata",
            "--json=stream",
            path,
        ])
        .output()
        .expect("scan workspace target policy");
    assert!(
        matches!(output.status.code(), Some(0 | 1)),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("diagnostics")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("structured diagnostic"))
        .collect()
}

#[test]
fn target_gate_rule_allows_current_structural_abi_items() {
    for path in [
        "crates/kithara-android/src/lib.rs",
        "crates/kithara-ffi/src/lib.rs",
        "crates/kithara-ffi/src/native/mod.rs",
    ] {
        let fixture = target_fixture();
        let source = fs::read_to_string(root().join(path)).expect("workspace ABI source");
        write_source(fixture.path(), path, &source);
        assert!(target_scan(fixture.path(), path).is_empty(), "{path}");
        let business_gate =
            format!("{source}\n#[cfg(not(target_arch = \"wasm32\"))]\nfn gate() {{}}");
        write_source(fixture.path(), path, &business_gate);
        assert_eq!(target_scan(fixture.path(), path).len(), 1, "{path}");
        let foreign = "crates/kithara-audio/src/lib.rs";
        write_source(fixture.path(), foreign, &source);
        assert!(!target_scan(fixture.path(), foreign).is_empty(), "{path}");
    }
}

#[test]
fn target_gate_rule_allows_only_root_abi_shapes_under_exact_gates() {
    let fixture = target_fixture();
    for (path, gate, declarations) in [
        (
            "crates/kithara-android/src/lib.rs",
            "target_os = \"android\"",
            &["mod extra;", "pub mod extra;"][..],
        ),
        (
            "crates/kithara-ffi/src/lib.rs",
            "not(target_arch = \"wasm32\")",
            &[
                "mod extra;",
                "pub use native::{asset, cipher, config, logging, meter, salt};",
            ][..],
        ),
        (
            "crates/kithara-ffi/src/lib.rs",
            "target_arch = \"wasm32\"",
            &["pub mod extra;", "pub(crate) use extra::Inner;"][..],
        ),
        (
            "crates/kithara-ffi/src/lib.rs",
            "all(feature = \"uniffi\", not(target_arch = \"wasm32\"))",
            &[
                "use other::TrackId;",
                "uniffi::extra!();",
                "uniffi::extra! {};",
                "uniffi::extra! {}",
                "uniffi::extra![];",
            ][..],
        ),
        (
            "crates/kithara-ffi/src/native/mod.rs",
            "target_os = \"android\"",
            &["pub(crate) mod extra;"][..],
        ),
    ] {
        for declaration in declarations {
            let source = format!("#[cfg({gate})]\n{declaration}");
            write_source(fixture.path(), path, &source);
            assert!(
                target_scan(fixture.path(), path).is_empty(),
                "{path}: {source}"
            );
            for foreign in [
                "crates/kithara-audio/src/lib.rs",
                "crates/kithara-android/src/media/sys.rs",
            ] {
                write_source(fixture.path(), foreign, &source);
                assert_eq!(
                    target_scan(fixture.path(), foreign).len(),
                    1,
                    "{foreign}: {source}"
                );
            }
            let nested = format!("mod nested {{ {source} }}");
            write_source(fixture.path(), path, &nested);
            assert_eq!(
                target_scan(fixture.path(), path).len(),
                1,
                "{path}: {nested}"
            );
            for redirect in [
                "#[path = \"business.rs\"]",
                "#[cfg_attr(feature = \"mock\", path = \"business.rs\")]",
            ] {
                for redirected in [
                    format!("{redirect}\n{source}"),
                    format!("#[cfg({gate})]\n{redirect}\n{declaration}"),
                ] {
                    write_source(fixture.path(), path, &redirected);
                    assert_eq!(
                        target_scan(fixture.path(), path).len(),
                        1,
                        "{path}: {redirected}"
                    );
                }
            }
        }
        for declaration in [
            "fn gate() {}",
            "struct Gate;",
            "impl Gate {}",
            "const GATE: bool = true;",
            "static GATE: bool = true;",
            "trait Gate {}",
            "mod extra {}",
        ] {
            let source = format!("#[cfg({gate})]\n{declaration}");
            write_source(fixture.path(), path, &source);
            assert_eq!(
                target_scan(fixture.path(), path).len(),
                1,
                "{path}: {source}"
            );
        }
        let wrong_gate = "#[cfg(target_os = \"linux\")] mod extra;";
        write_source(fixture.path(), path, wrong_gate);
        assert_eq!(target_scan(fixture.path(), path).len(), 1, "{path}");
    }
    let path = "crates/kithara-ffi/src/lib.rs";
    for declaration in ["other::extra!();", "uniffi_extra::extra!();", "mod extra;"] {
        let source = format!(
            "#[cfg(all(feature = \"uniffi\", not(target_arch = \"wasm32\")))]\n{declaration}"
        );
        write_source(fixture.path(), path, &source);
        assert_eq!(target_scan(fixture.path(), path).len(), 1, "{source}");
    }
}

#[test]
fn target_gate_config_scan_preserves_one_category_and_its_severity() {
    let fixture = target_fixture();
    for path in [
        "crates/kithara-audio/src/lib.rs",
        "crates/kithara-android/src/lib.rs",
        "crates/kithara-ffi/src/lib.rs",
        "crates/kithara-ffi/src/native/mod.rs",
    ] {
        write_source(
            fixture.path(),
            path,
            "#[cfg(target_os = \"android\")] fn gate() {}",
        );
    }
    let diagnostics = target_scan(fixture.path(), "crates");
    assert_eq!(diagnostics.len(), 4);
    for diagnostic in diagnostics {
        let category = diagnostic["metadata"]["category"]
            .as_str()
            .unwrap_or_else(|| diagnostic["ruleId"].as_str().expect("rule id"));
        assert_eq!(category, "arch.no-target-os-outside-platform");
        assert_eq!(diagnostic["severity"], "warning");
    }
    let mut ctx = Ctx::new(fixture.path().to_path_buf(), ProjectConfig::default());
    let ordinary = Cli::parse_from(["policy", "ast-grep"]);
    kithara_devtools::run(&ordinary.command, &ctx).expect("warnings are advisory");
    let strict = Cli::parse_from(["policy", "ast-grep", "--strict"]);
    for scan_all in [false, true] {
        if scan_all {
            ctx.config
                .lint_exclude
                .scan_all_rules
                .push("arch.no-target-os-outside-platform".to_owned());
        }
        let error = kithara_devtools::run(&strict.command, &ctx)
            .expect_err("strict warnings remain findings");
        assert_eq!(
            error
                .downcast_ref::<NotClean>()
                .expect("lint verdict")
                .findings,
            Some(4),
            "scan_all: {scan_all}"
        );
    }
}

#[test]
fn kithara_readme_policy_is_explicit() {
    let style = config("style");
    let readme = &style["readme_shape"];
    assert_eq!(readme["header_marker"].as_str(), Some("logo.svg"));
    for key in ["registry_badges", "license_badge", "portable_header"] {
        assert_eq!(readme[key].as_bool(), Some(true), "{key}");
    }
    assert_eq!(strings(&readme["include_globs"]), ["crates/*/README.md"]);
    assert_eq!(
        strings(&readme["sections"]),
        ["Usage", "Key Types", "Features", "Integration"]
    );
}

#[test]
fn kithara_doc_ste_policy_is_explicit() {
    let style = config("style");
    let ste = &style["doc_ste"];
    assert_eq!(ste["forbid_non_ascii_punctuation"].as_bool(), Some(true));
    assert_eq!(ste["max_sentence_words"].as_integer(), Some(25));
    assert_eq!(ste["max_procedural_sentence_words"].as_integer(), Some(20));
    assert_eq!(ste["max_paragraph_sentences"].as_integer(), Some(6));
    assert!(!strings(&ste["include_globs"]).is_empty());
    assert!(strings(&ste["include_globs"]).contains(&"**/*.rs"));
    let banned = ste["banned_terms"]
        .as_table()
        .expect("doc_ste banned_terms table");
    assert_eq!(banned["verify"].as_str(), Some("check"));
    assert_eq!(banned["e.g."].as_str(), Some("for example"));
    assert_eq!(banned["don't"].as_str(), Some("do not"));
}
