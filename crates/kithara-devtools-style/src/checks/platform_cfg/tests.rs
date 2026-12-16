use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{
    exclude::{cfg_test_module_globs, cfg_test_module_globs_for_targets},
    scan::Scan,
    violation::Violation,
};

use super::{
    super::Check,
    check::{PlatformCfg, inspect_files},
    source::inspect_source,
};

const STORAGE_REL: &str = "crates/kithara-storage/src/fixture.rs";

const COMBINED_OUTER_TEST_GATE: &str = r#"
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    const SAMPLE: u8 = 7;

    fn sample() -> u8 {
        SAMPLE
    }

    #[test]
    fn reads_sample() {
        assert_eq!(sample(), 7);
    }
}
"#;

const CFG_TEST_MODULE: &str = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn portable_round_trip() {
        assert_eq!(1 + 1, 2);
    }
}
"#;

const INNER_NATIVE_TARGET: &str = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn portable_round_trip() {
        assert_eq!(1 + 1, 2);
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        const SAMPLE: u8 = 7;

        fn sample() -> u8 {
            SAMPLE
        }

        #[test]
        fn reads_sample() {
            assert_eq!(sample(), 7);
        }
    }
}
"#;

const NATIVE_WASM_FACADE: &str = r#"
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod wasm;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::Platform;
#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::Platform;
"#;

const COHESIVE_INLINE_MODULES: &str = r#"
#[cfg(not(target_arch = "wasm32"))]
mod lock {
    const BLOCKED: i32 = 11;

    pub(super) fn try_lock() -> Result<(), i32> {
        Err(BLOCKED)
    }
}

#[cfg(target_arch = "wasm32")]
mod lock {
    pub(super) fn try_lock() -> Result<(), i32> {
        Ok(())
    }
}

pub(super) fn claim() -> Result<(), i32> {
    lock::try_lock()
}
"#;

const ISOLATED_SHORT_HELPER: &str = r#"
#[cfg(unix)]
fn keep_alive_secs() -> u64 {
    15
}

pub(crate) fn due(elapsed_secs: u64) -> bool {
    elapsed_secs >= keep_alive_secs()
}
"#;

const SHAPE_GATES: &str = r#"
pub(crate) struct Config {
    name: String,
    #[cfg(not(target_arch = "wasm32"))]
    runtime: u32,
}

pub(crate) enum Kind {
    Memory,
    #[cfg(not(target_arch = "wasm32"))]
    Disk,
}

pub(crate) fn label(kind: Kind) -> u8 {
    match kind {
        Kind::Memory => 0,
        #[cfg(not(target_arch = "wasm32"))]
        Kind::Disk => 1,
    }
}
"#;

const UNRELATED_GATES: &str = r#"
#[cfg(unix)]
fn alpha() -> u8 {
    1
}

#[cfg(unix)]
fn beta() -> u8 {
    2
}

#[cfg(windows)]
const WINDOWS_DOMAIN: &str = "windows";

#[cfg(feature = "extra")]
fn feature_gate() -> u8 {
    3
}
"#;

const STACKED_TEST_THEN_PLATFORM: &str = r#"
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests {
    #[test]
    fn native_only() {
        let value = 1;
        assert_eq!(value, 1);
    }
}
"#;

const STACKED_PLATFORM_THEN_TEST: &str = r#"
#[cfg(unix)]
#[cfg(test)]
mod tests {
    #[test]
    fn unix_only() {
        let value = 1;
        assert_eq!(value, 1);
    }
}
"#;

const STACKED_INSIDE_TESTS: &str = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn portable_round_trip() {
        assert_eq!(1 + 1, 2);
    }

    #[cfg(test)]
    #[cfg(unix)]
    fn unix_helper() -> u8 {
        4
    }
}
"#;

const SCATTERED_RELATED: &str = r#"
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
const LIMIT: usize = 8;

#[cfg(unix)]
fn read_limited(path: &Path) -> usize {
    let nested = Path::new("nested");
    nested
        .as_os_str()
        .len()
        .min(path.as_os_str().len())
        .min(LIMIT)
}

#[cfg(unix)]
fn open_limited(path: &Path) -> usize {
    read_limited(path)
}
"#;

const TRIVIAL_PARENT: &str = r#"
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod wasm;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::try_lock;
#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::try_lock;
"#;

const TRIVIAL_NATIVE: &str = r#"
use std::fs::File;

pub(crate) fn try_lock(file: &File) -> bool {
    file.sync_all().is_ok()
}
"#;

const TRIVIAL_WASM: &str = r#"
use std::fs::File;

pub(crate) fn try_lock(_file: &File) -> bool {
    false
}
"#;

const SUBSTANTIAL_NATIVE: &str = r#"
pub(crate) struct Platform {
    cursor: usize,
    bytes: Vec<u8>,
}

impl Platform {
    pub(crate) fn open(bytes: Vec<u8>) -> Self {
        Self { cursor: 0, bytes }
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> usize {
        let available = self.bytes.len().saturating_sub(self.cursor);
        let amount = available.min(buf.len());
        let end = self.cursor + amount;
        buf[..amount].copy_from_slice(&self.bytes[self.cursor..end]);
        self.cursor = end;
        amount
    }

    pub(crate) fn write(&mut self, buf: &[u8]) -> usize {
        self.bytes.extend_from_slice(buf);
        buf.len()
    }
}
"#;

const SUBSTANTIAL_WASM: &str = r#"
pub(crate) struct Platform {
    cursor: usize,
    bytes: Vec<u8>,
}

impl Platform {
    pub(crate) fn open(bytes: Vec<u8>) -> Self {
        Self { cursor: 0, bytes }
    }

    pub(crate) fn read(&mut self, buf: &mut [u8]) -> usize {
        if self.cursor >= self.bytes.len() {
            return 0;
        }
        let amount = buf.len().min(self.bytes.len() - self.cursor);
        for slot in buf.iter_mut().take(amount) {
            *slot = 0;
        }
        self.cursor += amount;
        amount
    }

    pub(crate) fn write(&mut self, buf: &[u8]) -> usize {
        self.bytes.extend_from_slice(buf);
        self.cursor = self.bytes.len();
        buf.len()
    }
}
"#;

#[track_caller]
fn assert_accepted(source: &str) {
    let violations = inspect_source(STORAGE_REL, source);
    assert!(violations.is_empty(), "{violations:?}");
}

#[track_caller]
fn assert_kind(source: &str, needle: &str) {
    let violations = inspect_source(STORAGE_REL, source);
    assert!(!violations.is_empty(), "{needle}: no violations");
    assert!(
        violations
            .iter()
            .all(|violation| violation.message.contains(needle)),
        "{needle}: {violations:?}"
    );
}

fn write_fixtures(root: &Path, files: &[(&str, &str)]) -> Vec<PathBuf> {
    files
        .iter()
        .map(|(rel, source)| {
            let path = root.join(rel);
            let parent = path.parent().expect("fixture parent");
            fs::create_dir_all(parent).expect("create fixture dir");
            fs::write(&path, source).expect("write fixture");
            path
        })
        .collect()
}

fn scan(files: &[(&str, &str)]) -> Vec<Violation> {
    scan_with_targets(files, &[])
}

fn scan_with_targets(files: &[(&str, &str)], target_roots: &[&str]) -> Vec<Violation> {
    let root = tempfile::tempdir().expect("tempdir");
    let paths = write_fixtures(root.path(), files);
    let roots: BTreeSet<_> = target_roots
        .iter()
        .map(|rel| root.path().join(rel))
        .collect();
    let test_files = if roots.is_empty() {
        cfg_test_module_globs(root.path())
    } else {
        cfg_test_module_globs_for_targets(root.path(), roots.iter().map(PathBuf::as_path))
    };
    inspect_files(root.path(), &paths, &test_files, &roots).expect("scan")
}

#[test]
fn accepts_combined_outer_test_gate() {
    assert_accepted(COMBINED_OUTER_TEST_GATE);
}

#[test]
fn accepts_cfg_test_module() {
    assert_accepted(CFG_TEST_MODULE);
}

#[test]
fn accepts_inner_native_target_only() {
    assert_accepted(INNER_NATIVE_TARGET);
}

#[test]
fn accepts_native_wasm_facade_with_reexports() {
    assert_accepted(NATIVE_WASM_FACADE);
}

#[test]
fn accepts_cohesive_inline_modules() {
    assert_accepted(COHESIVE_INLINE_MODULES);
}

#[test]
fn accepts_isolated_short_helper() {
    assert_accepted(ISOLATED_SHORT_HELPER);
}

#[test]
fn accepts_field_variant_and_match_shape_gates() {
    assert_accepted(SHAPE_GATES);
}

#[test]
fn accepts_unrelated_gates() {
    assert_accepted(UNRELATED_GATES);
}

#[test]
fn rejects_stacked_test_and_platform_attributes() {
    assert_kind(STACKED_TEST_THEN_PLATFORM, "stacked");
}

#[test]
fn rejects_stacked_platform_attribute_before_test() {
    assert_kind(STACKED_PLATFORM_THEN_TEST, "stacked");
}

#[test]
fn rejects_stacked_test_and_platform_inside_tests() {
    assert_kind(STACKED_INSIDE_TESTS, "stacked");
}

#[test]
fn rejects_scattered_related_gated_items() {
    assert_kind(SCATTERED_RELATED, "scattered");
}

#[test]
fn rejects_trivial_external_target_helper() {
    assert_accepted(TRIVIAL_PARENT);
    let parent = "crates/kithara-storage/src/decorator/chunked/lock/mod.rs";
    let violations = scan(&[
        (parent, TRIVIAL_PARENT),
        (
            "crates/kithara-storage/src/decorator/chunked/lock/native.rs",
            TRIVIAL_NATIVE,
        ),
        (
            "crates/kithara-storage/src/decorator/chunked/lock/wasm.rs",
            TRIVIAL_WASM,
        ),
    ]);
    assert!(
        violations
            .iter()
            .all(|violation| violation.message.contains("trivial")),
        "{violations:?}"
    );
    assert_eq!(
        violations
            .iter()
            .filter(|violation| violation.key.contains(parent))
            .count(),
        2,
        "{violations:?}"
    );
}

#[test]
fn accepts_substantial_target_files() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/backend/platform/mod.rs",
            NATIVE_WASM_FACADE,
        ),
        (
            "crates/kithara-storage/src/backend/platform/native.rs",
            SUBSTANTIAL_NATIVE,
        ),
        (
            "crates/kithara-storage/src/backend/platform/wasm.rs",
            SUBSTANTIAL_WASM,
        ),
    ]);
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn workspace_scan_checks_crates_tests_and_xtask_by_default() {
    let root = tempfile::tempdir().expect("fixture root");
    let files = [
        (
            "crates/kithara-storage/src/lib.rs",
            STACKED_TEST_THEN_PLATFORM,
        ),
        ("tests/src/lib.rs", STACKED_TEST_THEN_PLATFORM),
        ("xtask/src/main.rs", STACKED_TEST_THEN_PLATFORM),
        (
            ".config/xtask.toml",
            "[workspace-scan]\ndefault_roots = [\"crates\", \"tests\"]\n",
        ),
    ];
    write_fixtures(root.path(), &files);
    let scope = PlatformCfg.policy().scope(&Scope::default());
    let scan = Scan::new(root.path());
    let paths = scan.rs_files(&scope).expect("workspace sources");
    let violations =
        inspect_files(root.path(), &paths, &[], &BTreeSet::new()).expect("inspect workspace");
    assert_eq!(violations.len(), 3, "{violations:?}");
    for (rel, _) in &files[..3] {
        assert!(
            violations.iter().any(|violation| {
                violation.key.starts_with(&format!("{rel}:"))
                    && violation.message.contains("stacked")
            }),
            "{rel} was not checked: {violations:?}"
        );
    }
}

#[test]
fn workspace_scan_preserves_an_explicit_path() {
    let root = tempfile::tempdir().expect("fixture root");
    let selected = "xtask/src/main.rs";
    write_fixtures(
        root.path(),
        &[
            (
                "crates/kithara-storage/src/lib.rs",
                STACKED_TEST_THEN_PLATFORM,
            ),
            ("tests/src/lib.rs", STACKED_TEST_THEN_PLATFORM),
            (selected, STACKED_TEST_THEN_PLATFORM),
        ],
    );
    let scope = PlatformCfg
        .policy()
        .scope(&Scope::new(Vec::new(), vec![selected.into()]));
    let scan = Scan::new(root.path());
    let paths = scan.rs_files(&scope).expect("selected source");
    let violations =
        inspect_files(root.path(), &paths, &[], &BTreeSet::new()).expect("inspect selection");
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].key.starts_with(&format!("{selected}:")));
}

#[test]
fn keeps_cargo_target_test_context_outside_crates() {
    let root = tempfile::tempdir().expect("fixture root");
    let paths = write_fixtures(
        root.path(),
        &[
            ("xtask/src/main.rs", "#[cfg(test)] mod cases;"),
            (
                "xtask/src/cases.rs",
                r#"
#[cfg(unix)] const VALUE: u8 = 1;
#[cfg(unix)] fn helper() -> u8 { VALUE }
#[cfg(unix)] fn second() -> u8 { helper() }
#[cfg(test)] #[cfg(unix)] mod nested {}
"#,
            ),
        ],
    );
    let test_files =
        cfg_test_module_globs_for_targets(root.path(), [&paths[0]].map(PathBuf::as_path));
    let target_roots = BTreeSet::from([paths[0].clone()]);
    let violations =
        inspect_files(root.path(), &paths, &test_files, &target_roots).expect("inspect target");
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("stacked"));
}

#[test]
fn inspect_files_checks_every_supplied_path() {
    let paths = [
        "crates/kithara-storage/src/gate.rs",
        "crates/kithara-devtools-context/src/cargo/git/home.rs",
        "crates/kithara-storage-extra/src/lib.rs",
        "crates/kithara-devtools-style/src/lib.rs",
        "crates/kithara-devtools-context/src/lib.rs",
        "crates/kithara-storage/build.rs",
        "xtask/src/main.rs",
        "tests/crates/sync/tests/harness.rs",
        "crates/kithara-resampler/benches/resampler_backends.rs",
        "crates/kithara-storage/examples/locks.rs",
    ];
    let files: Vec<_> = paths
        .iter()
        .copied()
        .map(|rel| (rel, STACKED_TEST_THEN_PLATFORM))
        .collect();
    let violations = scan(&files);
    assert_eq!(violations.len(), paths.len(), "{violations:?}");
    for rel in paths {
        let key = format!("{rel}:");
        assert!(
            violations.iter().any(|violation| {
                violation.message.contains("stacked") && violation.key.starts_with(&key)
            }),
            "{rel} was not checked: {violations:?}"
        );
    }
}

#[test]
fn inspect_source_checks_the_supplied_path() {
    let violations = inspect_source("xtask/src/main.rs", STACKED_TEST_THEN_PLATFORM);
    assert!(
        violations
            .iter()
            .any(|violation| violation.message.contains("stacked")
                && violation.key.starts_with("xtask/src/main.rs:")),
        "{violations:?}"
    );
}

#[test]
fn accepts_one_helper_with_its_gated_import() {
    assert_accepted(
        r#"
#[cfg(unix)] use std::fs::File;
#[cfg(unix)] fn sync(file: &File) -> bool { file.sync_all().is_ok() }
"#,
    );
}

#[test]
fn rejects_helpers_linked_through_a_shared_gated_import() {
    assert_kind(
        r#"
#[cfg(unix)] use std::fs::File;
#[cfg(unix)] fn first(file: &File) -> bool { file.sync_all().is_ok() }
#[cfg(unix)] fn second(file: &File) -> bool { file.sync_data().is_ok() }
"#,
        "scattered",
    );
}

#[test]
fn accepts_a_gated_type_with_its_inherent_implementation() {
    assert_accepted(
        r#"
#[cfg(unix)] struct Platform;
#[cfg(unix)] impl Platform { fn new() -> Self { Self } }
"#,
    );
}

#[test]
fn rejects_three_tiny_functions_despite_comment_and_blank_padding() {
    let helper = "\n".repeat(40)
        + &"/// Documentation padding.\n".repeat(40)
        + "fn first() {}\nfn second() {}\nfn third() {}\n";
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] mod native;",
        ),
        ("crates/kithara-storage/src/native.rs", &helper),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn rejects_a_dense_helper_of_twenty_code_lines() {
    let helper = "fn helper(mut value: u64) -> u64 {\n".to_owned()
        + &"value = value.wrapping_mul(3).wrapping_add(1);\n".repeat(17)
        + "value\n}\n";
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] mod native;",
        ),
        ("crates/kithara-storage/src/native.rs", &helper),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn accepts_a_public_namespace_forwarding_the_owner_api() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] pub mod native;",
        ),
        (
            "crates/kithara-storage/src/native.rs",
            "pub fn probe() { owner::probe(); }",
        ),
    ]);
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn rejects_a_public_target_helper_that_does_not_forward_an_api() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] pub mod native;",
        ),
        (
            "crates/kithara-storage/src/native.rs",
            "pub fn probe() -> bool { true }",
        ),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn accepts_a_reexport_only_target_facade() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] mod native;",
        ),
        (
            "crates/kithara-storage/src/native.rs",
            "pub use owner::probe;",
        ),
    ]);
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn keeps_external_test_context_without_hiding_stacked_gates() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(all(test, unix))] mod cases;",
        ),
        (
            "crates/kithara-storage/src/cases.rs",
            r#"
#[cfg(unix)] const VALUE: u8 = 1;
#[cfg(unix)] fn helper() -> u8 { VALUE }
#[cfg(test)] #[cfg(unix)] mod nested {}
"#,
        ),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("stacked"));
}

#[test]
fn accepts_a_substantial_test_suite_with_a_short_helper() {
    let suite = "fn helper() -> u8 { 1 }\n".to_owned()
        + &(0..30)
            .map(|index| format!("#[test]\nfn case_{index}() {{ assert_eq!(helper(), 1); }}\n"))
            .collect::<String>();
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] mod native;",
        ),
        ("crates/kithara-storage/src/native.rs", &suite),
    ]);
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn accepts_a_cohesive_resource_unit_with_its_contract_tests() {
    let unit = "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests {\n".to_owned()
        + &(0..30)
            .map(|index| {
                format!("#[test]\nfn case_{index}() {{ assert_eq!(super::helper(), 1); }}\n")
            })
            .collect::<String>()
        + "}\n";
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] mod resources;",
        ),
        ("crates/kithara-storage/src/resources.rs", &unit),
    ]);
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn rejects_a_tiny_target_helper_with_a_tiny_smoke_test() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/lib.rs",
            "#[cfg(unix)] mod native;",
        ),
        (
            "crates/kithara-storage/src/native.rs",
            "fn helper() -> u8 { 1 }\n#[cfg(test)] mod tests { #[test] fn smoke() { assert_eq!(super::helper(), 1); } }",
        ),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn resolves_explicit_paths_beside_a_non_root_source_file() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/owner.rs",
            "#[cfg(unix)] #[path = \"native.rs\"] mod native;",
        ),
        ("crates/kithara-storage/src/native.rs", "fn helper() {}"),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn resolves_an_inline_modules_explicit_directory() {
    let violations = scan(&[
        (
            "crates/kithara-storage/src/owner.rs",
            "#[path = \"platform\"] mod target { #[cfg(unix)] mod native; }",
        ),
        (
            "crates/kithara-storage/src/platform/native.rs",
            "fn helper() {}",
        ),
    ]);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn resolves_external_modules_beside_an_example_target_root() {
    let root = "crates/kithara-storage/examples/demo.rs";
    let violations = scan_with_targets(
        &[
            (root, "#[cfg(unix)] mod helper;"),
            (
                "crates/kithara-storage/examples/helper.rs",
                "fn helper() {}",
            ),
        ],
        &[root],
    );
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].key.starts_with(&format!("{root}:")));
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn resolves_external_modules_beside_a_bench_target_root() {
    let root = "crates/kithara-resampler/benches/perf.rs";
    let violations = scan_with_targets(
        &[
            (root, "#[cfg(unix)] mod helper;"),
            (
                "crates/kithara-resampler/benches/helper.rs",
                "fn helper() {}",
            ),
        ],
        &[root],
    );
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].key.starts_with(&format!("{root}:")));
    assert!(violations[0].message.contains("trivial"));
}

#[test]
fn resolves_external_modules_beside_a_build_script_target_root() {
    let root = "crates/kithara-storage/build.rs";
    let violations = scan_with_targets(
        &[
            (root, "#[cfg(unix)] mod helper;"),
            ("crates/kithara-storage/helper.rs", "fn helper() {}"),
        ],
        &[root],
    );
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].key.starts_with(&format!("{root}:")));
    assert!(violations[0].message.contains("trivial"));
}
