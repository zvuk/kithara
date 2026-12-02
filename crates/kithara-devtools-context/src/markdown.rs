/// A fenced code block extracted from Markdown.
#[derive(Debug)]
#[non_exhaustive]
pub struct CodeFence<'a> {
    /// Source bytes between the fences, with their original line endings normalized.
    pub body: String,
    /// The opening fence language and attributes.
    pub info: &'a str,
}

/// Extract all fenced code blocks (backtick or tilde fences) with their info
/// string and body.
#[must_use]
pub fn fenced_blocks(src: &str) -> Vec<CodeFence<'_>> {
    let mut blocks = Vec::new();
    let mut open: Option<(char, usize, &str, String)> = None;
    for line in src.lines() {
        let candidate = fence_line(line);
        if let Some((delim, count, info, mut body)) = open.take() {
            if candidate.is_some_and(|line| is_closing_fence(line, delim, count)) {
                blocks.push(CodeFence { body, info });
            } else {
                body.push_str(line);
                body.push('\n');
                open = Some((delim, count, info, body));
            }
            continue;
        }
        if let Some((delim, count, info)) = candidate.and_then(opening_fence) {
            open = Some((delim, count, info, String::new()));
        }
    }
    if let Some((_, _, info, body)) = open {
        blocks.push(CodeFence { body, info });
    }
    blocks
}

fn fence_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches(' ');
    (line.len() - trimmed.len() <= 3 && !trimmed.starts_with('\t')).then_some(trimmed)
}

fn is_atx_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&byte| byte == b'#').count();
    let remainder = &line[hashes..];
    (1..=6).contains(&hashes) && (remainder.is_empty() || remainder.starts_with([' ', '\t']))
}

fn opening_fence(trimmed: &str) -> Option<(char, usize, &str)> {
    let delim = trimmed.chars().next()?;
    if delim != '`' && delim != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&ch| ch == delim).count();
    if count < 3 {
        return None;
    }
    let info = trimmed[count..].trim_matches([' ', '\t']);
    if delim == '`' && info.contains('`') {
        return None;
    }
    Some((delim, count, info))
}

fn is_closing_fence(trimmed: &str, delim: char, open_count: usize) -> bool {
    let count = trimmed.chars().take_while(|&ch| ch == delim).count();
    count >= open_count && trimmed[count..].trim_matches([' ', '\t']).is_empty()
}

/// Whether a Markdown code-fence info string selects Rust (including
/// `rust,no_run`, `rust,compile_fail`, `rs`, or bare rustdoc attributes).
#[must_use]
pub fn is_rust_fence(info: &str) -> bool {
    let tokens: Vec<&str> = info
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|tok| !tok.is_empty())
        .collect();
    if tokens.is_empty() {
        return false;
    }
    if tokens.iter().any(|tok| matches!(*tok, "rust" | "rs")) {
        return true;
    }
    tokens.iter().all(|tok| {
        matches!(
            *tok,
            "no_run"
                | "compile_fail"
                | "should_panic"
                | "ignore"
                | "edition2015"
                | "edition2018"
                | "edition2021"
                | "edition2024"
                | "standalone_crate"
        ) || tok.starts_with("ignore-")
    })
}

/// Whether a Rust fence carries `ignore` (so rustdoc skips compiling it).
#[must_use]
pub fn is_ignored_rust_fence(info: &str) -> bool {
    is_rust_fence(info)
        && info
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .any(|tok| tok == "ignore" || tok.starts_with("ignore-"))
}

/// Whether a code-fence info string selects a shell CLI snippet.
#[must_use]
pub fn is_shell_fence(info: &str) -> bool {
    info.split(|ch: char| ch == ',' || ch.is_whitespace())
        .next()
        .is_some_and(|tok| matches!(tok, "sh" | "bash" | "shell" | "zsh"))
}

/// Inline code spans outside fenced and indented code blocks.
#[must_use]
pub fn inline_code_spans(src: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let mut open: Option<(char, usize)> = None;
    let mut paragraph = false;
    for line in src.lines() {
        let candidate = fence_line(line);
        if let Some((delim, count)) = open {
            if candidate.is_some_and(|line| is_closing_fence(line, delim, count)) {
                open = None;
                paragraph = false;
            }
            continue;
        }
        if line.trim_matches([' ', '\t']).is_empty() {
            paragraph = false;
            continue;
        }
        if let Some((delim, count, _)) = candidate.and_then(opening_fence) {
            open = Some((delim, count));
            paragraph = false;
            continue;
        }
        if candidate.is_none() && !paragraph {
            continue;
        }
        paragraph = !candidate.is_some_and(is_atx_heading);
        let mut rest = line;
        while let Some(open) = rest.find('`') {
            let after = &rest[open + 1..];
            let Some(close) = after.find('`') else {
                break;
            };
            spans.push(after[..close].to_string());
            rest = &after[close + 1..];
        }
    }
    spans
}

/// Whether a shell fence explicitly opts its source into native documentation checks.
#[must_use]
pub fn is_shell_doctest(info: &str) -> bool {
    is_shell_fence(info)
        && info
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .any(|part| part == "doctest")
}

#[cfg(test)]
mod tests {
    use super::{fenced_blocks, inline_code_spans, is_shell_doctest};

    #[test]
    fn an_unclosed_documentation_fence_extends_to_the_end_of_the_document() {
        let blocks = fenced_blocks("```sh,doctest\ncargo run -- --help\n");
        assert_eq!(blocks.len(), 1);
        assert!(is_shell_doctest(blocks[0].info));
        assert_eq!(blocks[0].body, "cargo run -- --help\n");
    }

    #[test]
    fn documentation_fences_allow_at_most_three_leading_spaces() {
        for indent in ["", " ", "  ", "   "] {
            let source = format!("{indent}```sh,doctest\nprintf checked\n{indent}```\n");
            let blocks = fenced_blocks(&source);
            assert_eq!(blocks.len(), 1, "{source:?}");
            assert!(is_shell_doctest(blocks[0].info));
            assert_eq!(blocks[0].body, "printf checked\n");
        }
        for indent in ["    ", "\t", " \t", "   \t", "\u{a0}"] {
            let source = format!("{indent}```sh,doctest\n{indent}printf literal\n{indent}```\n");
            assert!(fenced_blocks(&source).is_empty(), "{source:?}");
        }
    }

    #[test]
    fn an_indented_closer_cannot_expose_an_executable_fence_inside_a_literal_block() {
        for indent in ["    ", "\t", " \t"] {
            let source = format!("```text\n{indent}```\n```sh,doctest\nprintf literal\n```\n");
            let blocks = fenced_blocks(&source);
            assert_eq!(blocks.len(), 1, "{source:?}");
            assert_eq!(blocks[0].info, "text");
            assert!(blocks[0].body.contains("```sh,doctest"));
        }
    }

    #[test]
    fn indented_code_does_not_contribute_inline_claims() {
        assert_eq!(
            inline_code_spans("    `Literal`\n\t`Tabbed`\n`Claim`\n"),
            ["Claim"]
        );
    }

    #[test]
    fn indented_paragraph_continuations_keep_inline_claims() {
        for indent in ["    ", "\t"] {
            assert_eq!(
                inline_code_spans(&format!(
                    "The client uses\n{indent}`MissingType` for callbacks.\n"
                )),
                ["MissingType"]
            );
        }
    }

    #[test]
    fn atx_headings_end_paragraphs_before_indented_code() {
        for indent in ["", " ", "  ", "   "] {
            for level in 1..=6 {
                for separator in [" ", "\t"] {
                    let source = format!(
                        "{indent}{}{separator}`RealType`\n    `MissingType`\n\t`Tabbed`\n",
                        "#".repeat(level)
                    );
                    assert_eq!(inline_code_spans(&source), ["RealType"], "{source:?}");
                }
                let source = format!("{indent}{}\n    `MissingType`\n", "#".repeat(level));
                assert!(inline_code_spans(&source).is_empty(), "{source:?}");
            }
        }
        for prose in ["#NotHeading", "####### Not a heading"] {
            let source = format!("{prose}\n    `Continuation`\n");
            assert_eq!(inline_code_spans(&source), ["Continuation"], "{source:?}");
        }
    }

    #[test]
    fn blank_lines_and_closed_fences_end_paragraph_continuations() {
        assert_eq!(
            inline_code_spans("A `Claim`.\n\n    `Literal`\n\t`Tabbed`\n\nAnother `Claim`.\n"),
            ["Claim", "Claim"]
        );
        assert_eq!(
            inline_code_spans(
                "A `Claim`.\n```text\n`Literal`\n```\n    `Literal`\n\t`Tabbed`\nAnother `Claim`.\n"
            ),
            ["Claim", "Claim"]
        );
    }
}
