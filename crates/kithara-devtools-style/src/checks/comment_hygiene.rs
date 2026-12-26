use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::Path,
};

use anyhow::Result;
use kithara_devtools_context::common::project::ProjectConfig;
use kithara_devtools_ratchet::{
    exclude::{apply_lint_excludes, cfg_test_module_globs},
    fix::FixOutcome,
    violation::{Report, Violation},
    walker::{compile_globs, matches_any},
};
use syn::{File, ImplItem, Item, TraitItem, spanned::Spanned, visit, visit::Visit};

use super::{Check, Context, Fixer, runner};
use crate::config::CommentHygieneConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "comment_hygiene";
}

pub(crate) struct CommentHygiene;

impl CommentHygiene {
    fn apply_fix(ctx: &Context<'_>, _apply: bool) -> Result<FixOutcome> {
        let cfg = &ctx.config.thresholds.comment_hygiene;
        let reported = reported_category_lines(ctx)?;
        let unreported = HashSet::new();
        let excludes = compile_globs(&cfg.exclude_paths);
        let mut outcome = FixOutcome::default();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = runner::relative_path(ctx.workspace_root, path);
            if matches_any(&excludes, Path::new(&rel)) {
                continue;
            }
            let Some(src) = ctx.scan.source(path) else {
                continue;
            };
            let Ok(file) = ctx.scan.parse_file(path) else {
                continue;
            };
            let comments = scan_comments(&src);
            let macro_spans = collect_macro_spans(&file);
            let new_src = apply_fix(
                &src,
                &comments,
                &macro_spans,
                &file,
                cfg,
                reported.get(&rel).unwrap_or(&unreported),
            );
            if let Some(new_src) = new_src {
                ctx.scan.write(path, new_src)?;
                outcome.writes += 1;
            }
        }
        Ok(outcome)
    }
}

impl Check<crate::config::StyleConfig> for CommentHygiene {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn fixer(&self) -> Option<Fixer> {
        Some(Self::apply_fix)
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.comment_hygiene;
        let excludes = compile_globs(&cfg.exclude_paths);
        runner::run_rs_sources(ctx, |_path, rel, src, file, out| {
            if matches_any(&excludes, Path::new(rel)) {
                return;
            }
            scan_file(cfg, rel, src, file, out);
        })
    }
}

fn reported_category_lines(ctx: &Context<'_>) -> Result<HashMap<String, HashSet<usize>>> {
    let cfg = &ctx.config.thresholds.comment_hygiene;
    let excludes = compile_globs(&cfg.exclude_paths);
    let mut report = Report::default();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel = runner::relative_path(ctx.workspace_root, path);
        if matches_any(&excludes, Path::new(&rel)) {
            continue;
        }
        let (Some(src), Ok(file)) = (ctx.scan.source(path), ctx.scan.parse_file(path)) else {
            continue;
        };
        let comments = scan_comments(&src);
        let visible = visible_comments(&src, &comments, &collect_macro_spans(&file));
        report
            .violations
            .extend(category_findings(cfg, &rel, &src, &visible));
    }
    let project = ProjectConfig::load(ctx.workspace_root)?;
    apply_lint_excludes(
        &mut report,
        &project.lint_exclude.paths,
        &project.lint_exclude.modules,
        &cfg_test_module_globs(ctx.workspace_root),
        ctx.scan,
    );
    let mut lines: HashMap<String, HashSet<usize>> = HashMap::new();
    for violation in &report.violations {
        let mut parts = violation.key.rsplitn(3, ':');
        let (Some(_), Some(line), Some(rel)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let Ok(line) = line.parse() {
            lines.entry(rel.to_owned()).or_default().insert(line);
        }
    }
    Ok(lines)
}

fn scan_file(
    cfg: &CommentHygieneConfig,
    rel: &str,
    src: &str,
    file: &File,
    out: &mut Vec<Violation>,
) {
    let comments = scan_comments(src);
    let visible = visible_comments(src, &comments, &collect_macro_spans(file));

    out.extend(category_findings(cfg, rel, src, &visible));
    out.extend(size_findings(cfg, rel, &visible));
}

fn visible_comments<'a>(
    src: &str,
    comments: &'a [Comment],
    macro_spans: &[Range<usize>],
) -> Vec<&'a Comment> {
    let license = leading_license_range(src, comments);
    comments
        .iter()
        .filter(|c| {
            !inside_any(c.byte_range.start, macro_spans)
                && !license
                    .as_ref()
                    .is_some_and(|range| contains(range, &c.byte_range))
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommentKind {
    Line,
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocStyle {
    None,
    Outer,
    Inner,
}

#[derive(Clone, Debug)]
struct Comment {
    kind: CommentKind,
    doc_style: DocStyle,
    byte_range: Range<usize>,
    body_trimmed: String,
    line_end: usize,
    line_start: usize,
}

fn scan_comments(src: &str) -> Vec<Comment> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let b = bytes[pos];
        match b {
            b'/' if peek(bytes, pos + 1) == Some(b'/') => {
                let comment = consume_line_comment(src, bytes, pos);
                pos = comment.byte_range.end;
                out.push(comment);
            }
            b'/' if peek(bytes, pos + 1) == Some(b'*') => {
                let comment = consume_block_comment(src, bytes, pos);
                pos = comment.byte_range.end;
                out.push(comment);
            }
            b'"' => pos = skip_string(bytes, pos),
            b'\'' => pos = skip_char_or_lifetime(bytes, pos),
            b'r' if at_token_start(bytes, pos)
                && matches!(peek(bytes, pos + 1), Some(b'#') | Some(b'"')) =>
            {
                pos = skip_raw_string(bytes, pos);
            }
            b'b' | b'c' if at_token_start(bytes, pos) => {
                if let Some(next) = skip_literal_prefix(bytes, pos) {
                    pos = next;
                } else {
                    pos += 1;
                }
            }
            _ => pos = advance_one_char(src, pos),
        }
    }
    out
}

fn leading_license_range(src: &str, comments: &[Comment]) -> Option<Range<usize>> {
    let first = comments.first()?;
    if first.kind != CommentKind::Line
        || first.doc_style != DocStyle::None
        || !src[..first.byte_range.start].trim().is_empty()
    {
        return None;
    }

    let start = first.byte_range.start;
    let mut end = first.byte_range.end;
    for comment in &comments[1..] {
        if comment.kind != CommentKind::Line
            || comment.doc_style != DocStyle::None
            || !src[end..comment.byte_range.start].trim().is_empty()
        {
            break;
        }
        end = comment.byte_range.end;
    }

    let notice = &src[start..end];
    (notice.contains("Copyright")
        && (notice.contains("License") || notice.contains("SPDX-License-Identifier")))
    .then_some(start..end)
}

fn contains(outer: &Range<usize>, inner: &Range<usize>) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn peek(bytes: &[u8], i: usize) -> Option<u8> {
    bytes.get(i).copied()
}

fn at_token_start(bytes: &[u8], pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    !is_ident_continue(bytes[pos - 1])
}

const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn advance_one_char(src: &str, pos: usize) -> usize {
    let bytes = src.as_bytes();
    if !bytes[pos].is_ascii() {
        let mut next = pos + 1;
        while next < bytes.len() && !src.is_char_boundary(next) {
            next += 1;
        }
        next
    } else {
        pos + 1
    }
}

fn consume_line_comment(src: &str, bytes: &[u8], start: usize) -> Comment {
    let after_slashes = start + 2;
    let third = bytes.get(after_slashes).copied();
    let fourth = bytes.get(after_slashes + 1).copied();
    let doc_style = match third {
        Some(b'/') if fourth != Some(b'/') => DocStyle::Outer,
        Some(b'!') => DocStyle::Inner,
        _ => DocStyle::None,
    };
    let body_start = match doc_style {
        DocStyle::Outer | DocStyle::Inner => after_slashes + 1,
        DocStyle::None => after_slashes,
    };
    let mut end = body_start;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    let body_trimmed = src[body_start..end].trim().to_string();
    let line = line_of(src, start);
    Comment {
        doc_style,
        body_trimmed,
        kind: CommentKind::Line,
        byte_range: start..end,
        line_start: line,
        line_end: line,
    }
}

fn consume_block_comment(src: &str, bytes: &[u8], start: usize) -> Comment {
    let after_slash_star = start + 2;
    let third = bytes.get(after_slash_star).copied();
    let fourth = bytes.get(after_slash_star + 1).copied();
    let doc_style = match third {
        Some(b'*') if fourth != Some(b'*') && fourth != Some(b'/') => DocStyle::Outer,
        Some(b'!') => DocStyle::Inner,
        _ => DocStyle::None,
    };
    let body_start = match doc_style {
        DocStyle::Outer | DocStyle::Inner => after_slash_star + 1,
        DocStyle::None => after_slash_star,
    };

    let mut depth = 1usize;
    let mut pos = body_start;
    while pos + 1 < bytes.len() && depth > 0 {
        if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            depth += 1;
            pos += 2;
        } else if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
            depth -= 1;
            pos += 2;
        } else {
            pos += 1;
        }
    }
    if depth > 0 {
        pos = bytes.len();
    }
    let body_end = pos.saturating_sub(2).max(body_start);
    let body_trimmed = src
        .get(body_start..body_end)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let line_start = line_of(src, start);
    let line_end = line_of(src, pos.min(bytes.len()).saturating_sub(1));
    Comment {
        doc_style,
        line_start,
        line_end,
        body_trimmed,
        kind: CommentKind::Block,
        byte_range: start..pos,
    }
}

fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut pos = start + 1;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' if pos + 1 < bytes.len() => pos += 2,
            b'"' => return pos + 1,
            _ => pos += 1,
        }
    }
    bytes.len()
}

fn skip_char_or_lifetime(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let body = start + 1;
    if body >= len {
        return len;
    }
    if bytes[body] == b'\\' {
        let scan_end = (body + 1 + 12).min(len);
        let mut p = body + 1;
        while p < scan_end && bytes[p] != b'\'' && bytes[p] != b'\n' {
            p += 1;
        }
        if p < scan_end && bytes[p] == b'\'' {
            return p + 1;
        }
        return body;
    }
    let scan_end = (body + 5).min(len);
    let mut p = body;
    while p < scan_end {
        if bytes[p] == b'\'' {
            return p + 1;
        }
        if bytes[p] == b'\n' {
            break;
        }
        p += 1;
    }
    body
}

fn skip_raw_string(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut p = start + 1;
    let mut hash_count = 0usize;
    while p < len && bytes[p] == b'#' {
        hash_count += 1;
        p += 1;
    }
    if p >= len || bytes[p] != b'"' {
        return start + 1;
    }
    p += 1;
    while p < len {
        if bytes[p] == b'"' {
            let end = p + 1 + hash_count;
            if end <= len && (1..=hash_count).all(|i| bytes[p + i] == b'#') {
                return end;
            }
        }
        p += 1;
    }
    len
}

fn skip_literal_prefix(bytes: &[u8], pos: usize) -> Option<usize> {
    let next = bytes.get(pos + 1)?;
    match next {
        b'"' => Some(skip_string(bytes, pos + 1)),
        b'r' if matches!(bytes.get(pos + 2), Some(b'#') | Some(b'"')) => {
            Some(skip_raw_string(bytes, pos + 1))
        }
        b'\'' => Some(skip_char_or_lifetime(bytes, pos + 1)),
        _ => None,
    }
}

fn line_of(src: &str, byte_offset: usize) -> usize {
    let upto = byte_offset.min(src.len());
    src[..upto].bytes().filter(|b| *b == b'\n').count() + 1
}

fn collect_macro_spans(file: &File) -> Vec<Range<usize>> {
    struct V {
        spans: Vec<Range<usize>>,
    }

    impl<'ast> Visit<'ast> for V {
        fn visit_item_macro(&mut self, m: &'ast syn::ItemMacro) {
            if m.mac.path.is_ident("macro_rules") {
                self.spans.push(m.mac.tokens.span().byte_range());
            }
            visit::visit_item_macro(self, m);
        }
    }
    let mut v = V { spans: Vec::new() };
    v.visit_file(file);
    v.spans
}

fn inside_any(byte_offset: usize, spans: &[Range<usize>]) -> bool {
    spans
        .iter()
        .any(|s| byte_offset >= s.start && byte_offset < s.end)
}

fn comment_finding(rel: &str, first: &Comment, suffix: &str, message: String) -> Violation {
    Violation::deny(
        consts::ID,
        format!("{rel}:{}:{suffix}", first.line_start),
        message,
    )
}

fn category_findings<'a>(
    cfg: &'a CommentHygieneConfig,
    rel: &'a str,
    src: &'a str,
    comments: &[&'a Comment],
) -> impl Iterator<Item = Violation> + 'a {
    category_blocks(cfg, src, comments)
        .into_iter()
        .map(move |block| {
            let c = block[0];
            let preview = preview_body(&c.body_trimmed);
            if redundant_block(src, &block, cfg) {
                return comment_finding(
                    rel,
                    c,
                    "category",
                    format!("Remove redundant comment `{preview}` with --fix"),
                );
            }
            let kind = match c.kind {
                CommentKind::Line => "line",
                CommentKind::Block => "block",
            };
            comment_finding(
                rel,
                c,
                "category",
                format!(
                    "{kind} comment carrying prose (`{preview}`); a comment survives only \
                 as a doc comment on the item it documents - move it to `///`, fold it \
                 into the code's shape, or remove it. Inline `//` is reserved for \
                 machine markup ({})",
                    cfg.allowed_inline_markers.join(", "),
                ),
            )
        })
}

fn category_blocks<'a>(
    cfg: &CommentHygieneConfig,
    src: &str,
    comments: &[&'a Comment],
) -> Vec<Vec<&'a Comment>> {
    let mut out = Vec::new();
    let mut comments = comments.iter().copied().peekable();
    while let Some(c) = comments.next() {
        let mut block = vec![c];
        if is_standalone_plain_line(src, c) {
            let mut previous_line = c.line_end;
            while let Some(continuation) = comments.next_if(|next| {
                is_standalone_plain_line(src, next) && next.line_start == previous_line + 1
            }) {
                previous_line = continuation.line_end;
                block.push(continuation);
            }
        }
        if c.doc_style != DocStyle::None
            || has_allowed_marker(&c.body_trimmed, &cfg.allowed_inline_markers)
        {
            continue;
        }
        out.push(block);
    }
    out
}

fn is_standalone_plain_line(src: &str, comment: &Comment) -> bool {
    comment.kind == CommentKind::Line
        && comment.doc_style == DocStyle::None
        && is_standalone_line(src, comment.byte_range.start)
}

fn has_allowed_marker(body: &str, markers: &[String]) -> bool {
    markers.iter().any(|m| body.starts_with(m.as_str()))
}

fn preview_body(body: &str) -> String {
    let single = body.replace('\n', " ");
    if single.chars().count() <= 60 {
        single
    } else {
        let truncated: String = single.chars().take(57).collect();
        format!("{truncated}…")
    }
}

fn size_findings<'a>(
    cfg: &'a CommentHygieneConfig,
    rel: &'a str,
    comments: &[&'a Comment],
) -> impl Iterator<Item = Violation> + 'a {
    comment_runs(comments).into_iter().filter_map(move |run| {
        let doc = matches!(run[0].doc_style, DocStyle::Outer | DocStyle::Inner);
        let lines = if doc {
            prose_lines(&run)
        } else {
            run.iter()
                .map(|comment| comment.line_end - comment.line_start + 1)
                .sum()
        };
        let limit = if doc {
            cfg.doc_block_max_lines
        } else {
            cfg.inline_max_lines
        };
        if lines <= limit {
            return None;
        }
        let (suffix, msg) = if doc {
            (
                "size:doc",
                format!(
                    "doc-comment prose spans {lines} lines (limit {limit}); fenced examples are \
                     not counted. Shorten the prose or move the contract to the owning crate \
                     `README.md`"
                ),
            )
        } else {
            (
                "size:inline",
                format!(
                    "inline comment block spans {lines} lines (limit {limit}); a `SAFETY:` note \
                     stays within four lines"
                ),
            )
        };
        Some(comment_finding(rel, run[0], suffix, msg))
    })
}

/// Balanced fenced code is excluded; unclosed fences count the whole run.
fn prose_lines(run: &[&Comment]) -> usize {
    let mut in_fence = false;
    let mut prose = 0usize;
    for comment in run {
        let body_lines: Vec<&str> = if comment.body_trimmed.contains('\n') {
            comment.body_trimmed.lines().collect()
        } else if comment.line_end > comment.line_start {
            let mut lines = vec![comment.body_trimmed.as_str()];
            lines.resize(comment.line_end - comment.line_start + 1, "");
            lines
        } else {
            vec![comment.body_trimmed.as_str()]
        };
        for line in body_lines {
            if line.trim().starts_with("```") {
                in_fence = !in_fence;
                continue;
            }
            if !in_fence {
                prose += 1;
            }
        }
    }
    if in_fence {
        run.iter()
            .map(|comment| comment.line_end - comment.line_start + 1)
            .sum()
    } else {
        prose
    }
}

fn collect_doc_target_lines(file: &File) -> HashSet<usize> {
    struct V {
        lines: HashSet<usize>,
    }

    impl<'ast> Visit<'ast> for V {
        fn visit_field(&mut self, f: &'ast syn::Field) {
            self.lines.insert(f.span().start().line);
            visit::visit_field(self, f);
        }

        fn visit_impl_item(&mut self, i: &'ast ImplItem) {
            self.lines.insert(i.span().start().line);
            visit::visit_impl_item(self, i);
        }

        fn visit_item(&mut self, i: &'ast Item) {
            self.lines.insert(i.span().start().line);
            visit::visit_item(self, i);
        }

        fn visit_trait_item(&mut self, i: &'ast TraitItem) {
            self.lines.insert(i.span().start().line);
            visit::visit_trait_item(self, i);
        }

        fn visit_variant(&mut self, v: &'ast syn::Variant) {
            self.lines.insert(v.span().start().line);
            visit::visit_variant(self, v);
        }
    }
    let mut v = V {
        lines: HashSet::new(),
    };
    v.visit_file(file);
    v.lines
}

fn redundant_block(src: &str, block: &[&Comment], cfg: &CommentHygieneConfig) -> bool {
    block.iter().all(|c| {
        let body = &c.body_trimmed;
        is_standalone_plain_line(src, c)
            && !has_allowed_marker(body, &cfg.allowed_inline_markers)
            && !has_allowed_marker(body, &cfg.prose_markers)
            && (is_label(body) || narrates_statement(body, &src[c.byte_range.end..]))
    })
}

fn is_label(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let banner = ["---", "===", "***"]
        .iter()
        .any(|prefix| body.starts_with(*prefix));
    let label = if banner {
        lower.trim_matches(['-', '=', '*']).trim()
    } else {
        lower.as_str()
    };
    let title = label.strip_suffix([':', '.']).unwrap_or(label);
    matches!(title, "arrange" | "act" | "assert")
        || (banner
            && matches!(
                title,
                "" | "tests" | "test helpers" | "helpers" | "setup" | "teardown"
            ))
}

fn narrates_statement(body: &str, tail: &str) -> bool {
    let Some(code) = tail.strip_prefix('\n').and_then(|rest| rest.lines().next()) else {
        return false;
    };
    let code = code.trim();
    let lower = body.to_ascii_lowercase();
    let text = lower.strip_suffix('.').unwrap_or(&lower);
    let step = text.strip_prefix("step ").unwrap_or(text);
    let action = match step.split_once([':', '.', ')']) {
        Some((number, action))
            if !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) =>
        {
            action.trim_start()
        }
        _ => text,
    };
    if let Some(name) = action.strip_prefix("return ") {
        return is_name(name) && (code == name || code == format!("return {name};"));
    }
    if let Some(name) = action.strip_prefix("create ") {
        let binding = code
            .strip_prefix("let ")
            .and_then(|rest| rest.split_once('='));
        return is_name(name) && binding.is_some_and(|(lhs, _)| lhs.trim_end() == name);
    }
    let Some((function, _)) = code.split_once('(') else {
        return false;
    };
    if !is_name(function) {
        return false;
    }
    let call = action.strip_prefix("call ").unwrap_or(action);
    let name = call.strip_suffix("()").unwrap_or(call);
    (action != text || action != call) && (name == function || name == function.replace('_', " "))
}

fn is_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase()) && name.bytes().all(is_ident_continue)
}

fn can_promote(c: &Comment, cfg: &CommentHygieneConfig) -> bool {
    let body = &c.body_trimmed;
    !has_allowed_marker(body, &cfg.allowed_inline_markers)
        && !has_allowed_marker(body, &cfg.prose_markers)
        && body.starts_with(char::is_alphabetic)
        && !body.contains(':')
        && !matches!(
            body.split_whitespace().next(),
            Some("region" | "endregion" | "rustfmt" | "rust-analyzer" | "noinspection")
        )
}

enum Edit {
    Convert(usize),
    Remove(Range<usize>),
}

impl Edit {
    const fn start(&self) -> usize {
        match self {
            Self::Convert(at) => *at,
            Self::Remove(range) => range.start,
        }
    }
}

/// Delete only complete blocks of redundant lines. Keep size findings for manual review.
fn apply_fix(
    src: &str,
    comments: &[Comment],
    macro_spans: &[Range<usize>],
    file: &File,
    cfg: &CommentHygieneConfig,
    reported: &HashSet<usize>,
) -> Option<String> {
    let doc_lines = collect_doc_target_lines(file);
    let mut edits = Vec::new();
    let visible = visible_comments(src, comments, macro_spans);
    for block in category_blocks(cfg, src, &visible) {
        let first = block[0];
        if !reported.contains(&first.line_start) || !is_standalone_plain_line(src, first) {
            continue;
        }
        if redundant_block(src, &block, cfg) {
            edits.extend(
                block
                    .iter()
                    .map(|c| Edit::Remove(removal_range(src, &c.byte_range))),
            );
        } else if block
            .last()
            .is_some_and(|last| doc_lines.contains(&(last.line_end + 1)))
            && block.iter().all(|c| can_promote(c, cfg))
        {
            edits.extend(
                block
                    .iter()
                    .map(|c| Edit::Convert(c.byte_range.start + "//".len())),
            );
        }
    }
    apply_edits(src, edits)
}

fn comment_runs<'a>(comments: &[&'a Comment]) -> Vec<Vec<&'a Comment>> {
    let mut runs: Vec<Vec<&Comment>> = Vec::new();
    for c in comments {
        if c.kind == CommentKind::Block {
            runs.push(vec![c]);
            continue;
        }
        if let Some(last) = runs.last_mut()
            && last[0].kind == CommentKind::Line
            && last[0].doc_style == c.doc_style
            && c.line_start == last[last.len() - 1].line_end + 1
        {
            last.push(c);
            continue;
        }
        runs.push(vec![c]);
    }
    runs
}

fn apply_edits(src: &str, mut edits: Vec<Edit>) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.start()));
    let mut buf = src.to_string();
    let mut last_start = usize::MAX;
    for edit in edits {
        match edit {
            Edit::Convert(at) => {
                buf.insert(at, '/');
                last_start = at;
            }
            Edit::Remove(range) if range.end <= last_start => {
                last_start = range.start;
                buf.replace_range(range, "");
            }
            Edit::Remove(_) => {}
        }
    }
    Some(buf)
}

fn is_standalone_line(src: &str, comment_start: usize) -> bool {
    let line_start = src[..comment_start].rfind('\n').map_or(0, |idx| idx + 1);
    src[line_start..comment_start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
}

fn removal_range(src: &str, comment: &Range<usize>) -> Range<usize> {
    let start = src[..comment.start].rfind('\n').map_or(0, |idx| idx + 1);
    let end = comment.end + usize::from(src[comment.end..].starts_with('\n'));
    start..end
}

#[cfg(test)]
mod tests {
    use kithara_devtools_ratchet::{baseline::Baseline, violation::Severity};

    use super::*;

    fn cfg() -> CommentHygieneConfig {
        CommentHygieneConfig::default()
    }

    fn parse(src: &str) -> File {
        syn::parse_file(src).unwrap_or_else(|e| panic!("parse: {e}\n---\n{src}"))
    }

    fn run_all(src: &str) -> Vec<Violation> {
        let cfg = cfg();
        let file = parse(src);
        let mut out = Vec::new();
        scan_file(&cfg, "fixture.rs", src, &file, &mut out);
        out
    }

    fn all_reported(src: &str) -> HashSet<usize> {
        let comments = scan_comments(src);
        let macros = collect_macro_spans(&parse(src));
        let visible = visible_comments(src, &comments, &macros);
        category_blocks(&cfg(), src, &visible)
            .iter()
            .map(|block| block[0].line_start)
            .collect()
    }

    fn keys(vs: &[Violation]) -> Vec<String> {
        vs.iter().map(|v| v.key.clone()).collect()
    }

    #[test]
    fn a_prose_marker_no_longer_excuses_an_inline_comment() {
        let src = "fn f() {\n    // WHY: the queue drains before the flush\n    g();\n}\n";

        let found = run_all(src);

        assert_eq!(keys(&found), vec!["fixture.rs:2:category".to_owned()]);
    }

    #[test]
    fn a_safety_note_stays_allowed() {
        let src = "fn f() {\n    // SAFETY: the pointer is owned by the caller\n    g();\n}\n";

        assert!(run_all(src).is_empty());
    }

    #[test]
    fn a_tool_directive_stays_allowed() {
        let src = "fn f() {\n    // xtask-lint-ignore: generated\n    g();\n}\n";

        assert!(run_all(src).is_empty());
    }

    #[test]
    fn the_message_names_the_documentation_rule() {
        let src = "fn f() {\n    // the queue drains first\n    g();\n}\n";

        let found = run_all(src);

        assert!(
            found[0].message.contains("doc comment"),
            "message should route to documentation, got: {}",
            found[0].message
        );
    }

    #[test]
    fn line_comment_doc_style_recognized() {
        let src = "/// outer\n//! inner\n// plain\n";
        let comments = scan_comments(src);
        assert_eq!(comments.len(), 3);
        assert_eq!(comments[0].doc_style, DocStyle::Outer);
        assert_eq!(comments[1].doc_style, DocStyle::Inner);
        assert_eq!(comments[2].doc_style, DocStyle::None);
    }

    #[test]
    fn four_slashes_is_not_doc() {
        let comments = scan_comments("//// quad\n");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].doc_style, DocStyle::None);
    }

    #[test]
    fn block_doc_style_recognized() {
        let src = "/** outer */\n/*! inner */\n/* plain */\n";
        let comments = scan_comments(src);
        assert_eq!(comments.len(), 3);
        assert_eq!(comments[0].doc_style, DocStyle::Outer);
        assert_eq!(comments[1].doc_style, DocStyle::Inner);
        assert_eq!(comments[2].doc_style, DocStyle::None);
    }

    #[test]
    fn block_comment_nesting() {
        let src = "/* outer /* inner */ outer */ rest\n";
        let comments = scan_comments(src);
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].byte_range.end, src.find("rest").unwrap() - 1);
    }

    #[test]
    fn comment_inside_string_is_ignored() {
        let comments = scan_comments(r#"let s = "// not a comment";"#);
        assert!(comments.is_empty());
    }

    #[test]
    fn comment_inside_raw_string_is_ignored() {
        let comments = scan_comments(r####"let s = r#"// also not"#;"####);
        assert!(comments.is_empty());
    }

    #[test]
    fn lifetime_does_not_break_lexer() {
        let comments = scan_comments("fn f<'a>(x: &'a u32) -> &'a u32 { // ok\n x }\n");
        assert_eq!(comments.len(), 1);
        assert!(comments[0].body_trimmed.starts_with("ok"));
    }

    #[test]
    fn char_literal_with_escape_skipped() {
        let comments = scan_comments(
            r"let c = '\n'; // tail
",
        );
        assert_eq!(comments.len(), 1);
        assert!(comments[0].body_trimmed.starts_with("tail"));
    }

    #[test]
    fn category_inline_without_marker_flagged() {
        let src = "fn f() {\n    // foo\n}\n";
        let vs = run_all(src);
        assert_eq!(keys(&vs), vec!["fixture.rs:2:category"]);
    }

    #[test]
    fn leading_license_notice_is_preserved() {
        let src = "// Project\n// Copyright (c) 2026 Owner.\n// License, v. 2.0.\n\nfn f() {}\n";
        assert!(run_all(src).is_empty());

        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        assert!(apply_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src)).is_none());
    }

    #[test]
    fn ordinary_leading_comment_is_still_flagged() {
        let src = "// Generated by an agent.\n\nfn f() {}\n";
        assert_eq!(keys(&run_all(src)), vec!["fixture.rs:1:category"]);
    }

    #[test]
    fn category_standalone_prose_block_emits_one_finding() {
        let src = "fn f() {\n    // first line\n    // continuation\n}\n";
        let vs = run_all(src);
        assert_eq!(keys(&vs), vec!["fixture.rs:2:category"]);
    }

    #[test]
    fn category_marker_on_first_standalone_line_covers_continuations() {
        for marker in ["SAFETY: the guard is held", "xtask-lint-ignore: generated"] {
            let src = format!("fn f() {{\n    // {marker}\n    // continuation\n}}\n");
            let vs = run_all(&src);
            assert!(vs.is_empty(), "marker {marker}: {vs:?}");
        }
    }

    #[test]
    fn category_adjacent_trailing_comments_remain_independent() {
        let src = "fn f() {\n    let x = 1; // first\n    let y = 2; // second\n}\n";
        let vs = run_all(src);
        assert_eq!(
            keys(&vs),
            vec!["fixture.rs:2:category", "fixture.rs:3:category"]
        );
    }

    #[test]
    fn category_safety_marker_ok() {
        let src = "fn f() {\n    // SAFETY: invariant\n}\n";
        let vs = run_all(src);
        assert!(vs.is_empty(), "got: {vs:?}");
    }

    #[test]
    fn category_configured_custom_marker_ok() {
        let src = "fn f() {\n    let _ = 1; // project:owned-singleton\n}\n";
        let file = parse(src);

        let mut default_out = Vec::new();
        scan_file(&cfg(), "fixture.rs", src, &file, &mut default_out);
        assert_eq!(keys(&default_out), vec!["fixture.rs:2:category"]);

        let mut cfg_custom = cfg();
        cfg_custom
            .allowed_inline_markers
            .push("project:".to_owned());
        let mut custom_out = Vec::new();
        scan_file(&cfg_custom, "fixture.rs", src, &file, &mut custom_out);
        assert!(custom_out.is_empty(), "got: {custom_out:?}");
    }

    #[test]
    fn doc_comments_never_category() {
        let src = "//! file inner\n/// outer\n/** outer-block */\nstruct S;\n";
        let vs: Vec<_> = run_all(src)
            .into_iter()
            .filter(|v| v.key.contains("category"))
            .collect();
        assert!(vs.is_empty(), "got: {vs:?}");
    }

    #[test]
    fn block_without_marker_flagged() {
        let src = "fn f() {\n    /* quick note */\n}\n";
        let vs = run_all(src);
        assert_eq!(keys(&vs), vec!["fixture.rs:2:category"]);
    }

    #[test]
    fn size_inline_block_too_long() {
        let src = "fn f() {\n    // SAFETY: l1\n    // l2\n    // l3\n    // l4\n    // l5\n}\n";
        let vs = run_all(src);
        let size_keys: Vec<_> = vs
            .into_iter()
            .filter(|v| v.key.contains(":size:inline"))
            .map(|v| v.key)
            .collect();
        assert_eq!(size_keys, vec!["fixture.rs:2:size:inline"]);
    }

    #[test]
    fn size_inline_block_at_limit_ok() {
        let src = "fn f() {\n    // SAFETY: l1\n    // l2\n    // l3\n    // l4\n}\n";
        let vs: Vec<_> = run_all(src)
            .into_iter()
            .filter(|v| v.key.contains("size"))
            .collect();
        assert!(vs.is_empty(), "got: {vs:?}");
    }

    #[test]
    fn size_doc_block_too_long() {
        let src = doc_lines("///", 13, "struct S;\n");
        let vs: Vec<_> = run_all(&src)
            .into_iter()
            .filter(|v| v.key.contains(":size:doc"))
            .collect();
        assert_eq!(vs.len(), 1, "got: {vs:?}");
        assert_eq!(vs[0].severity, Severity::Deny);
    }

    #[test]
    fn size_doc_block_at_limit_ok() {
        let src = doc_lines("///", 12, "struct S;\n");
        let vs: Vec<_> = run_all(&src)
            .into_iter()
            .filter(|v| v.key.contains(":size:"))
            .collect();
        assert!(vs.is_empty(), "got: {vs:?}");
    }

    #[test]
    fn fix_keeps_an_oversized_file_header() {
        let src = doc_lines("//!", 13, "fn f() {}\n");
        assert!(fixed(&src).is_none());
        assert_eq!(keys(&run_all(&src)), ["fixture.rs:1:size:doc"]);
    }

    #[test]
    fn fix_leaves_an_oversized_item_doc_for_manual_review() {
        let src = doc_lines("///", 13, "struct S;\n");
        assert!(fixed(&src).is_none());
        assert!(
            run_all(&src).iter().any(|v| v.key.contains(":size:doc")),
            "still reported"
        );
    }

    #[test]
    fn fix_keeps_a_file_header_at_the_limit() {
        let src = doc_lines("//!", 12, "fn f() {}\n");
        assert!(fixed(&src).is_none());
    }

    #[test]
    fn a_fenced_example_does_not_count_toward_the_prose_cap() {
        let mut src = String::from("/// intro\n/// ```\n");
        for i in 0..20 {
            src.push_str(&format!("/// code {i}\n"));
        }
        src.push_str("/// ```\n/// outro\nstruct S;\n");
        assert!(
            run_all(&src).iter().all(|v| !v.key.contains(":size:doc")),
            "fenced lines are not prose"
        );
    }

    #[test]
    fn thirteen_prose_lines_fail_around_a_fence() {
        let mut src = doc_lines("///", 13, "");
        src.push_str("/// ```\n/// hidden\n/// ```\nstruct S;\n");
        assert!(
            run_all(&src).iter().any(|v| v.key.contains(":size:doc")),
            "prose over a dozen lines is still a deny"
        );
    }

    #[test]
    fn fix_leaves_oversized_markup_inline_blocks_for_manual_review() {
        let src =
            "fn f() {\n    // SAFETY: a\n    // b\n    // c\n    // d\n    // e\n    g();\n}\n";
        assert!(fixed(src).is_none());
        assert!(
            run_all(src).iter().any(|v| v.key.contains(":size:inline")),
            "still reported"
        );
    }

    #[test]
    fn a_prose_comment_fails_an_empty_baseline() {
        let src = "fn f() {\n    // narration\n}\n";
        let vs = run_all(src);
        assert_eq!(vs.len(), 1);
        assert!(vs[0].key.ends_with(":category"));
        assert_eq!(vs[0].severity, Severity::Deny);
        let diff = Baseline::default().diff(&vs);
        assert!(diff.has_failures());
        assert_eq!(diff.new_violations.len(), 1);
    }

    #[test]
    fn comment_density_is_not_reported() {
        let src = "fn f() {\n    let _ = 1;\n    // SAFETY: a\n    // SAFETY: b\n    // SAFETY: c\n    // SAFETY: d\n    let _ = 2;\n    let _ = 3;\n}\n";
        assert!(
            run_all(src).iter().all(|v| !v.key.contains("density")),
            "density is not a style gate"
        );
    }

    fn doc_lines(marker: &str, lines: usize, tail: &str) -> String {
        let mut src = String::new();
        for i in 0..lines {
            src.push_str(marker);
            src.push(' ');
            src.push_str(&i.to_string());
            src.push('\n');
        }
        src.push_str(tail);
        src
    }

    #[test]
    fn macro_rules_body_excluded() {
        let src =
            "macro_rules! m {\n    () => {\n        // not flagged inside macro body\n    };\n}\n";
        let vs = run_all(src);
        assert!(vs.is_empty(), "got: {vs:?}");
    }

    fn fixed(src: &str) -> Option<String> {
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        apply_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
    }

    #[test]
    fn a_comment_above_an_item_becomes_a_doc_comment() {
        let out = fixed("// the queue drains first\nfn f() {}\n");

        assert_eq!(
            out.as_deref(),
            Some("/// the queue drains first\nfn f() {}\n")
        );
    }

    #[test]
    fn a_comment_above_an_attribute_becomes_a_doc_comment() {
        let out = fixed("// the queue drains first\n#[inline]\nfn f() {}\n");

        assert_eq!(
            out.as_deref(),
            Some("/// the queue drains first\n#[inline]\nfn f() {}\n")
        );
    }

    #[test]
    fn every_line_of_a_block_above_an_item_converts() {
        let out = fixed("// first\n// second\nstruct S;\n");

        assert_eq!(out.as_deref(), Some("/// first\n/// second\nstruct S;\n"));
    }

    #[test]
    fn a_comment_above_a_field_becomes_a_doc_comment() {
        let out = fixed("struct S {\n    // the live edge\n    a: u8,\n}\n");

        assert_eq!(
            out.as_deref(),
            Some("struct S {\n    /// the live edge\n    a: u8,\n}\n")
        );
    }

    #[test]
    fn a_comment_above_a_statement_is_never_converted() {
        let out = fixed("fn f() {\n    // the queue drains first\n    g();\n}\n");

        assert!(
            out.as_deref().is_none_or(|s| !s.contains("///")),
            "a statement cannot carry a doc comment: {out:?}"
        );
    }

    #[test]
    fn fix_keeps_markers_on_any_line_above_items() {
        for marker in [
            "WHY: drain before reuse",
            "SAFETY: the owner holds the buffer",
            "INVARIANT: one reader",
            "ast-grep-ignore: rule",
            "xtask-lint-ignore: generated",
            "rustfmt::skip",
            "@generated",
            "region tests",
            "TODO: remove after migration",
        ] {
            for prefix in ["", "// Arrange\n", "// first\n"] {
                let src = format!("{prefix}// {marker}\nfn f() {{}}\n");
                assert!(fixed(&src).is_none(), "{src}");
            }
        }
    }

    #[test]
    fn fix_removes_only_complete_test_labels() {
        let src = "#[test]\nfn check() {\n    // Arrange:\n    let x = 1;\n    // ACT\n    let y = x;\n    // Assert.\n    assert_eq!(y, 1);\n}\n";
        let findings = run_all(src);
        assert_eq!(
            keys(&findings),
            [
                "fixture.rs:3:category",
                "fixture.rs:5:category",
                "fixture.rs:7:category"
            ]
        );
        assert!(findings.iter().all(|v| v.message.contains("--fix")));
        let out = fixed(src).expect("three labels");
        assert_eq!(
            out,
            "#[test]\nfn check() {\n    let x = 1;\n    let y = x;\n    assert_eq!(y, 1);\n}\n"
        );
        assert!(fixed(&out).is_none());
        assert!(run_all(&out).is_empty());
    }

    #[test]
    fn fix_drops_banners_before_doc_promotion() {
        for banner in [
            "// ----- Test helpers -----",
            "// === Tests ===",
            "// *** Setup ***",
            "// -----\n// === Helpers ===\n// -----",
        ] {
            let src = format!("{banner}\n#[test]\nfn check() {{}}\n");
            assert_eq!(fixed(&src).as_deref(), Some("#[test]\nfn check() {}\n"));
        }
    }

    #[test]
    fn fix_matches_narration_to_the_next_statement() {
        let src = "fn read() -> u8 {\n    // Step 1: Load data.\n    load_data();\n    // 2. Call check()\n    check();\n    // Create result\n    let result = 1;\n    // Return result.\n    result\n}\n";
        let out = fixed(src).expect("redundant steps");
        assert_eq!(
            out,
            "fn read() -> u8 {\n    load_data();\n    check();\n    let result = 1;\n    result\n}\n"
        );
        assert!(fixed(&out).is_none());
    }

    #[test]
    fn fix_preserves_context_and_ambiguous_steps() {
        for comment in [
            "Assert: the pointer stays valid",
            "Arrange for a single writer",
            "Act only after the lock drops",
            "--- Lock order ---",
            "Step 1: Load data before releasing the lock",
            "Step 2: Load metadata",
            "Call load_data() to pin the buffer",
            "Call load",
            "Create result",
            "Return result",
            "Arrange\n    // The buffer must outlive the reader.",
            "SAFETY: the owner holds the buffer\n    // Assert",
            "WHY: the queue drains first",
        ] {
            let src = format!("fn f() {{\n    // {comment}\n    load_data();\n}}\n");
            assert!(fixed(&src).is_none(), "{src}");
        }
    }

    #[test]
    fn fix_keeps_docs_literals_and_macro_definitions() {
        let src = "//! Arrange\n/// Assert\nfn f() {\n    let _ = cr#\"a\"b\n// Act\n\"#;\n    let _ = r#\"\n// Arrange\n\"#;\n}\nmacro_rules! m { () => {\n    // Assert\n    f();\n}; }\n";
        assert!(fixed(src).is_none());
        assert!(run_all(src).is_empty());
    }

    #[test]
    fn fix_preserves_line_endings_and_missing_final_newline() {
        let src = "fn f() {\r\n\t// Act\r\n\tf();\r\n}\r\n// ---";
        assert_eq!(fixed(src).as_deref(), Some("fn f() {\r\n\tf();\r\n}\r\n"));
    }

    #[test]
    fn excluded_path_skipped_in_run() {
        let cfg = CommentHygieneConfig {
            exclude_paths: vec!["**/build.rs".to_string()],
            ..Default::default()
        };
        let excludes = compile_globs(&cfg.exclude_paths);
        assert!(matches_any(&excludes, Path::new("crates/foo/build.rs")));
        assert!(!matches_any(&excludes, Path::new("crates/foo/src/lib.rs")));
    }

    #[test]
    fn fix_keeps_trailing_block_and_multiline_explanations() {
        let src = "fn f() {\n    // The tag and size follow RFC 6381.\n    // Keep both fields.\n    let x = 1; // Assert\n    let y = /* Act */ x;\n}\n";
        assert!(fixed(src).is_none());
        assert_eq!(run_all(src).len(), 3);
    }

    #[test]
    fn fix_uses_reported_lines_for_removal_and_promotion() {
        let src = "// the queue drains first\nfn f() {\n    // Arrange\n    let x = 1;\n    // Act\n    g(x);\n}\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let line = comments.last().expect("Act label").line_start;
        let out = apply_fix(src, &comments, &[], &file, &cfg(), &HashSet::from([line]));
        let expected =
            "// the queue drains first\nfn f() {\n    // Arrange\n    let x = 1;\n    g(x);\n}\n";
        assert_eq!(out.as_deref(), Some(expected));
    }
}
