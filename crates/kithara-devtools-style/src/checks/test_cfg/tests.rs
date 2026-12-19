use kithara_devtools_ratchet::ScanPolicy;

use super::{
    super::Check,
    TestCfg,
    source::{inspect, rewrite},
};

#[test]
fn detects_whole_attribute_stacks_in_either_order() {
    for source in [
        "#[cfg(unix)] #[kithara::test] fn check() {}",
        "#[kithara::test(native)] #[cfg(windows)] fn check() {}",
        "#[cfg(feature = \"x\")] /* reason */ #[should_panic] #[kithara::test] fn check() {}",
        "#[cfg(all(unix, not(miri),))] #[kithara::test] fn trailing() {}",
        "#[cfg(all(unix, not(miri)))] #[case::one(1)] fn check() {}",
        "mod nested { #[cfg(unix)] #[kithara::test] fn check() {} }",
        "macro_rules! checks { () => { #[cfg(unix)] #[kithara::test] fn $name() {} }; }",
    ] {
        assert_eq!(inspect(source).len(), 1, "{source}");
    }
}

#[test]
fn accepts_native_options_and_unrelated_gates() {
    for source in [
        "#[kithara::test(cfg(unix), feature = \"x\")] fn check() {}",
        "#[kithara::test] #[case::one(1; cfg(unix))] fn check(#[case] n: u8) {}",
        "#[cfg(unix)] fn helper() {} #[kithara::test] fn check() {}",
        "#[cfg(test)] mod tests { #[kithara::test] fn check() {} }",
        "#[cfg_attr(unix, ignore)] #[kithara::test] fn check() {}",
        "#[cfg(unix)] #[test] fn check() {}",
        "const SOURCE: &str = r#\"#[cfg(unix)] #[kithara::test]\"#;",
        "// #[cfg(unix)]\n#[kithara::test] fn check() {}",
        "#[cfg(unix)] struct Case;",
        "#[cfg(flash)] #[kithara::test] fn custom_flag() {}",
        "#[cfg(all(unix, apple))] #[kithara::test] fn custom_flag() {}",
        "#[cfg(version(\"1.90\"))] #[kithara::test] fn version_gate() {}",
        "#[cfg(feature = \"encoded\")] #[kithara::asset(ext = \"wav\")] #[case::default()] fn asset() {}",
    ] {
        assert!(inspect(source).is_empty(), "{source}");
    }
}

#[test]
fn fixes_without_changing_case_scope_or_existing_options() {
    for (source, expected) in [
        (
            "#[cfg(unix)]\n#[kithara::test]\nfn check() {}",
            "#[kithara::test(cfg(unix))]\nfn check() {}",
        ),
        (
            "#[kithara::test(native)] #[cfg(windows)] fn check() {}",
            "#[kithara::test(native, cfg(windows))] fn check() {}",
        ),
        (
            "#[cfg(unix)] #[cfg(feature = \"x\")] #[kithara::test(native,)] fn check() {}",
            "#[kithara::test(native,cfg(all(unix, feature = \"x\")))] fn check() {}",
        ),
        (
            "#[cfg(unix)] #[kithara::test(cfg(not(miri)))] fn check() {}",
            "#[kithara::test(cfg(all(not(miri), unix)))] fn check() {}",
        ),
        (
            "#[cfg(unix)] // reason\n#[kithara::test] #[case::one(1)] #[case::two(2)] fn check() {}",
            "// reason\n#[kithara::test(cfg(unix))] #[case::one(1)] #[case::two(2)] fn check() {}",
        ),
        (
            "#[cfg(unix)] #[case::one(1)] fn template() {}",
            "#[cfg(unix)] #[case::one(1)] fn template() {}",
        ),
    ] {
        let fixed = rewrite(source, &inspect(source));
        assert_eq!(fixed, expected);
        assert_eq!(rewrite(&fixed, &inspect(&fixed)), fixed);
    }
}

#[test]
fn scans_tests_and_tooling() {
    assert_eq!(TestCfg.policy(), ScanPolicy::WorkspaceSources);
}
