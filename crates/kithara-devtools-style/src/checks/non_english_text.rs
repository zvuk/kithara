use std::path::Path;

use anyhow::Result;
use glob::Pattern;
use kithara_devtools_ratchet::{
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "non_english_text";
}

pub(crate) struct NonEnglishText;

impl Check<crate::config::StyleConfig> for NonEnglishText {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn policy(&self) -> kithara_devtools_ratchet::ScanPolicy {
        kithara_devtools_ratchet::ScanPolicy::Unfiltered
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.non_english_text;
        let excludes = compile_globs(&cfg.exclude_paths);
        let mut violations = Vec::new();
        for path in ctx.scan.text_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            if path_excluded(&excludes, &rel) {
                continue;
            }
            let Some(src) = ctx.scan.source(path) else {
                continue;
            };
            violations.extend(scan_lines(&rel, &src, cfg.excerpt_chars));
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

fn path_excluded(patterns: &[Pattern], rel: &str) -> bool {
    matches_any(patterns, Path::new(rel))
}

#[cfg(test)]
fn scan_content(cfg: &crate::config::NonEnglishTextConfig, rel: &str, src: &str) -> Vec<Violation> {
    let excludes = compile_globs(&cfg.exclude_paths);
    if path_excluded(&excludes, rel) {
        return Vec::new();
    }
    scan_lines(rel, src, cfg.excerpt_chars)
}

fn scan_lines(rel: &str, src: &str, excerpt_chars: usize) -> Vec<Violation> {
    src.lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            if !line.chars().any(is_cyrillic) {
                return None;
            }
            let line_no = idx + 1;
            Some(Violation::deny(
                consts::ID,
                format!("{rel}:{line_no}"),
                format!(
                    "Cyrillic text is not allowed in tracked text files at line {line_no}: {}",
                    excerpt(line, excerpt_chars)
                ),
            ))
        })
        .collect()
}

fn is_cyrillic(ch: char) -> bool {
    ('\u{0400}'..='\u{052F}').contains(&ch)
}

fn excerpt(line: &str, limit: usize) -> String {
    let trimmed = line.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx == limit {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use kithara_devtools_ratchet::violation::Severity;

    use super::*;
    use crate::config::NonEnglishTextConfig;

    fn cyrillic_sample() -> &'static str {
        "\u{043F}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}"
    }

    #[test]
    fn detects_cyrillic_and_reports_line() {
        let src = format!("alpha\n// {}\nomega\n", cyrillic_sample());
        let violations = scan_content(
            &NonEnglishTextConfig::default(),
            "crates/demo/src/lib.rs",
            &src,
        );

        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].severity, Severity::Deny);
        assert_eq!(violations[0].key, "crates/demo/src/lib.rs:2");
        assert!(violations[0].message.contains("line 2"));
        assert!(violations[0].message.contains(cyrillic_sample()));
    }

    #[test]
    fn reports_each_matching_line_once() {
        let src = format!("{}\nlatin\n{}\n", cyrillic_sample(), "\u{052F}");
        let violations = scan_content(&NonEnglishTextConfig::default(), "docs/reference.md", &src);

        let keys: Vec<&str> = violations.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, ["docs/reference.md:1", "docs/reference.md:3"]);
    }

    #[test]
    fn excludes_configured_paths() {
        let cfg = NonEnglishTextConfig {
            exclude_paths: vec!["docs/plans/**".to_string()],
            ..NonEnglishTextConfig::default()
        };
        let src = format!("{}\n", cyrillic_sample());
        let violations = scan_content(&cfg, "docs/plans/local.md", &src);

        assert!(violations.is_empty());
    }
}
