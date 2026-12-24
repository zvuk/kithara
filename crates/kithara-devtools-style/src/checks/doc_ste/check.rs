use std::{collections::BTreeSet, path::Path};

use anyhow::{Context as _, Result};
use kithara_devtools_ratchet::{
    ScanPolicy,
    violation::Violation,
    walker::{compile_globs, matches_any},
};
use regex::Regex;

use super::prose::{ProseUnit, UnitKind, count_words, extract_for_check, split_sentences};
use crate::{
    checks::{Check, Context, runner},
    config::DocSteConfig,
};

pub(crate) mod consts {
    pub(crate) const ID: &str = "doc_ste";
}

pub(crate) struct DocSte;

impl Check<crate::config::StyleConfig> for DocSte {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::Unfiltered
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.doc_ste;
        if cfg.include_globs.is_empty() {
            return Ok(Vec::new());
        }
        let includes = compile_globs(&cfg.include_globs);
        let excludes = compile_globs(&cfg.exclude_paths);
        let compiled_terms = compile_banned_terms(cfg)?;
        runner::run_text_files(ctx, |_path, rel, src, out| {
            let path = Path::new(rel);
            if !matches_any(&includes, path) || matches_any(&excludes, path) {
                return Ok(());
            }
            out.extend(scan_content(cfg, &compiled_terms, rel, src));
            Ok(())
        })
    }
}

pub(super) struct CompiledTerm {
    pub(super) pattern: Regex,
    pub(super) replacement: String,
    pub(super) term: String,
}

pub(super) fn compile_banned_terms(cfg: &DocSteConfig) -> Result<Vec<CompiledTerm>> {
    cfg.banned_terms
        .iter()
        .map(|(term, replacement)| {
            let escaped = regex::escape(term);
            let boundary = if term.ends_with('.') {
                "[^A-Za-z0-9_]"
            } else {
                "[^A-Za-z0-9_']"
            };
            let source = format!("(?i)(?:^|{boundary})({escaped})(?:$|{boundary})");
            let pattern = Regex::new(&source)
                .with_context(|| format!("compile doc_ste banned_terms regex for `{term}`"))?;
            Ok(CompiledTerm {
                pattern,
                replacement: replacement.clone(),
                term: term.clone(),
            })
        })
        .collect()
}

pub(super) fn scan_content(
    cfg: &DocSteConfig,
    terms: &[CompiledTerm],
    rel: &str,
    src: &str,
) -> Vec<Violation> {
    let mut seen = BTreeSet::new();
    let mut violations = Vec::new();
    let (units, inlines) = extract_for_check(rel, src);
    for unit in units {
        check_glued_backticks(rel, &unit, &mut seen, &mut violations);
        if cfg.forbid_non_ascii_punctuation {
            check_non_ascii_punctuation(
                rel,
                unit.line,
                &unit.text,
                "ascii",
                &mut seen,
                &mut violations,
            );
        }
        check_banned_terms(
            rel,
            unit.line,
            &unit.text,
            terms,
            "term",
            &mut seen,
            &mut violations,
        );
        check_sentence_limits(cfg, rel, &unit, &mut seen, &mut violations);
    }
    for (line, text) in inlines {
        if cfg.forbid_non_ascii_punctuation {
            check_non_ascii_punctuation(
                rel,
                line,
                &text,
                "inline_ascii",
                &mut seen,
                &mut violations,
            );
        }
        check_banned_terms(
            rel,
            line,
            &text,
            terms,
            "inline_term",
            &mut seen,
            &mut violations,
        );
    }
    violations
}

fn check_glued_backticks(
    rel: &str,
    unit: &ProseUnit,
    seen: &mut BTreeSet<String>,
    violations: &mut Vec<Violation>,
) {
    let bytes = unit.raw.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] != b'`' {
            idx += 1;
            continue;
        }
        let mut run_end = idx;
        while run_end < bytes.len() && bytes[run_end] == b'`' {
            run_end += 1;
        }
        let ticks = run_end - idx;
        let delim = &unit.raw[idx..run_end];
        let Some(rel_close) = unit.raw[run_end..].find(delim) else {
            break;
        };
        let end = run_end + rel_close + ticks;
        if ticks == 1 {
            let glued_before = (idx > 0 && bytes[idx - 1].is_ascii_alphanumeric())
                || (idx >= 2 && matches!(&bytes[idx - 2..idx], b"->" | b"=>"));
            let glued_after = bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) && {
                let suffix_end = bytes[end..]
                    .iter()
                    .position(|b| !b.is_ascii_alphanumeric() && *b != b'_')
                    .map_or(bytes.len(), |offset| end + offset);
                !matches!(&unit.raw[end..suffix_end], "s" | "d" | "es")
            };
            if glued_before || glued_after {
                let mut lo = idx.saturating_sub(8);
                while !unit.raw.is_char_boundary(lo) {
                    lo -= 1;
                }
                let mut hi = end.saturating_add(8).min(bytes.len());
                while !unit.raw.is_char_boundary(hi) {
                    hi += 1;
                }
                let key = format!("{rel}:{}:backtick", unit.line);
                let message = format!(
                    "glued backtick delimiter at line {}: {}",
                    unit.line,
                    excerpt(&unit.raw[lo..hi])
                );
                push_unique(seen, violations, key, message);
            }
        }
        idx = end;
    }
}

fn push_unique(
    seen: &mut BTreeSet<String>,
    violations: &mut Vec<Violation>,
    key: String,
    message: String,
) {
    if seen.insert(key.clone()) {
        violations.push(Violation::deny(consts::ID, key, message));
    }
}

fn check_non_ascii_punctuation(
    rel: &str,
    line: usize,
    text: &str,
    tag: &str,
    seen: &mut BTreeSet<String>,
    violations: &mut Vec<Violation>,
) {
    let Some(offending) = text.chars().find(|&ch| is_forbidden_punctuation(ch)) else {
        return;
    };
    let key = format!("{rel}:{line}:{tag}");
    let message = format!(
        "non-ASCII punctuation U+{:04X} at line {line}; use plain ASCII punctuation",
        offending as u32
    );
    push_unique(seen, violations, key, message);
}

const fn is_forbidden_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '\u{00A0}'
            | '\u{00B1}'
            | '\u{00B7}'
            | '\u{2013}'..='\u{2015}'
            | '\u{2018}'..='\u{201D}'
            | '\u{2026}'
            | '\u{2070}'
            | '\u{2074}'..='\u{2079}'
            | '\u{207F}'
            | '\u{2190}'..='\u{21FF}'
            | '\u{2212}'
            | '\u{2264}'
            | '\u{2265}'
    )
}

fn check_banned_terms(
    rel: &str,
    line: usize,
    text: &str,
    terms: &[CompiledTerm],
    tag: &str,
    seen: &mut BTreeSet<String>,
    violations: &mut Vec<Violation>,
) {
    for compiled in terms {
        if !compiled.pattern.is_match(text) {
            continue;
        }
        let key = format!("{rel}:{line}:{tag}:{}", compiled.term);
        let message = format!(
            "unapproved STE term `{}` at line {line}; use `{}`",
            compiled.term, compiled.replacement
        );
        push_unique(seen, violations, key, message);
    }
}

fn check_sentence_limits(
    cfg: &DocSteConfig,
    rel: &str,
    unit: &ProseUnit,
    seen: &mut BTreeSet<String>,
    violations: &mut Vec<Violation>,
) {
    let sentences = split_sentences(&unit.text);
    let word_limit = word_limit_for(cfg, unit.kind);
    if word_limit > 0 {
        for (idx, sentence) in sentences.iter().enumerate() {
            let words = count_words(sentence);
            if words > word_limit {
                let key = format!("{rel}:{}:sentence:{}", unit.line, idx + 1);
                let message = format!(
                    "sentence has {words} words (limit {word_limit}) at line {}: {}",
                    unit.line,
                    excerpt(sentence)
                );
                push_unique(seen, violations, key, message);
            }
        }
    }
    if cfg.max_paragraph_sentences > 0
        && matches!(
            unit.kind,
            UnitKind::Paragraph | UnitKind::BulletItem | UnitKind::OrderedStep
        )
        && sentences.len() > cfg.max_paragraph_sentences
    {
        let key = format!("{rel}:{}:paragraph", unit.line);
        let message = format!(
            "paragraph has {} sentences (limit {}) at line {}",
            sentences.len(),
            cfg.max_paragraph_sentences,
            unit.line
        );
        push_unique(seen, violations, key, message);
    }
}

const fn word_limit_for(cfg: &DocSteConfig, kind: UnitKind) -> usize {
    match kind {
        UnitKind::OrderedStep if cfg.max_procedural_sentence_words > 0 => {
            cfg.max_procedural_sentence_words
        }
        UnitKind::BulletItem
        | UnitKind::Heading
        | UnitKind::OrderedStep
        | UnitKind::Paragraph
        | UnitKind::TableCell => cfg.max_sentence_words,
    }
}

fn excerpt(text: &str) -> String {
    const LIMIT: usize = 72;
    let count = text.chars().count();
    if count <= LIMIT {
        text.to_owned()
    } else {
        let head: String = text.chars().take(LIMIT - 3).collect();
        format!("{head}...")
    }
}
