#![cfg(feature = "lint")]

//! Integration tests verifying `kithara-devtools` wires cross-crate lint callbacks.

use std::{collections::BTreeSet, fs, path::Path};

use cargo_metadata::MetadataCommand;
use kithara_devtools::{
    CoreCommand, Ctx, arch,
    common::scope::Scope,
    idioms::{self, IdiomsArgs},
    lint::{LintArgs, LintCommand},
    run,
};
use tempfile::tempdir;

fn write_redundant_accessor_workspace(root: &Path) {
    fs::create_dir_all(root.join("src")).expect("create source directory");
    fs::create_dir_all(root.join(".config/arch")).expect("create arch config directory");
    fs::create_dir_all(root.join(".config/idioms")).expect("create idioms config directory");

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"lint-wiring-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\nlicense = \"MIT\"\n",
    )
    .expect("write fixture manifest");
    fs::write(
        root.join("src/lib.rs"),
        "pub struct Demo {\n    pub value: String,\n}\n\nimpl Demo {\n    pub fn value(&self) -> &str {\n        &self.value\n    }\n}\n",
    )
    .expect("write fixture source");
    fs::write(
        root.join(".config/xtask.toml"),
        "[workspace-scan]\ndefault_roots = [\"src\"]\n",
    )
    .expect("write fixture xtask config");
    fs::write(root.join(".config/arch/thresholds.toml"), "").expect("write arch thresholds");
    fs::write(
        root.join(".config/idioms/thresholds.toml"),
        "[derivable_getter]\nenabled = true\nseverity = \"deny\"\n",
    )
    .expect("write idioms thresholds");
}

#[test]
fn lint_wires_arch_redundant_accessor_lookup_into_idioms() {
    let temp = tempdir().expect("create temp workspace");
    let root = temp.path();
    write_redundant_accessor_workspace(root);

    let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load fixture context");
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .other_options(["--offline".to_owned()])
        .exec()
        .expect("load fixture metadata");

    let arch_keys = arch::redundant_accessor_keys(&metadata, root, &Scope::default())
        .expect("compute redundant accessor keys");
    assert!(
        arch_keys.contains("src/lib.rs::Demo::value"),
        "expected arch check to report src/lib.rs::Demo::value, got {arch_keys:?}"
    );

    let idioms_args = IdiomsArgs {
        config_dir: ".config/idioms".into(),
        check: vec!["derivable_getter".to_owned()],
        ..IdiomsArgs::default()
    };

    // Without arch's callback, idioms sees an unexempted derivable getter and fails.
    let without_arch = idioms::run(&idioms_args, &ctx, |_, _, _| Ok(BTreeSet::new()));
    assert!(
        without_arch.is_err(),
        "expected derivable_getter deny when no redundant accessor keys are supplied"
    );

    // Through the kithara-devtools facade, lint injects arch::redundant_accessor_keys into idioms.
    let via_facade = CoreCommand::Lint(LintArgs {
        command: Some(LintCommand::Idioms(idioms_args)),
        crates: Vec::new(),
        paths: Vec::new(),
        allow_dirty: false,
        fix: false,
    });
    run(&via_facade, &ctx)
        .expect("facade lint wiring should suppress redundant accessor duplicate");
}
