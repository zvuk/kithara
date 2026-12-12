use std::{
    collections::{HashMap, HashSet},
    ops::Range,
};

use anyhow::Result;
use glob::Pattern;
use kithara_devtools_context::common::project::ProjectConfig;
use kithara_devtools_ratchet::{
    exclude::{apply_lint_excludes, cfg_test_module_globs},
    fix::FixOutcome,
    violation::{Report, Violation},
    walker::relative_to,
};
use syn::{File, ImplItem, Item, TraitItem, spanned::Spanned, visit, visit::Visit};

use super::{Check, Context, Fixer};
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
        let excludes = compile_excludes(&cfg.exclude_paths);
        let mut outcome = FixOutcome::default();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            if path_excluded(&excludes, &rel) {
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
        let excludes = compile_excludes(&cfg.exclude_paths);
        let mut violations = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            if path_excluded(&excludes, &rel) {
                continue;
            }
            let Some(src) = ctx.scan.source(path) else {
                continue;
            };
            let Ok(file) = ctx.scan.parse_file(path) else {
                continue;
            };
            scan_file(cfg, &rel, &src, &file, &mut violations);
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

/// First lines of the prose blocks the report shows, per file: the same
/// blocks `run` reports once the workspace's lint excludes drop test code and
/// excluded modules, so the fix removes nothing the report does not name.
fn reported_category_lines(ctx: &Context<'_>) -> Result<HashMap<String, HashSet<usize>>> {
    let cfg = &ctx.config.thresholds.comment_hygiene;
    let excludes = compile_excludes(&cfg.exclude_paths);
    let mut report = Report::default();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel = relative_to(ctx.workspace_root, path)
            .to_string_lossy()
            .replace('\\', "/");
        if path_excluded(&excludes, &rel) {
            continue;
        }
        let (Some(src), Ok(file)) = (ctx.scan.source(path), ctx.scan.parse_file(path)) else {
            continue;
        };
        let comments = scan_comments(&src);
        let visible = visible_comments(&src, &comments, &collect_macro_spans(&file));
        detect_category(cfg, &rel, &src, &visible, &mut report.violations);
    }
    let project = ProjectConfig::load(ctx.workspace_root)?;
    apply_lint_excludes(
        &mut report,
        &project.lint_exclude.paths,
        &project.lint_exclude.modules,
        &cfg_test_module_globs(ctx.workspace_root),
        ctx.workspace_root,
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

fn compile_excludes(patterns: &[String]) -> Vec<Pattern> {
    patterns
        .iter()
        .filter_map(|p| Pattern::new(p).ok())
        .collect()
}

fn path_excluded(patterns: &[Pattern], rel: &str) -> bool {
    patterns.iter().any(|p| p.matches(rel))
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

    detect_category(cfg, rel, src, &visible, out);
    detect_size(cfg, rel, &visible, out);
}

/// The comments the checks judge: everything outside macro bodies and the
/// leading license notice.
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
    /// Comment body without the opening `//`/`/*` and any closing `*/`,
    /// already trimmed of surrounding whitespace.
    body_trimmed: String,
    line_end: usize,
    /// 1-based inclusive line numbers.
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
            b'b' if at_token_start(bytes, pos) => {
                if let Some(next) = skip_byte_string_prefix(bytes, pos) {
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
        Some(b'!') if fourth != Some(b'!') => DocStyle::Inner,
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

fn skip_byte_string_prefix(bytes: &[u8], pos: usize) -> Option<usize> {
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

fn detect_category(
    cfg: &CommentHygieneConfig,
    rel: &str,
    src: &str,
    comments: &[&Comment],
    out: &mut Vec<Violation>,
) {
    for block in category_blocks(cfg, src, comments) {
        let c = block[0];
        let key = format!("{rel}:{}:category", c.line_start);
        let preview = preview_body(&c.body_trimmed);
        let kind = match c.kind {
            CommentKind::Line => "line",
            CommentKind::Block => "block",
        };
        let msg = format!(
            "{kind} comment carrying prose (`{preview}`); a comment survives only \
             as a doc comment on the item it documents - move it to `///`, fold it \
             into the code's shape, or remove it. Inline `//` is reserved for \
             machine markup ({})",
            cfg.allowed_inline_markers.join(", "),
        );
        out.push(Violation::deny(consts::ID, key, msg));
    }
}

/// The prose the documentation rule forbids, one entry per comment a reader
/// sees: a standalone plain `//` line with the lines that continue it, or a
/// lone trailing or block comment. A marker on the first line covers the
/// whole block.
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

fn detect_size(
    cfg: &CommentHygieneConfig,
    rel: &str,
    comments: &[&Comment],
    out: &mut Vec<Violation>,
) {
    for run in comment_runs(comments) {
        let doc = matches!(run[0].doc_style, DocStyle::Outer | DocStyle::Inner);
        let (lines, limit, suffix, label) = if doc {
            (
                prose_lines(&run),
                cfg.doc_block_max_lines,
                "size:doc",
                "doc-comment prose",
            )
        } else {
            let lines = run
                .iter()
                .map(|comment| comment.line_end - comment.line_start + 1)
                .sum();
            (
                lines,
                cfg.inline_max_lines,
                "size:inline",
                "inline comment block",
            )
        };
        if lines > limit {
            let key = format!("{rel}:{}:{suffix}", run[0].line_start);
            let msg = if doc {
                format!(
                    "{label} spans {lines} lines (limit {limit}); fenced examples are not counted. \
                     Shorten the prose or move the contract to the owning crate `README.md`"
                )
            } else {
                format!(
                    "{label} spans {lines} lines (limit {limit}); a `SAFETY:` note stays within \
                     four lines"
                )
            };
            out.push(Violation::deny(consts::ID, key, msg));
        }
    }
}

/// Prose lines in a doc run. A balanced fenced example does not count. An
/// unclosed fence counts as the whole run, so a missing closer cannot hide prose.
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

/// Start lines of everything that can carry a doc comment. A statement cannot,
/// which is why a comment inside a function body has no doc position to move to
/// and has to be answered by the code instead.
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

/// Consecutive standalone plain `//` lines, grouped as one comment the way a
/// reader sees them.
fn standalone_blocks<'a>(src: &str, comments: &'a [Comment]) -> Vec<Vec<&'a Comment>> {
    let mut out: Vec<Vec<&Comment>> = Vec::new();
    for c in comments {
        if !is_standalone_plain_line(src, c) {
            continue;
        }
        match out.last_mut() {
            Some(last)
                if last
                    .last()
                    .is_some_and(|prev| prev.line_end + 1 == c.line_start) =>
            {
                last.push(c);
            }
            _ => out.push(vec![c]),
        }
    }
    out
}

/// Byte offsets at which inserting one `/` promotes a comment to a doc comment.
fn conversion_targets(
    src: &str,
    comments: &[Comment],
    file: &File,
    macro_spans: &[Range<usize>],
    cfg: &CommentHygieneConfig,
) -> Vec<usize> {
    let doc_lines = collect_doc_target_lines(file);
    let license = leading_license_range(src, comments);
    let mut out = Vec::new();
    for block in standalone_blocks(src, comments) {
        let (Some(first), Some(last)) = (block.first(), block.last()) else {
            continue;
        };
        if !doc_lines.contains(&(last.line_end + 1)) {
            continue;
        }
        if has_allowed_marker(&first.body_trimmed, &cfg.allowed_inline_markers) {
            continue;
        }
        if cfg
            .prose_markers
            .iter()
            .any(|marker| first.body_trimmed.starts_with(marker.as_str()))
        {
            continue;
        }
        if block.iter().any(|c| {
            inside_any(c.byte_range.start, macro_spans)
                || license
                    .as_ref()
                    .is_some_and(|range| contains(range, &c.byte_range))
        }) {
            continue;
        }
        out.extend(block.iter().map(|c| c.byte_range.start + 2));
    }
    out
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

/// Promote each prose block that sits above an item to a doc comment, remove
/// every other reported prose block whole, and delete oversized `//!` file
/// headers whole: a comment survives only as short documentation. `reported`
/// holds the first lines of the category blocks the report names, so code the
/// report excludes keeps its prose comments.
fn apply_fix(
    src: &str,
    comments: &[Comment],
    macro_spans: &[Range<usize>],
    file: &File,
    cfg: &CommentHygieneConfig,
    reported: &HashSet<usize>,
) -> Option<String> {
    let converted = conversion_targets(src, comments, file, macro_spans, cfg);
    let promoted: HashSet<usize> = converted.iter().map(|at| at - 2).collect();
    let mut edits: Vec<Edit> = converted.into_iter().map(Edit::Convert).collect();
    let visible = visible_comments(src, comments, macro_spans);
    for block in category_blocks(cfg, src, &visible) {
        let first = block[0];
        if !reported.contains(&first.line_start) || promoted.contains(&first.byte_range.start) {
            continue;
        }
        edits.extend(
            block
                .iter()
                .map(|c| Edit::Remove(removal_range(src, &c.byte_range))),
        );
    }
    edits.extend(size_remove_edits(cfg, src, &visible));
    apply_edits(src, edits)
}

/// Delete each contiguous `//!` run that exceeds the doc size limit. Those are
/// file and module headers: a truncated stump is still prose junk, so the fix
/// drops the whole block. Oversized outer `///` stays report-only — deleting
/// it would strip `# Errors` contracts that clippy requires on `Result`
/// APIs, and inventing a replacement is a judgment pass. Whitelisted inline
/// markup and `/* */` blocks also stay report-only.
fn size_remove_edits(cfg: &CommentHygieneConfig, src: &str, comments: &[&Comment]) -> Vec<Edit> {
    let mut edits = Vec::new();
    for run in comment_runs(comments) {
        if run[0].kind != CommentKind::Line || run[0].doc_style != DocStyle::Inner {
            continue;
        }
        if prose_lines(&run) <= cfg.doc_block_max_lines {
            continue;
        }
        edits.extend(
            run.iter()
                .map(|c| Edit::Remove(removal_range(src, &c.byte_range))),
        );
    }
    edits
}

/// Contiguous same-style line-comment runs (and each block comment alone), in
/// source order — the same grouping `detect_size` measures.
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

#[cfg(test)]
fn apply_category_fix(
    src: &str,
    comments: &[Comment],
    macro_spans: &[Range<usize>],
    file: &File,
    cfg: &CommentHygieneConfig,
    reported: &HashSet<usize>,
) -> Option<String> {
    apply_fix(src, comments, macro_spans, file, cfg, reported)
}

fn is_standalone_line(src: &str, comment_start: usize) -> bool {
    let line_start = src[..comment_start].rfind('\n').map_or(0, |idx| idx + 1);
    src[line_start..comment_start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
}

fn removal_range(src: &str, comment: &Range<usize>) -> Range<usize> {
    let bytes = src.as_bytes();
    let mut start = comment.start;
    while start > 0 && matches!(bytes[start - 1], b' ' | b'\t') {
        start -= 1;
    }
    let line_start = src[..start].rfind('\n').map_or(0, |idx| idx + 1);
    let leading_only = src[line_start..start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t');
    let mut end = comment.end;
    if leading_only && end < bytes.len() && bytes[end] == b'\n' {
        end += 1;
        return line_start..end;
    }
    start..comment.end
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

    /// First lines of every prose block in `src`, as if the report kept them all.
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
        assert!(
            apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
                .is_none()
        );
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
        // A project-specific marker is config-driven: flagged with the
        // default markers, accepted once the project adds it to the
        // allowed list (here, a neutral example marker prefix).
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
    fn fix_deletes_an_oversized_file_header_whole() {
        let src = doc_lines("//!", 13, "fn f() {}\n");
        assert_eq!(fixed(&src).as_deref(), Some("fn f() {}\n"));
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
        apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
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
    fn a_prose_marker_above_an_item_is_removed_not_promoted() {
        let out = fixed("// WHY: the queue drains first\nfn f() {}\n");

        assert_eq!(out.as_deref(), Some("fn f() {}\n"));
    }

    #[test]
    fn a_trailing_comment_is_never_converted() {
        let out = fixed("struct S;\nfn f() { let x = 5; }\n");

        assert!(out.is_none(), "got: {out:?}");
    }

    #[test]
    fn fix_removes_inline_without_marker() {
        let src = "fn f() {\n    // foo\n    let x = 1;\n}\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let out = apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
            .expect("fix");
        assert_eq!(out, "fn f() {\n    let x = 1;\n}\n");
    }

    #[test]
    fn fix_keeps_safety_marker() {
        let src = "fn f() {\n    // SAFETY: invariant\n    let x = 1;\n}\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let out = apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src));
        assert!(out.is_none());
    }

    #[test]
    fn fix_strips_trailing_comment() {
        let src = "fn f() {\n    let x = 5; // unused\n}\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let out = apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
            .expect("fix");
        assert_eq!(out, "fn f() {\n    let x = 5;\n}\n");
    }

    #[test]
    fn fix_idempotent() {
        let src = "fn f() {\n    // foo\n    let x = 1; // bar\n    // SAFETY: keep\n}\n";
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let comments = scan_comments(src);
        let after_first =
            apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
                .expect("first pass");
        let comments_2 = scan_comments(&after_first);
        let file_2 = parse(&after_first);
        let macros_2 = collect_macro_spans(&file_2);
        let after_second = apply_category_fix(
            &after_first,
            &comments_2,
            &macros_2,
            &file_2,
            &cfg(),
            &all_reported(&after_first),
        );
        assert!(after_second.is_none(), "second pass should be a no-op");
    }

    #[test]
    fn fix_preserves_doc_blocks() {
        let src = "//! file doc\n/// outer doc\nfn f() { let _ = 1; }\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let out = apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src));
        assert!(out.is_none());
    }

    #[test]
    fn fix_handles_multiple_removals() {
        let src = "fn f() {\n    // a\n    let x = 1;\n    // b\n    let y = 2;\n    // c\n    let z = 3;\n}\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let out = apply_category_fix(src, &comments, &macros, &file, &cfg(), &all_reported(src))
            .expect("fix");
        assert_eq!(
            out,
            "fn f() {\n    let x = 1;\n    let y = 2;\n    let z = 3;\n}\n"
        );
    }

    #[test]
    fn excluded_path_skipped_in_run() {
        let cfg = CommentHygieneConfig {
            exclude_paths: vec!["**/build.rs".to_string()],
            ..Default::default()
        };
        let excludes = compile_excludes(&cfg.exclude_paths);
        assert!(path_excluded(&excludes, "crates/foo/build.rs"));
        assert!(!path_excluded(&excludes, "crates/foo/src/lib.rs"));
    }

    #[test]
    fn fix_removes_a_multi_line_prose_block_whole() {
        let src = "fn f() {\n    // a long explanation that runs onto the next line, so\n    // wrap up\n    let x = 1;\n}\n";
        assert_eq!(fixed(src).as_deref(), Some("fn f() {\n    let x = 1;\n}\n"));
    }

    #[test]
    fn fix_removes_prose_whatever_it_mentions() {
        let src = "fn f() {\n    // ES_Descriptor (tag, size) per RFC 6381, see `foo`\n    let x = 1;\n    /* quick note */\n    let y = 2;\n}\n";
        assert_eq!(
            fixed(src).as_deref(),
            Some("fn f() {\n    let x = 1;\n    let y = 2;\n}\n")
        );
    }

    #[test]
    fn fix_keeps_a_block_the_report_excludes() {
        let src = "fn f() {\n    // kept: the report drops this code\n    let x = 1;\n    // removed\n    let y = 2;\n}\n";
        let comments = scan_comments(src);
        let file = parse(src);
        let macros = collect_macro_spans(&file);
        let out = apply_category_fix(src, &comments, &macros, &file, &cfg(), &HashSet::from([4]));
        assert_eq!(
            out.as_deref(),
            Some(
                "fn f() {\n    // kept: the report drops this code\n    let x = 1;\n    let y = 2;\n}\n"
            )
        );
    }

    #[test]
    fn fix_still_removes_independent_trailing_comments_on_adjacent_lines() {
        let src = "fn f() {\n    let x = 1; // a\n    let y = 2; // b\n}\n";
        let out = fixed(src).expect("fix");
        assert_eq!(out, "fn f() {\n    let x = 1;\n    let y = 2;\n}\n");
    }
}
