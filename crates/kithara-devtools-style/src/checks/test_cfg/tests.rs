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
        "#[cfg(all(unix, not(miri)))] #[kithara::test] #[case::one(1)] fn check() {}",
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
            "# /* issue #42 */ [cfg(unix)] #[kithara::test] fn check() {}",
            "#[kithara::test(cfg(unix))] fn check() {}",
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

#[test]
fn skips_macro_matchers_and_fixes_only_expansion_bodies() {
    let matcher = "macro_rules! m { (#[cfg(unix)] #[kithara::test] $item:item) => { $item }; }";
    assert!(inspect(matcher).is_empty());
    assert_eq!(rewrite(matcher, &inspect(matcher)), matcher);
    for (open, close) in [("{", "}"), ("(", ")"), ("[", "]")] {
        let source = format!(
            "macro_rules! m {open} (#[cfg(unix)] #[kithara::test] $item:item) => {{ $item }}; () => {{ #[cfg(windows)] #[kithara::test] fn check() {{}} }}; {close}"
        );
        let findings = inspect(&source);
        assert_eq!(findings.len(), 1, "{source}");
        let fixed = rewrite(&source, &findings);
        assert_eq!(
            fixed,
            source.replace(
                "#[cfg(windows)] #[kithara::test]",
                "#[kithara::test(cfg(windows))]"
            )
        );
        assert!(inspect(&fixed).is_empty());
    }
}

#[test]
fn leaves_macro_inputs_opaque_and_fixes_adjacent_tests() {
    let input = "#[cfg(unix)] #[kithara::test] fn check() {}";
    for invocation in [
        format!("m!({input});"),
        format!("const TEXT: &str = stringify!({input});"),
        format!("crate::nested::m! {{ {input} }}"),
        format!("::other::m![{{ ({input}) }}];"),
        format!("outer!(stringify!({input}));"),
        format!("macro_rules! wrap {{ () => {{ $crate::m!({input}); }} }}"),
        format!("macro_rules! wrap {{ ($($p:ident)::+) => {{ $($p)::+!({input}); }} }}"),
    ] {
        let source = format!("{invocation}\n{input}");
        let findings = inspect(&source);
        assert_eq!(findings.len(), 1, "{source}");
        assert_eq!(
            rewrite(&source, &findings),
            format!("{invocation}\n#[kithara::test(cfg(unix))] fn check() {{}}")
        );
    }
}

#[test]
fn leaves_repeated_test_options_unchanged() {
    for options in ["$($f),*", "$($f,)*", "cfg(all($($f),*))"] {
        let source = format!(
            "macro_rules! checks {{
                ($name:ident $(, $f:ident)*) => {{
                    #[cfg(unix)] #[kithara::test({options})] fn $name() {{}}
                }};
            }}
            checks!(empty);
            checks!(flags, native, serial);"
        );
        let findings = inspect(&source);
        assert_eq!(findings.len(), 1, "{source}");
        assert_eq!(rewrite(&source, &findings), source);
    }
}

#[test]
fn fixes_static_options_inside_repeated_test_items() {
    let source = "macro_rules! checks {
        ($($name:ident),*) => {
            $(#[cfg(unix)] #[kithara::test(native)] fn $name() {})*
        };
    }";
    let fixed = rewrite(source, &inspect(source));
    assert_eq!(
        fixed,
        source.replace(
            "#[cfg(unix)] #[kithara::test(native)]",
            "#[kithara::test(native, cfg(unix))]"
        )
    );
    assert!(inspect(&fixed).is_empty());
}

#[test]
fn uses_argument_tokens_for_commas_after_comments() -> syn::Result<()> {
    for (args, expected) in [
        ("native, /* reason */", "native, /* reason */cfg(unix)"),
        ("native, // reason\n", "native, // reason\ncfg(unix)"),
        ("/* reason */", "/* reason */cfg(unix)"),
        ("native /* reason */", "native /* reason */, cfg(unix)"),
    ] {
        let source = format!("#[cfg(unix)] #[kithara::test({args})] fn check() {{}}");
        let fixed = rewrite(&source, &inspect(&source));
        assert_eq!(
            fixed,
            format!("#[kithara::test({expected})] fn check() {{}}")
        );
        let function = syn::parse_str::<syn::ItemFn>(&fixed)?;
        let syn::Meta::List(attribute) = &function
            .attrs
            .first()
            .expect("rewritten test attribute")
            .meta
        else {
            panic!("expected harness arguments");
        };
        let _ = attribute.parse_args::<kithara_test_args::TestArgs>()?;
        assert!(inspect(&fixed).is_empty());
    }
    Ok(())
}

#[test]
fn requires_the_kithara_test_owner_for_case_stacks() {
    for source in [
        "#[cfg(unix)] #[rstest] #[case(1)] fn check(#[case] n: u8) {}",
        "#[rstest::rstest] #[case::one(1)] #[cfg(unix)] fn check(#[case] n: u8) {}",
        "#[cfg(unix)] #[case::one(1)] fn template() {}",
        "#[cfg(unix)] #[kithara::asset(ext = \"wav\")] #[case::one(1)] fn asset() {}",
    ] {
        assert!(inspect(source).is_empty(), "{source}");
        assert_eq!(rewrite(source, &inspect(source)), source);
    }
    let source = "#[cfg(unix)] #[case::one(1)] #[kithara::test] fn check(#[case] n: u8) {}";
    assert_eq!(inspect(source).len(), 1);
    assert_eq!(
        rewrite(source, &inspect(source)),
        "#[case::one(1)] #[kithara::test(cfg(unix))] fn check(#[case] n: u8) {}"
    );
}
