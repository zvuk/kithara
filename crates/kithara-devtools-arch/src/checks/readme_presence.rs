use std::{
    fs,
    path::{Component, Path},
};

use anyhow::Result;
use kithara_devtools_context::common::scope::packages_in_scope;
use kithara_devtools_ratchet::violation::Violation;

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "readme_presence";
    pub(crate) const MIN_SUBJECT_WORDS: usize = 4;
    pub(crate) const PLACEHOLDERS: &[&str] = &["todo", "tbd", "fixme", "wip"];
    pub(crate) const TEST_CRATES_DIR: &str = "crates";
    pub(crate) const TESTS_DIR: &str = "tests";
}

pub(crate) struct ReadmePresence;

impl Check<crate::config::ArchConfig> for ReadmePresence {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.readme_presence;
        let mut violations = Vec::new();

        for pkg in packages_in_scope(ctx.metadata, ctx.scope) {
            let Some(manifest_dir) = pkg
                .manifest_path
                .parent()
                .map(|path| path.as_std_path().to_path_buf())
            else {
                continue;
            };
            let test_crate = is_test_crate(&manifest_dir, ctx.workspace_root);
            if !test_crate && cfg.exempt.iter().any(|name| name == pkg.name.as_str()) {
                continue;
            }
            let readme = manifest_dir.join("README.md");
            let key = pkg.name.to_string();
            match fs::metadata(&readme) {
                Ok(meta) if meta.len() >= cfg.min_bytes => {
                    if test_crate {
                        check_test_crate_readme(&readme, &key, &mut violations);
                    }
                }
                Ok(meta) => violations.push(Violation::deny(
                    consts::ID,
                    key,
                    format!(
                        "stub README.md ({} bytes < min {})",
                        meta.len(),
                        cfg.min_bytes
                    ),
                )),
                Err(_) => violations.push(Violation::deny(
                    consts::ID,
                    key,
                    format!("README.md missing at {}", readme.display()),
                )),
            }
        }
        Ok(violations)
    }
}

fn check_test_crate_readme(readme: &Path, key: &str, violations: &mut Vec<Violation>) {
    let content = match fs::read_to_string(readme) {
        Ok(content) => content,
        Err(error) => {
            violations.push(Violation::deny(
                consts::ID,
                key.to_owned(),
                format!("README.md unreadable at {}: {error}", readme.display()),
            ));
            return;
        }
    };
    if let Err(reason) = validate_test_crate_subject(&content) {
        violations.push(Violation::deny(consts::ID, key.to_owned(), reason));
    }
}

fn is_test_crate(manifest_dir: &Path, workspace_root: &Path) -> bool {
    let canonical_match = || {
        let dir = fs::canonicalize(manifest_dir).ok()?;
        let root = fs::canonicalize(workspace_root).ok()?;
        let rel = dir.strip_prefix(root).ok()?;
        Some(is_tests_crates_rel(rel))
    };
    manifest_dir
        .strip_prefix(workspace_root)
        .ok()
        .map_or_else(|| canonical_match().unwrap_or(false), is_tests_crates_rel)
}

fn is_tests_crates_rel(rel: &Path) -> bool {
    let mut parts = rel.components();
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (
            Some(Component::Normal(tests)),
            Some(Component::Normal(crates)),
            Some(Component::Normal(_)),
            None,
        ) if tests == consts::TESTS_DIR && crates == consts::TEST_CRATES_DIR
    )
}

fn validate_test_crate_subject(content: &str) -> Result<(), &'static str> {
    let Some(paragraph) = opening_paragraph(content) else {
        return Err("tests/crates/* README.md must open with a subject sentence after the title");
    };
    let Some(sentence) = first_sentence(&paragraph) else {
        return Err("tests/crates/* README.md first paragraph must start with a complete sentence");
    };
    if !has_subject_words(sentence) {
        return Err("tests/crates/* README.md first sentence must state the crate's subject");
    }
    Ok(())
}

fn opening_paragraph(content: &str) -> Option<String> {
    let mut lines = content.lines().map(str::trim).peekable();
    while lines.peek().is_some_and(|line| line.is_empty()) {
        lines.next();
    }
    if lines.peek().is_some_and(|line| line.starts_with('#')) {
        lines.next();
        while lines.peek().is_some_and(|line| line.is_empty()) {
            lines.next();
        }
    }
    let mut paragraph = Vec::new();
    for line in lines {
        if line.is_empty() || is_non_prose_line(line) {
            break;
        }
        paragraph.push(line);
    }
    (!paragraph.is_empty()).then(|| paragraph.join(" "))
}

fn is_non_prose_line(line: &str) -> bool {
    line.starts_with('#')
        || line.starts_with("```")
        || line.starts_with("~~~")
        || line.starts_with("- ")
        || line.starts_with("* ")
        || line.starts_with("+ ")
        || line.starts_with('|')
        || line.starts_with('>')
        || line.starts_with("<!--")
        || starts_with_ordered_list(line)
}

fn starts_with_ordered_list(line: &str) -> bool {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let rest = &line[digits..];
    rest.starts_with(". ") || rest.starts_with(") ")
}

fn first_sentence(paragraph: &str) -> Option<&str> {
    let mut in_backticks = false;
    let mut chars = paragraph.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '`' {
            in_backticks = !in_backticks;
            continue;
        }
        if !in_backticks
            && matches!(ch, '.' | '!' | '?')
            && chars
                .peek()
                .is_none_or(|(_, next)| next.is_whitespace() || *next == ')' || *next == ']')
        {
            let end = idx + ch.len_utf8();
            return Some(paragraph[..end].trim());
        }
    }
    None
}

fn has_subject_words(sentence: &str) -> bool {
    let mut count = 0usize;
    for raw in sentence.split_whitespace() {
        let token = raw.trim_matches(|ch: char| !ch.is_ascii_alphanumeric());
        if !token.chars().any(|ch| ch.is_ascii_alphabetic()) {
            continue;
        }
        if consts::PLACEHOLDERS
            .iter()
            .any(|placeholder| token.eq_ignore_ascii_case(placeholder))
        {
            return false;
        }
        count += 1;
    }
    count >= consts::MIN_SUBJECT_WORDS
}

#[cfg(test)]
mod tests {
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use tempfile::tempdir;

    use super::*;
    use crate::config::ArchConfig;

    fn write_test_crate_workspace(root: &Path, readme: Option<&str>) {
        let crate_dir = root.join("tests/crates/demo");
        fs::create_dir_all(crate_dir.join("src")).expect("create test crate src");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"tests/crates/demo\"]\nresolver = \"2\"\n",
        )
        .expect("write root manifest");
        fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"demo-tests\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write crate manifest");
        fs::write(crate_dir.join("src/lib.rs"), "").expect("write lib.rs");
        if let Some(content) = readme {
            fs::write(crate_dir.join("README.md"), content).expect("write README.md");
        }
    }

    fn run_check(root: &Path, config: &ArchConfig) -> Vec<Violation> {
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .other_options(["--offline".to_owned()])
            .exec()
            .expect("load fixture metadata");
        let scope = Scope::default();
        let scan = kithara_devtools_ratchet::scan::Scan::new(root);

        let indexes = kithara_devtools_ratchet::SharedIndexes::default();

        let ctx = Context::new(config, &metadata, root, &scope, &scan, &indexes);
        ReadmePresence.run(&ctx).expect("run readme_presence")
    }

    #[test]
    fn removing_test_crate_readme_fails_check() {
        const VALID_README: &str = "\
# demo-tests

Integration tests for the demo subject across 44.1 kHz fixtures live in [`tests`](tests).

Run this package with `just test run -p demo-tests` to verify the full subject contract without compiling unrelated domains.
";

        let temp = tempdir().expect("tempdir");
        write_test_crate_workspace(temp.path(), Some(VALID_README));
        let config = ArchConfig::default();

        let initial = run_check(temp.path(), &config);
        assert!(
            initial.is_empty(),
            "valid test crate README should pass: {initial:?}"
        );

        fs::remove_file(temp.path().join("tests/crates/demo/README.md")).expect("remove README.md");
        let violations = run_check(temp.path(), &config);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].key, "demo-tests");
        assert!(violations[0].message.contains("README.md missing"));
    }

    #[test]
    fn test_crate_is_not_exempt_from_readme_check() {
        let temp = tempdir().expect("tempdir");
        write_test_crate_workspace(temp.path(), None);
        let mut config = ArchConfig::default();
        config
            .thresholds
            .readme_presence
            .exempt
            .push("demo-tests".to_owned());

        let violations = run_check(temp.path(), &config);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].key, "demo-tests");
    }

    #[test]
    fn test_crate_readme_without_opening_subject_sentence_fails() {
        let padding = "Details about fixture layout and invocation flags live below. ".repeat(4);
        let invalid_cases = [
            format!("# demo-tests\n\n```sh\njust test run -p demo-tests\n```\n\n{padding}\n"),
            format!("# demo-tests\n\n- item one\n- item two\n\n{padding}\n"),
            format!("# demo-tests\n\nNo sentence terminator in opening line\n\n{padding}\n"),
            format!("# demo-tests\n\nTests.\n\n{padding}\n"),
            format!("# demo-tests\n\nTODO describe this test crate subject.\n\n{padding}\n"),
        ];

        for content in invalid_cases {
            let temp = tempdir().expect("tempdir");
            write_test_crate_workspace(temp.path(), Some(&content));
            let violations = run_check(temp.path(), &ArchConfig::default());
            assert_eq!(
                violations.len(),
                1,
                "expected failure for README:\n{content}"
            );
        }
    }
}
