use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use kithara_devtools_ratchet::thresholds::Thresholds;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(transparent)]
pub(crate) struct StyleConfig {
    pub(crate) thresholds: ThresholdsConfig,
}

impl kithara_devtools_ratchet::CheckConfig for StyleConfig {}

impl StyleConfig {
    pub(crate) fn load_with_thresholds(
        _dir: &Path,
        thresholds: &Thresholds,
        built_ins: &[&str],
    ) -> Result<Self> {
        Ok(Self {
            thresholds: thresholds.built_ins(built_ins)?,
        })
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ThresholdsConfig {
    #[serde(default)]
    pub(crate) comment_hygiene: CommentHygieneConfig,
    #[serde(default)]
    pub(crate) dead_doc_refs: DeadDocRefsConfig,
    #[serde(default)]
    pub(crate) doc_examples: DocExamplesConfig,
    #[serde(default)]
    pub(crate) doc_size: DocSizeConfig,
    #[serde(default)]
    pub(crate) doc_staleness: DocStalenessConfig,
    #[serde(default)]
    pub(crate) doc_ste: DocSteConfig,
    #[serde(default)]
    pub(crate) non_english_text: NonEnglishTextConfig,
    #[serde(default)]
    pub(crate) qualified_path_depth: QualifiedPathDepthConfig,
    #[serde(default)]
    pub(crate) readme_shape: ReadmeShapeConfig,
    #[serde(default)]
    pub(crate) struct_field_order: StructFieldOrderConfig,
    #[serde(default)]
    pub(crate) struct_init_order: StructInitOrderConfig,
    #[serde(default)]
    pub(crate) trait_item_order: TraitItemOrderConfig,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct QualifiedPathDepthConfig {
    #[serde(default = "default_qualified_path_excludes")]
    pub(crate) exclude_paths: Vec<String>,
    #[serde(default = "default_exempt_roots")]
    pub(crate) exempt_roots: Vec<String>,
    #[serde(default = "default_qualified_path_includes")]
    pub(crate) include_paths: Vec<String>,
    #[serde(default = "default_max_segments")]
    pub(crate) max_segments: usize,
}

impl Default for QualifiedPathDepthConfig {
    fn default() -> Self {
        Self {
            exempt_roots: default_exempt_roots(),
            exclude_paths: default_qualified_path_excludes(),
            include_paths: default_qualified_path_includes(),
            max_segments: default_max_segments(),
        }
    }
}

fn default_exempt_roots() -> Vec<String> {
    ["self", "super", "crate", "std", "tokio"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_qualified_path_excludes() -> Vec<String> {
    [
        "**/tests/**",
        "**/test_*.rs",
        "**/*_test.rs",
        "**/*_tests.rs",
        "**/tests.rs",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

fn default_qualified_path_includes() -> Vec<String> {
    ["crates/**/*.rs", "tests/**/*.rs"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

const fn default_max_segments() -> usize {
    2
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StructFieldOrderConfig {
    #[serde(default = "default_field_order_enabled")]
    pub(crate) enabled: bool,
    #[serde(default = "default_exempt_attrs")]
    pub(crate) exempt_attrs: Vec<String>,
    #[serde(default = "default_exempt_derives")]
    pub(crate) exempt_derives: Vec<String>,
    /// Tokens: `pub`, `pub(crate)`, `pub(super)`, `pub(in)`, `private`.
    #[serde(default = "default_visibility_order")]
    pub(crate) visibility_order: Vec<String>,
}

impl Default for StructFieldOrderConfig {
    fn default() -> Self {
        Self {
            enabled: default_field_order_enabled(),
            visibility_order: default_visibility_order(),
            exempt_attrs: default_exempt_attrs(),
            exempt_derives: default_exempt_derives(),
        }
    }
}

const fn default_field_order_enabled() -> bool {
    true
}

fn default_visibility_order() -> Vec<String> {
    ["pub", "pub(crate)", "pub(super)", "pub(in)", "private"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_exempt_attrs() -> Vec<String> {
    ["repr"].iter().map(|s| (*s).to_string()).collect()
}

fn default_exempt_derives() -> Vec<String> {
    vec!["uniffi::Record".to_owned()]
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TraitItemOrderConfig {
    /// Any combination of `trait`, `impl_inherent`, `impl_trait`.
    #[serde(default = "default_trait_apply_to")]
    pub(crate) apply_to: Vec<String>,
    /// Tokens: `type`, `const`, `fn`, `macro`.
    #[serde(default = "default_trait_kind_order")]
    pub(crate) kind_order: Vec<String>,
    #[serde(default = "default_priority_fn_names")]
    pub(crate) priority_fn_names: Vec<String>,
}

impl Default for TraitItemOrderConfig {
    fn default() -> Self {
        Self {
            kind_order: default_trait_kind_order(),
            apply_to: default_trait_apply_to(),
            priority_fn_names: default_priority_fn_names(),
        }
    }
}

fn default_trait_kind_order() -> Vec<String> {
    ["type", "const", "fn", "macro"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_trait_apply_to() -> Vec<String> {
    ["trait", "impl_inherent", "impl_trait"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_priority_fn_names() -> Vec<String> {
    ["new"].iter().map(|s| (*s).to_string()).collect()
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StructInitOrderConfig {
    #[serde(default = "default_shorthand_first")]
    pub(crate) shorthand_first: bool,
    #[serde(default = "default_max_fix_passes")]
    pub(crate) max_fix_passes: usize,
}

impl Default for StructInitOrderConfig {
    fn default() -> Self {
        Self {
            shorthand_first: default_shorthand_first(),
            max_fix_passes: default_max_fix_passes(),
        }
    }
}

const fn default_shorthand_first() -> bool {
    true
}

const fn default_max_fix_passes() -> usize {
    8
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CommentHygieneConfig {
    /// Case-sensitive prefixes keeping inline `//` comments (machine markup only).
    #[serde(default = "default_allowed_inline_markers")]
    pub(crate) allowed_inline_markers: Vec<String>,
    #[serde(default = "default_exclude_paths")]
    pub(crate) exclude_paths: Vec<String>,
    /// Prose markers removed instead of promoted to `///`.
    #[serde(default = "default_prose_markers")]
    pub(crate) prose_markers: Vec<String>,
    /// Max prose lines per doc block (fenced code excluded).
    #[serde(default = "default_doc_block_max_lines")]
    pub(crate) doc_block_max_lines: usize,
    /// Max consecutive lines for an allowed inline `//` block.
    #[serde(default = "default_inline_max_lines")]
    pub(crate) inline_max_lines: usize,
}

impl Default for CommentHygieneConfig {
    fn default() -> Self {
        Self {
            inline_max_lines: default_inline_max_lines(),
            doc_block_max_lines: default_doc_block_max_lines(),
            allowed_inline_markers: default_allowed_inline_markers(),
            exclude_paths: default_exclude_paths(),
            prose_markers: default_prose_markers(),
        }
    }
}

const fn default_inline_max_lines() -> usize {
    4
}

const fn default_doc_block_max_lines() -> usize {
    12
}

fn default_allowed_inline_markers() -> Vec<String> {
    ["SAFETY:", "ast-grep-ignore:", "xtask-lint-ignore:"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_exclude_paths() -> Vec<String> {
    ["**/build.rs", "**/tests/**/fixtures/**"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_prose_markers() -> Vec<String> {
    ["WHY:", "NOTE:", "TODO:", "FIXME:", "XXX:", "HACK:"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DocExamplesConfig {
    #[serde(default)]
    pub(crate) exclude_paths: Vec<String>,
    #[serde(default = "default_doc_examples_include_globs")]
    pub(crate) include_globs: Vec<String>,
}

impl Default for DocExamplesConfig {
    fn default() -> Self {
        Self {
            exclude_paths: Vec::new(),
            include_globs: default_doc_examples_include_globs(),
        }
    }
}

fn default_doc_examples_include_globs() -> Vec<String> {
    ["crates/**/*.md", "docs/guides/**/*.md"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DocSizeConfig {
    #[serde(default)]
    pub(crate) exclude_paths: Vec<String>,
    #[serde(default)]
    pub(crate) limits: Vec<DocSizeLimit>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DocStalenessConfig {
    #[serde(default)]
    pub(crate) allow_terms: Vec<String>,
    #[serde(default)]
    pub(crate) exclude_paths: Vec<String>,
    #[serde(default)]
    pub(crate) include_globs: Vec<String>,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DocSteConfig {
    #[serde(default)]
    pub(crate) banned_terms: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) exclude_paths: Vec<String>,
    #[serde(default)]
    pub(crate) include_globs: Vec<String>,
    #[serde(default)]
    pub(crate) forbid_non_ascii_punctuation: bool,
    #[serde(default)]
    pub(crate) max_paragraph_sentences: usize,
    #[serde(default)]
    pub(crate) max_procedural_sentence_words: usize,
    #[serde(default)]
    pub(crate) max_sentence_words: usize,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocSizeLimit {
    pub(crate) globs: Vec<String>,
    pub(crate) deny: usize,
    pub(crate) warn: usize,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct NonEnglishTextConfig {
    #[serde(default = "default_non_english_exclude_paths")]
    pub(crate) exclude_paths: Vec<String>,
    #[serde(default = "default_excerpt_chars")]
    pub(crate) excerpt_chars: usize,
}

impl Default for NonEnglishTextConfig {
    fn default() -> Self {
        Self {
            exclude_paths: default_non_english_exclude_paths(),
            excerpt_chars: default_excerpt_chars(),
        }
    }
}

fn default_non_english_exclude_paths() -> Vec<String> {
    default_tracked_text_exclude_paths()
}

const fn default_excerpt_chars() -> usize {
    120
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReadmeShapeConfig {
    pub(crate) exclude_paths: Vec<String>,
    pub(crate) include_globs: Vec<String>,
    pub(crate) sections: Vec<String>,
    pub(crate) header_marker: Option<String>,
    pub(crate) registry_badges: bool,
    pub(crate) license_badge: bool,
    pub(crate) portable_header: bool,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DeadDocRefsConfig {
    #[serde(default)]
    pub(crate) allow_targets: Vec<String>,
    #[serde(default = "default_dead_doc_refs_exclude_paths")]
    pub(crate) exclude_paths: Vec<String>,
}

impl Default for DeadDocRefsConfig {
    fn default() -> Self {
        Self {
            exclude_paths: default_dead_doc_refs_exclude_paths(),
            allow_targets: Vec::new(),
        }
    }
}

fn default_dead_doc_refs_exclude_paths() -> Vec<String> {
    let mut paths = default_tracked_text_exclude_paths();
    paths.push("**/kithara-devtools-style/src/checks/*.rs".to_string());
    paths
}

fn default_tracked_text_exclude_paths() -> Vec<String> {
    [
        "assets/**",
        "**/assets/**",
        "fonts/**",
        "**/fonts/**",
        "models/**",
        "**/models/**",
        "fixtures/**",
        "**/fixtures/**",
        "target/**",
        "**/target/**",
        "docs/plans/**",
        "docs/specs/**",
        "android/gradle/wrapper/**",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use kithara_devtools_ratchet::walker::{compile_globs, matches_any};

    use super::*;

    #[test]
    fn the_moved_style_defaults_match_the_constants_they_replace() {
        let thresholds = ThresholdsConfig::default();

        assert_eq!(
            thresholds.comment_hygiene.prose_markers,
            ["WHY:", "NOTE:", "TODO:", "FIXME:", "XXX:", "HACK:"]
        );
        assert_eq!(thresholds.non_english_text.excerpt_chars, 120);
        assert_eq!(thresholds.struct_init_order.max_fix_passes, 8);
    }

    #[test]
    fn a_partly_configured_check_keeps_the_keys_it_left_alone() {
        let thresholds: ThresholdsConfig = toml::from_str(
            r#"
[comment_hygiene]
inline_max_lines = 5

[non_english_text]
exclude_paths = ["docs/local/"]

[struct_init_order]
shorthand_first = false
"#,
        )
        .expect("a partial style document");

        assert_eq!(thresholds.comment_hygiene.inline_max_lines, 5);
        assert_eq!(
            thresholds.comment_hygiene.prose_markers,
            ["WHY:", "NOTE:", "TODO:", "FIXME:", "XXX:", "HACK:"]
        );
        assert_eq!(thresholds.non_english_text.excerpt_chars, 120);
        assert!(!thresholds.struct_init_order.shorthand_first);
        assert_eq!(thresholds.struct_init_order.max_fix_passes, 8);
    }

    fn workspace_thresholds() -> ThresholdsConfig {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../.config/style/thresholds.toml");
        let text = std::fs::read_to_string(&path).expect("read style thresholds");
        toml::from_str(&text).expect("parse style thresholds")
    }

    #[test]
    fn workspace_style_policy_reports_field_order_and_caps_doc_prose_at_a_dozen() {
        let thresholds = workspace_thresholds();
        assert!(thresholds.struct_field_order.enabled);
        assert_eq!(thresholds.comment_hygiene.doc_block_max_lines, 12);
        assert_eq!(thresholds.comment_hygiene.inline_max_lines, 4);
    }

    #[test]
    fn kithara_doc_ste_policy_is_explicit() {
        let ste = workspace_thresholds().doc_ste;
        assert!(ste.forbid_non_ascii_punctuation);
        assert_eq!(ste.max_sentence_words, 25);
        assert_eq!(ste.max_procedural_sentence_words, 20);
        assert_eq!(ste.max_paragraph_sentences, 6);
        assert!(ste.include_globs.iter().any(|glob| glob == "**/*.rs"));
        assert_eq!(ste.banned_terms["verify"], "check");
        assert_eq!(ste.banned_terms["e.g."], "for example");
        assert_eq!(ste.banned_terms["don't"], "do not");

        let includes = compile_globs(&ste.include_globs);
        let excludes = compile_globs(&ste.exclude_paths);
        for path in [
            "crates/kithara-test-fixtures/src/fixtures/unit/limiter.rs",
            "crates/kithara-devtools-style/src/checks/doc_ste/tests.rs",
        ] {
            assert!(matches_any(&includes, Path::new(path)), "missing {path}");
            assert!(!matches_any(&excludes, Path::new(path)), "excluded {path}");
        }
    }

    #[test]
    fn doc_ste_defaults_disabled_and_parses_partial_toml() {
        let default_cfg = ThresholdsConfig::default().doc_ste;
        assert!(default_cfg.include_globs.is_empty());
        assert!(!default_cfg.forbid_non_ascii_punctuation);
        assert_eq!(default_cfg.max_sentence_words, 0);

        let parsed: ThresholdsConfig = toml::from_str(
            r#"
[doc_ste]
include_globs = ["docs/**/*.md"]
max_sentence_words = 25

[doc_ste.banned_terms]
verify = "check"
"#,
        )
        .expect("partial doc_ste document");

        assert_eq!(parsed.doc_ste.include_globs, ["docs/**/*.md"]);
        assert_eq!(parsed.doc_ste.max_sentence_words, 25);
        assert_eq!(parsed.doc_ste.max_procedural_sentence_words, 0);
        assert_eq!(
            parsed
                .doc_ste
                .banned_terms
                .get("verify")
                .map(String::as_str),
            Some("check")
        );
    }
}
