use std::{collections::BTreeMap, fs, path::Path};

use cargo_metadata::MetadataCommand;
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{SharedIndexes, scan::Scan, violation::Severity};

use super::{
    check::{DocSte, compile_banned_terms, scan_content},
    prose::{count_words, sanitize_inline, split_sentences},
};
use crate::{
    checks::{Check as _, Context},
    config::{DocSteConfig, StyleConfig},
};

fn sample_cfg() -> DocSteConfig {
    let banned_terms = BTreeMap::from([
        ("don't".to_owned(), "do not".to_owned()),
        ("e.g.".to_owned(), "for example".to_owned()),
        ("in order to".to_owned(), "to".to_owned()),
        ("provide".to_owned(), "give".to_owned()),
        ("should".to_owned(), "must".to_owned()),
        ("verify".to_owned(), "check".to_owned()),
    ]);
    DocSteConfig {
        banned_terms,
        exclude_paths: vec!["docs/vendor/**".to_owned()],
        forbid_non_ascii_punctuation: true,
        include_globs: vec!["**/*.md".to_owned()],
        max_paragraph_sentences: 6,
        max_procedural_sentence_words: 20,
        max_sentence_words: 25,
    }
}

#[test]
fn inline_html_tags_are_stripped() {
    for (input, expected) in [
        ("Use <b>this</b> now.", "Use this now."),
        ("one<br/>two<br />three", "one two three"),
        (
            "<span title=\"a > b\" data-id='x' hidden>text</span>",
            "text",
        ),
        ("<span class=note>text</span >", "text"),
        ("before<!-- a > b -->after", "before after"),
        ("Use <b><em>nested</em> tags</b>.", "Use nested tags ."),
        (
            "caf\u{e9} <b>na\u{ef}ve</b> prose",
            "caf\u{e9} na\u{ef}ve prose",
        ),
        (
            "caf\u{e9}<B>na\u{ef}ve</B> prose",
            "caf\u{e9} na\u{ef}ve prose",
        ),
    ] {
        assert_eq!(sanitize_inline(input), expected, "{input}");
    }
}

#[test]
fn inline_html_tags_preserve_generics_and_compact_comparisons() {
    for input in [
        "Vec<T>",
        "Vec<u8>",
        "Foo<i32>",
        "Option<String>",
        "Result<T, E>",
        "Map<a, b>",
        "a<b>c",
    ] {
        assert_eq!(sanitize_inline(input), input, "{input}");
    }
    assert_eq!(sanitize_inline("a<b>bold</b>c"), "a bold c");
}

#[test]
fn inline_html_tags_preserve_plain_angle_text() {
    for input in [
        "unfinished <",
        "unfinished <foo",
        "a < b",
        "latency < 10ms",
        "a < b > c",
        "keep <3> and <a+b> expressions",
        "keep <span title=\"unfinished> text",
        "keep <!-- unfinished comment",
    ] {
        assert_eq!(sanitize_inline(input), input, "{input}");
    }
    assert_eq!(
        sanitize_inline("a < b and <b>text</b> remains"),
        "a < b and text remains"
    );
}

fn scan(src: &str) -> Vec<String> {
    let cfg = sample_cfg();
    let terms = compile_banned_terms(&cfg).expect("compile sample banned terms");
    scan_content(&cfg, &terms, "docs/sample.md", src)
        .into_iter()
        .map(|v| {
            assert_eq!(v.severity, Severity::Deny);
            v.key
        })
        .collect()
}

fn run_doc_ste_on_sample(include_globs: Vec<String>) -> Vec<String> {
    let root = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(root.path().join("docs")).expect("docs dir");
    fs::write(root.path().join("docs/sample.md"), "Please verify this.\n").expect("write sample");
    fs::write(root.path().join("lib.rs"), "pub fn fixture() {}\n").expect("write lib");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = \"doc-ste-fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
         [workspace]\n\n[lib]\npath = \"lib.rs\"\n",
    )
    .expect("write manifest");
    let metadata = MetadataCommand::new()
        .manifest_path(root.path().join("Cargo.toml"))
        .no_deps()
        .exec()
        .expect("fixture metadata");
    let mut config = StyleConfig::default();
    config.thresholds.doc_ste = sample_cfg();
    config.thresholds.doc_ste.include_globs = include_globs;
    let scan = Scan::new(root.path()).for_file(Path::new("docs/sample.md"));
    let scope = Scope::new(Vec::new(), Vec::new());
    let indexes = SharedIndexes::default();
    let ctx = Context::new(&config, &metadata, root.path(), &scope, &scan, &indexes);
    DocSte
        .run(&ctx)
        .expect("doc_ste run")
        .into_iter()
        .map(|violation| violation.key)
        .collect()
}

#[test]
fn empty_include_globs_disable_the_check() {
    let check = DocSte;
    assert_eq!(check.id(), "doc_ste");
    assert!(run_doc_ste_on_sample(Vec::new()).is_empty());
    assert_eq!(
        run_doc_ste_on_sample(vec!["**/*.md".to_owned()]),
        ["docs/sample.md:1:term:verify"]
    );
}

#[test]
fn descriptive_sentence_limit_allows_25_and_denies_26_words() {
    let ok = format!("{}.", ["word"; 25].join(" "));
    let bad = format!("{}.", ["word"; 26].join(" "));
    assert!(scan(&ok).is_empty());
    assert_eq!(scan(&bad), ["docs/sample.md:1:sentence:1"]);
}

#[test]
fn ordered_step_limit_allows_20_and_denies_21_words() {
    let ok = format!("1. {}.", ["step"; 20].join(" "));
    let bad = format!("1. {}.", ["step"; 21].join(" "));
    assert!(scan(&ok).is_empty());
    assert_eq!(scan(&bad), ["docs/sample.md:1:sentence:1"]);
}

#[test]
fn paragraph_limit_allows_6_and_denies_7_sentences() {
    let ok = ["Short sentence."; 6].join(" ");
    let bad = ["Short sentence."; 7].join(" ");
    assert!(scan(&ok).is_empty());
    assert_eq!(scan(&bad), ["docs/sample.md:1:paragraph"]);
}

#[test]
fn inline_code_counts_as_one_token_and_skips_term_and_ascii_rules() {
    let text = "Run `verify this \u{2014} don't e.g. long code span` now.";
    assert_eq!(sanitize_inline(text), "Run CODE now.");
    assert_eq!(count_words(&sanitize_inline(text)), 3);
    assert!(scan(text).is_empty());
}

#[test]
fn skips_frontmatter_fences_comments_and_indented_code() {
    let src = "\
---
title: Please verify this
---

<!-- verify this \u{2014} ignored -->

```sh
# verify this don't e.g.
```

    verify this don't e.g.

Run the check.
";
    assert!(scan(src).is_empty());
}

#[test]
fn checks_markdown_and_html_table_cells_separately() {
    let md = "| One | Two |\n| --- | --- |\n| Run this check. | Verify this row. |\n";
    assert_eq!(scan(md), ["docs/sample.md:3:term:verify"]);

    let html = "<table>\n<tr><th>Name</th><th>Role</th></tr>\n<tr><td>`verify`</td><td>Use <b>this</b></td></tr>\n</table>\n";
    assert!(scan(html).is_empty());
}

#[test]
fn keeps_decimals_filenames_and_urls_inside_one_sentence() {
    let text = "Use Cargo.toml with Rust 1.95 and docs.rs at https://example.com/a.b today.";
    let sanitized = sanitize_inline(text);
    let sentences = split_sentences(&sanitized);
    assert_eq!(sentences.len(), 1);
    assert!(scan(text).is_empty());
}

#[test]
fn matches_contractions_abbreviations_phrases_and_word_boundaries() {
    let src = "Don't use e.g. flags in order to provide help.\nA provider uses should_panic.\n";
    assert_eq!(
        scan(src),
        [
            "docs/sample.md:1:term:don't",
            "docs/sample.md:1:term:e.g.",
            "docs/sample.md:1:term:in order to",
            "docs/sample.md:1:term:provide",
        ]
    );
}

#[test]
fn detects_non_ascii_punctuation() {
    let src = "Alpha \u{2014} beta.\n";
    assert_eq!(scan(src), ["docs/sample.md:1:ascii"]);
}

fn scan_as(rel: &str, src: &str) -> Vec<String> {
    let cfg = sample_cfg();
    let terms = compile_banned_terms(&cfg).expect("compile sample banned terms");
    scan_content(&cfg, &terms, rel, src)
        .into_iter()
        .map(|v| v.key)
        .collect()
}

#[test]
fn checks_rust_doc_comments_and_ignores_code_and_raw_strings() {
    let src = r##"//! Module doc should stay short.
/// Verify this line.
///
/// [`Foo`]: crate::Foo
///
/// ```
/// // verify ignored in fence
/// ```
fn demo() {
    let raw = r#"
/// verify ignored inside raw string
"#;
    let _ = raw;
}
"##;
    assert_eq!(
        scan_as("crates/demo/src/lib.rs", src),
        [
            "crates/demo/src/lib.rs:1:term:should",
            "crates/demo/src/lib.rs:2:term:verify",
        ]
    );
}

#[test]
fn checks_rust_doc_reference_links_without_merging_paragraphs() {
    let src = "\
/// First sentence. Second sentence. Third sentence. Fourth sentence.
/// [`Bar`]: crate::Bar
/// Fifth sentence. Sixth sentence. Seventh sentence. Eighth sentence.
pub struct Bar;
";
    assert!(scan_as("crates/demo/src/bar.rs", src).is_empty());
    let merged = "\
/// First sentence. Second sentence. Third sentence. Fourth sentence. \
Fifth sentence. Sixth sentence. Seventh sentence. Eighth sentence.
pub struct Bar;
";
    assert_eq!(
        scan_as("crates/demo/src/bar.rs", merged),
        ["crates/demo/src/bar.rs:1:paragraph"]
    );
}

#[test]
fn checks_swift_and_kotlin_doc_comments_with_tags() {
    let swift =
        "/// Verify playback.\n/// - Parameter rate: Don't pass zero.\nfunc play(rate: Float) {}\n";
    assert_eq!(
        scan_as("apple/Sources/Player.swift", swift),
        [
            "apple/Sources/Player.swift:1:term:verify",
            "apple/Sources/Player.swift:2:term:don't",
        ]
    );

    let kotlin = "/**\n * Verify state.\n * @param id Provide one id.\n * @return Alpha \u{2014} beta.\n */\nfun load(id: String) {}\n";
    assert_eq!(
        scan_as("android/src/Player.kt", kotlin),
        [
            "android/src/Player.kt:2:term:verify",
            "android/src/Player.kt:3:term:provide",
            "android/src/Player.kt:4:ascii",
        ]
    );
}

#[test]
fn detects_glued_backticks_and_allows_english_suffixes() {
    let bad = "Stay on`current`.\n\nMaps ->`Foo`.\n\nCall `bar`baz.\n";
    assert_eq!(
        scan(bad),
        [
            "docs/sample.md:1:backtick",
            "docs/sample.md:3:backtick",
            "docs/sample.md:5:backtick",
        ]
    );
    let ok = "Two `fn`s and one `#[ignore]`d test.\nUse ``KitharaPlayer/error``.\n";
    assert!(scan(ok).is_empty());
}

#[test]
fn checks_rust_inline_comments_and_skips_safety_markers() {
    let src = "\
fn demo() {
    // Verify this \u{2014} now.
    // SAFETY: verify pointer \u{2014} valid.
    // SPDX-License-Identifier: MIT
    let _ = \"// verify \u{2014} inside string\";
}
";
    assert_eq!(
        scan_as("crates/demo/src/lib.rs", src),
        [
            "crates/demo/src/lib.rs:2:inline_ascii",
            "crates/demo/src/lib.rs:2:inline_term:verify",
        ]
    );
}

#[test]
fn checks_kdoc_after_kotlin_character_literals() {
    for literal in [r#"'"'"#, r"'\''", r"'\\'", r"'\u0022'", "'\u{e9}'"] {
        let src = format!("val quote = {literal}\n/** Verify state. */\nfun load() {{}}\n");
        for path in ["android/src/Player.kt", "android/src/player.kts"] {
            assert_eq!(
                scan_as(path, &src),
                [format!("{path}:2:term:verify")],
                "{literal}"
            );
        }
    }
}

#[test]
fn checks_kdoc_after_kotlin_escaped_identifiers() {
    let src = "fun `don't crash`() {}\n/** Verify state. */\nfun load() {}\n";
    for path in ["android/src/Player.kt", "android/src/player.kts"] {
        assert_eq!(scan_as(path, src), [format!("{path}:2:term:verify")]);
    }
}

#[test]
fn checks_swift_docs_after_regex_with_backtick() {
    let src = "let pattern = #/`/#\n/// Verify state.\nfunc load() {}\n";
    assert_eq!(
        scan_as("apple/Sources/Player.swift", src),
        ["apple/Sources/Player.swift:2:term:verify"]
    );
}

#[test]
fn checks_rust_docs_after_escaped_byte_quote_in_matches() {
    let src = r#"fn quote(first: u8) -> bool {
    matches!(first, b'\'' | b'"')
}
/// Verify the quote.
fn after() {}
"#;
    assert_eq!(
        scan_as("crates/demo/src/lib.rs", src),
        ["crates/demo/src/lib.rs:4:term:verify"]
    );
}

#[test]
fn checks_rust_docs_after_escaped_chars_and_lifetimes() {
    let src = r#"fn demo<'a>(x: &'a str) -> &'a str {
    let _ = '\\';
    let _ = '\'';
    let _ = '\u{0022}';
    let _ = b'\'';
    x
}
/// Verify lifetimes and chars.
"#;
    assert_eq!(
        scan_as("crates/demo/src/lib.rs", src),
        ["crates/demo/src/lib.rs:8:term:verify"]
    );
}

#[test]
fn rust_string_with_char_literal_text_does_not_desync() {
    let src = r#"fn demo() {
    let quote = "looks like '\\'' and 'x' here";
}
/// Verify the string.
"#;
    assert_eq!(
        scan_as("crates/demo/src/lib.rs", src),
        ["crates/demo/src/lib.rs:4:term:verify"]
    );
}

#[test]
fn unclosed_mobile_doc_ending_in_wide_utf8_is_checked() {
    for (label, tail) in [("three", "\u{20ac}"), ("four", "\u{1f600}")] {
        let src = format!("/** Verify state. {tail}");
        assert_eq!(
            scan_as("android/src/Player.kt", &src),
            ["android/src/Player.kt:1:term:verify"],
            "{label}"
        );
    }
}

#[test]
fn nested_mobile_block_docs_keep_inner_text_and_skip_strings() {
    let src = "/** Verify /* nested don't */ state should hold. */\nval note = \"verify this\"\n";
    for path in ["android/src/Player.kt", "apple/Sources/Player.swift"] {
        let keys = scan_as(path, src);
        assert_eq!(
            keys,
            [
                format!("{path}:1:term:don't"),
                format!("{path}:1:term:should"),
                format!("{path}:1:term:verify"),
            ],
            "{path}"
        );
        assert!(
            keys.iter().all(|key| !key.contains(":2:")),
            "string after the comment must stay out of prose: {keys:?}"
        );
    }
}
