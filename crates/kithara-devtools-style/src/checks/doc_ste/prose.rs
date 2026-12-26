use std::{
    iter::{Enumerate, Peekable},
    path::Path,
    slice::Iter,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UnitKind {
    BulletItem,
    Heading,
    OrderedStep,
    Paragraph,
    TableCell,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ProseUnit {
    pub(super) raw: String,
    pub(super) text: String,
    pub(super) kind: UnitKind,
    pub(super) line: usize,
}

struct OpenUnit {
    kind: UnitKind,
    lines: Vec<String>,
    start_line: usize,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RustDocKind {
    Inner,
    Outer,
}

/// Extracts prose units and Rust inline `//` comments while preserving
/// 1-based source line numbers.
pub(super) fn extract_for_check(rel: &str, src: &str) -> (Vec<ProseUnit>, Vec<(usize, String)>) {
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("rs") => extract_rust_comments(src),
        Some(language @ ("swift" | "kt" | "kts")) => (
            extract_mobile_doc_units(src, matches!(language, "kt" | "kts")),
            Vec::new(),
        ),
        _ => {
            let lines: Vec<(usize, &str)> =
                src.lines().enumerate().map(|(i, l)| (i + 1, l)).collect();
            (extract_markdown_lines(&lines, true), Vec::new())
        }
    }
}

fn extract_rust_comments(src: &str) -> (Vec<ProseUnit>, Vec<(usize, String)>) {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    let mut line = 1usize;
    let mut at_line_start = true;
    let mut docs: Vec<(usize, RustDocKind, &str)> = Vec::new();
    let mut inlines: Vec<(usize, String)> = Vec::new();

    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\n' {
            pos += 1;
            line += 1;
            at_line_start = true;
            continue;
        }
        if at_line_start && matches!(b, b' ' | b'\t' | b'\r') {
            pos += 1;
            continue;
        }
        if b == b'/' && peek(bytes, pos + 1) == Some(b'/') {
            let line_end = find_line_end(bytes, pos);
            let comment = &src[pos..line_end];
            if at_line_start && let Some((kind, body)) = parse_rust_doc_line(comment) {
                docs.push((line, kind, body));
            } else if let Some(body) = parse_rust_inline_line(comment) {
                let sanitized = sanitize_inline(body);
                if !sanitized.is_empty() {
                    inlines.push((line, sanitized));
                }
            }
            pos = line_end;
            at_line_start = false;
            continue;
        }
        if b == b'/' && peek(bytes, pos + 1) == Some(b'*') {
            let (next_pos, next_line) = skip_rust_block_comment(bytes, pos, line);
            pos = next_pos;
            line = next_line;
            at_line_start = false;
            continue;
        }
        if b == b'"' {
            let (next_pos, next_line) = skip_quoted(bytes, pos, line);
            pos = next_pos;
            line = next_line;
            at_line_start = false;
            continue;
        }
        if b == b'\'' {
            let (next_pos, next_line) = skip_rust_char_or_lifetime(bytes, pos, line);
            pos = next_pos;
            line = next_line;
            at_line_start = false;
            continue;
        }
        if is_raw_string_start(bytes, pos) {
            let (next_pos, next_line) = skip_rust_raw_string(bytes, pos, line);
            pos = next_pos;
            line = next_line;
            at_line_start = false;
            continue;
        }
        at_line_start = false;
        pos = advance_char(src, pos);
    }

    let mut units = Vec::new();
    let mut run: Vec<(usize, &str)> = Vec::new();
    let mut run_kind: Option<RustDocKind> = None;
    let mut last_line = 0usize;
    for (doc_line, kind, body) in docs {
        if run_kind != Some(kind) || doc_line != last_line + 1 {
            if !run.is_empty() {
                units.extend(extract_markdown_lines(&run, false));
                run.clear();
            }
            run_kind = Some(kind);
        }
        run.push((doc_line, body));
        last_line = doc_line;
    }
    if !run.is_empty() {
        units.extend(extract_markdown_lines(&run, false));
    }
    (units, inlines)
}

fn parse_rust_inline_line(slice: &str) -> Option<&str> {
    let rest = slice.strip_prefix("//")?;
    if rest.starts_with('/') && !rest.starts_with("//") {
        return None;
    }
    if rest.starts_with('!') && !rest.starts_with("!!") {
        return None;
    }
    let body = rest.trim();
    if body.is_empty()
        || body.starts_with("SAFETY:")
        || body.starts_with("ast-grep-ignore:")
        || body.starts_with("xtask-lint-ignore:")
        || body.starts_with("Copyright")
        || body.starts_with("SPDX")
        || body.contains("Source Code Form")
        || body.contains("You can obtain one at")
    {
        return None;
    }
    Some(body)
}

fn parse_rust_doc_line(slice: &str) -> Option<(RustDocKind, &str)> {
    let bytes = slice.as_bytes();
    let third = bytes.get(2).copied()?;
    let fourth = bytes.get(3).copied();
    let kind = match third {
        b'/' if fourth != Some(b'/') => RustDocKind::Outer,
        b'!' if fourth != Some(b'!') => RustDocKind::Inner,
        _ => return None,
    };
    let rest = &slice[3..];
    let body = rest.strip_prefix(' ').unwrap_or(rest);
    Some((kind, body))
}

fn extract_mobile_doc_units(src: &str, kotlin: bool) -> Vec<ProseUnit> {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    let mut line = 1usize;
    let mut at_line_start = true;
    let mut units = Vec::new();
    let mut line_run: Vec<(usize, &str)> = Vec::new();
    let mut last_doc_line = 0usize;

    while pos < bytes.len() {
        let b = bytes[pos];
        if b == b'\n' {
            pos += 1;
            line += 1;
            at_line_start = true;
            continue;
        }
        if at_line_start && matches!(b, b' ' | b'\t' | b'\r') {
            pos += 1;
            continue;
        }
        if b == b'/' && peek(bytes, pos + 1) == Some(b'/') {
            let line_end = find_line_end(bytes, pos);
            if at_line_start
                && peek(bytes, pos + 2) == Some(b'/')
                && peek(bytes, pos + 3) != Some(b'/')
            {
                let rest = &src[pos + 3..line_end];
                let body = rest.strip_prefix(' ').unwrap_or(rest);
                if !line_run.is_empty() && line != last_doc_line + 1 {
                    units.extend(extract_mobile_block_lines(&line_run));
                    line_run.clear();
                }
                line_run.push((line, body));
                last_doc_line = line;
            }
            pos = line_end;
            at_line_start = false;
            continue;
        }
        if b == b'/' && peek(bytes, pos + 1) == Some(b'*') {
            if !line_run.is_empty() {
                units.extend(extract_mobile_block_lines(&line_run));
                line_run.clear();
            }
            let is_doc = peek(bytes, pos + 2) == Some(b'*') && peek(bytes, pos + 3) != Some(b'/');
            let (next_pos, next_line) = find_block_comment_end(bytes, pos, line);
            if is_doc {
                let closed = next_pos >= 2
                    && peek(bytes, next_pos - 2) == Some(b'*')
                    && peek(bytes, next_pos - 1) == Some(b'/');
                let inner_end = if closed { next_pos - 2 } else { next_pos }.max(pos + 3);
                let block_lines = mobile_block_lines(&src[pos + 3..inner_end], line);
                units.extend(extract_mobile_block_lines(&block_lines));
            }
            pos = next_pos;
            line = next_line;
            at_line_start = false;
            continue;
        }
        if matches!(b, b'"' | b'\'') || (kotlin && b == b'`') {
            let (next_pos, next_line) = if b == b'"'
                && peek(bytes, pos + 1) == Some(b'"')
                && peek(bytes, pos + 2) == Some(b'"')
            {
                skip_triple_quoted(bytes, pos, line)
            } else {
                skip_quoted(bytes, pos, line)
            };
            pos = next_pos;
            line = next_line;
            at_line_start = false;
            continue;
        }
        at_line_start = false;
        pos = advance_char(src, pos);
    }
    if !line_run.is_empty() {
        units.extend(extract_mobile_block_lines(&line_run));
    }
    units
}

fn mobile_block_lines(inner: &str, start_line: usize) -> Vec<(usize, &str)> {
    inner
        .split('\n')
        .enumerate()
        .map(|(offset, raw)| {
            let trimmed = raw.trim_start();
            let stripped = trimmed
                .strip_prefix("* ")
                .or_else(|| trimmed.strip_prefix('*'))
                .unwrap_or(trimmed);
            (start_line + offset, stripped)
        })
        .collect()
}

fn extract_mobile_block_lines(lines: &[(usize, &str)]) -> Vec<ProseUnit> {
    let owned: Vec<(usize, String)> = lines
        .iter()
        .map(|&(line_no, raw)| (line_no, normalize_mobile_tag(raw)))
        .collect();
    let borrowed: Vec<(usize, &str)> = owned
        .iter()
        .map(|(line_no, text)| (*line_no, text.as_str()))
        .collect();
    extract_markdown_lines(&borrowed, false)
}

fn normalize_mobile_tag(raw: &str) -> String {
    let trimmed = raw.trim_start();
    for tag in [
        "@param ",
        "@return ",
        "@throws ",
        "@see ",
        "@property ",
        "@constructor ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(tag) {
            let body = if matches!(tag, "@param " | "@throws " | "@property ") {
                rest.split_once(char::is_whitespace)
                    .map_or("", |(_, after)| after.trim())
            } else {
                rest.trim()
            };
            return format!("- {body}");
        }
    }
    for prefix in ["- Parameter ", "- Returns:", "- Throws:"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let body = if prefix == "- Parameter " {
                rest.split_once(':')
                    .map_or_else(|| rest.trim(), |(_, after)| after.trim())
            } else {
                rest.trim()
            };
            return format!("- {body}");
        }
    }
    if trimmed == "- Parameters:" {
        return String::new();
    }
    raw.to_owned()
}

fn peek(bytes: &[u8], idx: usize) -> Option<u8> {
    bytes.get(idx).copied()
}

fn find_line_end(bytes: &[u8], start: usize) -> usize {
    let mut pos = start;
    while pos < bytes.len() && bytes[pos] != b'\n' {
        pos += 1;
    }
    pos
}

fn advance_char(src: &str, pos: usize) -> usize {
    let ch = src[pos..].chars().next().unwrap_or(' ');
    pos + ch.len_utf8()
}

fn is_raw_string_start(bytes: &[u8], pos: usize) -> bool {
    let prev_ident = pos
        .checked_sub(1)
        .is_some_and(|i| bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_');
    if prev_ident {
        return false;
    }
    let start = if bytes[pos] == b'r' {
        pos + 1
    } else if matches!(bytes[pos], b'b' | b'c') && peek(bytes, pos + 1) == Some(b'r') {
        pos + 2
    } else {
        return false;
    };
    let mut p = start;
    while p < bytes.len() && bytes[p] == b'#' {
        p += 1;
    }
    peek(bytes, p) == Some(b'"')
}

fn skip_rust_raw_string(bytes: &[u8], start: usize, mut line: usize) -> (usize, usize) {
    let mut p = if bytes[start] == b'r' {
        start + 1
    } else {
        start + 2
    };
    let mut hashes = 0usize;
    while p < bytes.len() && bytes[p] == b'#' {
        hashes += 1;
        p += 1;
    }
    p += 1;
    while p < bytes.len() {
        if bytes[p] == b'\n' {
            line += 1;
        }
        if bytes[p] == b'"' {
            let end = p + 1 + hashes;
            if end <= bytes.len() && (1..=hashes).all(|i| bytes[p + i] == b'#') {
                return (end, line);
            }
        }
        p += 1;
    }
    (bytes.len(), line)
}

fn skip_quoted(bytes: &[u8], start: usize, mut line: usize) -> (usize, usize) {
    let quote = bytes[start];
    let mut p = start + 1;
    while p < bytes.len() {
        match bytes[p] {
            b'\\' if p + 1 < bytes.len() => {
                if bytes[p + 1] == b'\n' {
                    line += 1;
                }
                p += 2;
            }
            b'\n' => {
                line += 1;
                p += 1;
            }
            byte if byte == quote => return (p + 1, line),
            _ => p += 1,
        }
    }
    (bytes.len(), line)
}

fn skip_triple_quoted(bytes: &[u8], start: usize, mut line: usize) -> (usize, usize) {
    let mut p = start + 3;
    while p < bytes.len() {
        if bytes[p] == b'\n' {
            line += 1;
        }
        if bytes[p] == b'"' && peek(bytes, p + 1) == Some(b'"') && peek(bytes, p + 2) == Some(b'"')
        {
            return (p + 3, line);
        }
        p += 1;
    }
    (bytes.len(), line)
}

fn skip_rust_char_or_lifetime(bytes: &[u8], start: usize, line: usize) -> (usize, usize) {
    let body = start + 1;
    if body >= bytes.len() {
        return (bytes.len(), line);
    }
    if bytes[body] == b'\n' {
        return (body, line);
    }
    if bytes[body] == b'\\' {
        let Some(end) = skip_rust_char_escape(bytes, body + 1) else {
            return (body, line);
        };
        if peek(bytes, end) == Some(b'\'') {
            return (end + 1, line);
        }
        return (body, line);
    }
    let end = (body + 5).min(bytes.len());
    let mut p = body;
    while p < end {
        if bytes[p] == b'\'' {
            return (p + 1, line);
        }
        if bytes[p] == b'\n' {
            break;
        }
        p += 1;
    }
    (body, line)
}

fn skip_rust_char_escape(bytes: &[u8], start: usize) -> Option<usize> {
    let first = *bytes.get(start)?;
    match first {
        b'\n' => None,
        b'x' => {
            let hi = *bytes.get(start + 1)?;
            let lo = *bytes.get(start + 2)?;
            if hi.is_ascii_hexdigit() && lo.is_ascii_hexdigit() {
                Some(start + 3)
            } else {
                None
            }
        }
        b'u' if peek(bytes, start + 1) == Some(b'{') => {
            let mut p = start + 2;
            let mut digits = 0usize;
            while p < bytes.len() {
                match bytes[p] {
                    b'}' if digits > 0 => return Some(p + 1),
                    b if b.is_ascii_hexdigit() || b == b'_' => {
                        if b.is_ascii_hexdigit() {
                            digits += 1;
                        }
                        p += 1;
                    }
                    _ => return None,
                }
            }
            None
        }
        _ => Some(start + 1),
    }
}

fn skip_rust_block_comment(bytes: &[u8], start: usize, mut line: usize) -> (usize, usize) {
    let mut depth = 1usize;
    let mut p = start + 2;
    while p < bytes.len() && depth > 0 {
        if bytes[p] == b'\n' {
            line += 1;
            p += 1;
            continue;
        }
        if bytes[p] == b'/' && peek(bytes, p + 1) == Some(b'*') {
            depth += 1;
            p += 2;
        } else if bytes[p] == b'*' && peek(bytes, p + 1) == Some(b'/') {
            depth -= 1;
            p += 2;
        } else {
            p += 1;
        }
    }
    (p, line)
}

fn find_block_comment_end(bytes: &[u8], start: usize, mut line: usize) -> (usize, usize) {
    let mut depth = 1usize;
    let mut p = start + 2;
    while p < bytes.len() && depth > 0 {
        if bytes[p] == b'\n' {
            line += 1;
            p += 1;
            continue;
        }
        if bytes[p] == b'/' && peek(bytes, p + 1) == Some(b'*') {
            depth += 1;
            p += 2;
        } else if bytes[p] == b'*' && peek(bytes, p + 1) == Some(b'/') {
            depth -= 1;
            p += 2;
        } else {
            p += 1;
        }
    }
    (p, line)
}

/// Extracts prose units from Markdown lines while keeping each line's 1-based
/// source line number.
fn extract_markdown_lines(
    raw_lines: &[(usize, &str)],
    skip_yaml_frontmatter: bool,
) -> Vec<ProseUnit> {
    let mut lines = raw_lines.iter().enumerate().peekable();
    if skip_yaml_frontmatter
        && let Some((_, (_, first))) = lines.peek()
        && first.trim_end() == "---"
    {
        skip_frontmatter(&mut lines);
    }

    let mut units = Vec::new();
    let mut open: Option<OpenUnit> = None;
    let mut fence: Option<(char, usize)> = None;
    let mut in_comment = false;

    for (_, &(line_no, raw)) in lines {
        if let Some((delim, count)) = fence {
            if is_closing_fence(raw, delim, count) {
                fence = None;
            }
            continue;
        }
        if in_comment {
            if raw.contains("-->") {
                in_comment = false;
            }
            continue;
        }

        let trimmed = raw.trim();
        if trimmed.is_empty() {
            flush_open(&mut open, &mut units);
            continue;
        }
        if let Some((delim, count)) = opening_fence(raw) {
            flush_open(&mut open, &mut units);
            fence = Some((delim, count));
            continue;
        }
        if starts_html_comment(trimmed) {
            flush_open(&mut open, &mut units);
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if is_thematic_break(trimmed)
            || is_standalone_html_layout(trimmed)
            || is_reference_link_def(trimmed)
        {
            flush_open(&mut open, &mut units);
            continue;
        }
        if let Some(cells) = extract_html_table_cells(trimmed) {
            flush_open(&mut open, &mut units);
            for cell in cells {
                push_unit(&mut units, UnitKind::TableCell, line_no, &cell);
            }
            continue;
        }
        if is_indented_code(raw) {
            if let Some(current) = open.as_mut()
                && matches!(current.kind, UnitKind::BulletItem | UnitKind::OrderedStep)
            {
                current.lines.push(trimmed.to_owned());
            } else {
                flush_open(&mut open, &mut units);
            }
            continue;
        }
        if let Some(heading) = strip_atx_heading(trimmed) {
            flush_open(&mut open, &mut units);
            push_unit(&mut units, UnitKind::Heading, line_no, heading);
            continue;
        }
        if is_markdown_table_row(trimmed) {
            flush_open(&mut open, &mut units);
            if !is_markdown_table_separator(trimmed) {
                for cell in split_markdown_table_cells(trimmed) {
                    push_unit(&mut units, UnitKind::TableCell, line_no, &cell);
                }
            }
            continue;
        }
        if let Some(item) = strip_ordered_marker(trimmed) {
            flush_open(&mut open, &mut units);
            open = Some(OpenUnit {
                kind: UnitKind::OrderedStep,
                lines: vec![item.to_owned()],
                start_line: line_no,
            });
            continue;
        }
        if let Some(item) = strip_bullet_marker(trimmed) {
            flush_open(&mut open, &mut units);
            open = Some(OpenUnit {
                kind: UnitKind::BulletItem,
                lines: vec![item.to_owned()],
                start_line: line_no,
            });
            continue;
        }
        let body = strip_blockquote_prefix(trimmed);
        if body.is_empty() {
            flush_open(&mut open, &mut units);
            continue;
        }
        if let Some(current) = open.as_mut() {
            current.lines.push(body.to_owned());
        } else {
            open = Some(OpenUnit {
                kind: UnitKind::Paragraph,
                lines: vec![body.to_owned()],
                start_line: line_no,
            });
        }
    }
    flush_open(&mut open, &mut units);
    units
}

type NumberedLineIter<'a, 'b> = Peekable<Enumerate<Iter<'a, (usize, &'b str)>>>;

fn skip_frontmatter(lines: &mut NumberedLineIter<'_, '_>) {
    lines.next();
    for (_, (_, line)) in lines.by_ref() {
        if line.trim_end() == "---" {
            break;
        }
    }
}

fn is_reference_link_def(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('[') else {
        return false;
    };
    let Some(close) = rest.find("]:") else {
        return false;
    };
    if close == 0 || rest[..close].contains('\n') {
        return false;
    }
    let after = &rest[close + 2..];
    after.is_empty() || after.starts_with([' ', '\t'])
}

fn flush_open(open: &mut Option<OpenUnit>, units: &mut Vec<ProseUnit>) {
    let Some(current) = open.take() else {
        return;
    };
    let joined = current.lines.join(" ");
    push_unit(units, current.kind, current.start_line, &joined);
}

fn push_unit(units: &mut Vec<ProseUnit>, kind: UnitKind, line: usize, raw: &str) {
    let text = sanitize_inline(raw);
    if !text.is_empty() {
        let raw = raw.to_owned();
        units.push(ProseUnit {
            raw,
            text,
            kind,
            line,
        });
    }
}

fn fence_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim_start_matches(' ');
    (raw.len() - trimmed.len() <= 3 && !trimmed.starts_with('\t')).then_some(trimmed)
}

fn opening_fence(raw: &str) -> Option<(char, usize)> {
    let trimmed = fence_prefix(raw)?;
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
    Some((delim, count))
}

fn is_closing_fence(raw: &str, delim: char, open_count: usize) -> bool {
    let Some(trimmed) = fence_prefix(raw) else {
        return false;
    };
    let count = trimmed.chars().take_while(|&ch| ch == delim).count();
    count >= open_count && trimmed[count..].trim_matches([' ', '\t']).is_empty()
}

fn starts_html_comment(trimmed: &str) -> bool {
    trimmed.starts_with("<!--")
}

fn is_thematic_break(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let mut chars = compact.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.all(|ch| ch == first)
}

fn is_standalone_html_layout(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("<tr") {
        return false;
    }
    [
        "<div",
        "</div",
        "<img",
        "<p>",
        "<p ",
        "</p>",
        "<table",
        "</table",
        "<br",
        "<details",
        "</details",
        "<summary",
        "</summary",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn is_indented_code(raw: &str) -> bool {
    raw.starts_with('\t') || raw.starts_with("    ")
}

fn strip_atx_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.is_empty() {
        return Some("");
    }
    let after = rest.strip_prefix([' ', '\t'])?;
    Some(after.trim_end_matches('#').trim())
}

fn is_markdown_table_row(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 2
}

fn is_markdown_table_separator(trimmed: &str) -> bool {
    trimmed
        .chars()
        .all(|ch| matches!(ch, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_markdown_table_cells(trimmed: &str) -> Vec<String> {
    let inner = trimmed
        .strip_prefix('|')
        .and_then(|s| s.strip_suffix('|'))
        .unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_ticks = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'|' {
            current.push('|');
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if in_ticks == 0 {
                in_ticks = count;
            } else if in_ticks == count {
                in_ticks = 0;
            }
            current.push_str(&inner[i..i + count]);
            i += count;
            continue;
        }
        if bytes[i] == b'|' && in_ticks == 0 {
            let cell = current.trim();
            if !cell.is_empty() {
                cells.push(cell.to_owned());
            }
            current.clear();
            i += 1;
            continue;
        }
        let ch = inner[i..].chars().next().unwrap_or(' ');
        current.push(ch);
        i += ch.len_utf8();
    }
    let tail = current.trim();
    if !tail.is_empty() {
        cells.push(tail.to_owned());
    }
    cells
}

fn extract_html_table_cells(trimmed: &str) -> Option<Vec<String>> {
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("<tr") {
        return None;
    }
    let mut cells = Vec::new();
    let mut rest = trimmed;
    let mut rest_lower = lower.as_str();
    while let Some(pos) = find_cell_start(rest_lower) {
        let tag_end = rest_lower[pos..].find('>')? + pos + 1;
        let is_header = rest_lower[pos..].starts_with("<th");
        let close_tag = if is_header { "</th>" } else { "</td>" };
        let after_open = &rest[tag_end..];
        let after_open_lower = &rest_lower[tag_end..];
        let close_pos = after_open_lower.find(close_tag)?;
        let cell = after_open[..close_pos].trim();
        if !cell.is_empty() {
            cells.push(cell.to_owned());
        }
        let next = tag_end + close_pos + close_tag.len();
        rest = &rest[next..];
        rest_lower = &rest_lower[next..];
    }
    Some(cells)
}

fn find_cell_start(lower: &str) -> Option<usize> {
    let td = lower.find("<td");
    let th = lower.find("<th");
    match (td, th) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn strip_ordered_marker(trimmed: &str) -> Option<&str> {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &trimmed[digits..];
    let after = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))?;
    Some(after.trim())
}

fn strip_bullet_marker(trimmed: &str) -> Option<&str> {
    let after = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))?;
    let body = after
        .strip_prefix("[ ] ")
        .or_else(|| after.strip_prefix("[x] "))
        .or_else(|| after.strip_prefix("[X] "))
        .unwrap_or(after);
    Some(body.trim())
}

fn strip_blockquote_prefix(trimmed: &str) -> &str {
    let mut rest = trimmed;
    while let Some(after) = rest.strip_prefix('>') {
        rest = after.trim_start();
    }
    rest
}

/// Replaces code spans, links, bare URLs, HTML tags, and emphasis markers so
/// checks judge prose words and punctuation only.
pub(super) fn sanitize_inline(input: &str) -> String {
    let no_html_code = replace_html_code(input);
    let no_backticks = replace_backtick_spans(&no_html_code);
    let no_links = replace_markdown_links(&no_backticks);
    let no_tags = strip_inline_html_tags(&no_links);
    let no_urls = replace_bare_urls(&no_tags);
    let no_emphasis = strip_emphasis_markers(&no_urls);
    collapse_whitespace(&no_emphasis)
}

fn replace_html_code(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = find_ascii_ci(rest, "<code") {
        out.push_str(&rest[..open]);
        let after_start = &rest[open..];
        let Some(gt) = after_start.find('>') else {
            out.push_str(after_start);
            return out;
        };
        let body = &after_start[gt + 1..];
        let Some(close) = find_ascii_ci(body, "</code>") else {
            out.push_str(" CODE ");
            return out;
        };
        out.push_str(" CODE ");
        rest = &body[close + "</code>".len()..];
    }
    out.push_str(rest);
    out
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

fn replace_backtick_spans(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(end) = find_closing_ticks(bytes, i + count, count) {
                out.push_str(" CODE ");
                i = end;
                continue;
            }
            out.push_str(&input[i..i + count]);
            i += count;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_closing_ticks(bytes: &[u8], start: usize, target: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if count == target {
                return Some(i + count);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

fn replace_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('[') {
        let prefix = if open > 0 && rest.as_bytes()[open - 1] == b'!' {
            &rest[..open - 1]
        } else {
            &rest[..open]
        };
        let after_open = &rest[open + 1..];
        let Some(mid) = after_open.find("](") else {
            out.push_str(&rest[..=open]);
            rest = after_open;
            continue;
        };
        let label = &after_open[..mid];
        let after_mid = &after_open[mid + 2..];
        let Some(close) = find_matching_paren(after_mid) else {
            out.push_str(&rest[..=open]);
            rest = after_open;
            continue;
        };
        out.push_str(prefix);
        out.push_str(label);
        rest = &after_mid[close + 1..];
    }
    out.push_str(rest);
    out
}

fn find_matching_paren(input: &str) -> Option<usize> {
    let mut depth = 1usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_inline_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let candidate = &rest[open + 1..];
        if let Some(after_tag) = inline_html_tag_rest(rest, open) {
            out.push(' ');
            rest = after_tag;
        } else {
            out.push('<');
            rest = candidate;
        }
    }
    out.push_str(rest);
    out
}

/// Returns the remainder after an inline HTML tag; a bare tag inside a word
/// requires a closing tag to distinguish comparisons.
fn inline_html_tag_rest(input: &str, open: usize) -> Option<&str> {
    let candidate = &input[open + 1..];
    if let Some(comment) = candidate.strip_prefix("!--") {
        return comment.find("-->").map(|end| &comment[end + 3..]);
    }
    let closing = candidate.starts_with('/');
    let rest = candidate.strip_prefix('/').unwrap_or(candidate);
    if !rest.as_bytes().first()?.is_ascii_alphabetic() {
        return None;
    }
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-')
        .count();
    let name = &rest[..name_len];
    if !is_html_tag_name(name) {
        return None;
    }
    let mut rest = &rest[name_len..];
    if closing {
        return rest.trim_ascii_start().strip_prefix('>');
    }
    if rest.trim_ascii_start().starts_with('>')
        && input[..open]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
        && !"area base br col embed hr img input link meta param source track wbr"
            .split_ascii_whitespace()
            .any(|tag| tag.eq_ignore_ascii_case(name))
        && !rest.match_indices("</").any(|(start, _)| {
            let after_slash = &rest[start + 2..];
            after_slash
                .get(..name.len())
                .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
                && after_slash[name.len()..]
                    .trim_ascii_start()
                    .starts_with('>')
        })
    {
        return None;
    }
    loop {
        let trimmed = rest.trim_ascii_start();
        if let Some(after) = trimmed
            .strip_prefix('>')
            .or_else(|| trimmed.strip_prefix("/>"))
        {
            return Some(after);
        }
        if trimmed.len() == rest.len() {
            return None;
        }
        rest = trimmed;
        if !matches!(
            rest.as_bytes().first()?,
            b'a'..=b'z' | b'A'..=b'Z' | b'_' | b':'
        ) {
            return None;
        }
        let attr_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-'))
            .count();
        rest = &rest[attr_len..];
        let Some(value) = rest.trim_ascii_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim_ascii_start();
        let first = *value.as_bytes().first()?;
        if matches!(first, b'\'' | b'"') {
            let end = value[1..].find(char::from(first))?;
            rest = &value[end + 2..];
        } else {
            let end = value
                .bytes()
                .take_while(|b| {
                    !b.is_ascii_whitespace()
                        && !matches!(b, b'\'' | b'"' | b'=' | b'<' | b'>' | b'`')
                })
                .count();
            if end == 0 {
                return None;
            }
            rest = &value[end..];
        }
    }
}

fn is_html_tag_name(name: &str) -> bool {
    const NAMES: &str = "a abbr address area article aside audio b base bdi bdo blockquote \
        body br button canvas caption cite code col colgroup data datalist dd del details \
        dfn dialog div dl dt em embed fieldset figcaption figure footer form h1 h2 h3 h4 \
        h5 h6 head header hgroup hr html i iframe img input ins kbd label legend li link \
        main map mark menu meta meter nav noscript object ol optgroup option output p \
        picture pre progress q rp rt ruby s samp script search section select slot small \
        source span strong style sub summary sup table tbody td template textarea tfoot \
        th thead time title tr track u ul var video wbr";
    NAMES
        .split_ascii_whitespace()
        .any(|tag| tag.eq_ignore_ascii_case(name))
}

fn replace_bare_urls(input: &str) -> String {
    input
        .split_whitespace()
        .map(|token| {
            let trimmed = token.trim_start_matches(['(', '"', '\'']);
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                "URL"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_emphasis_markers(input: &str) -> String {
    input.replace("**", "").replace("__", "").replace("~~", "")
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Splits sanitized prose into sentences while keeping decimals, versions,
/// ellipses, and dotted identifiers intact.
pub(super) fn split_sentences(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if !matches!(b, b'.' | b'!' | b'?') {
            i += 1;
            continue;
        }
        if b == b'.' && is_non_terminal_dot(bytes, i) {
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < bytes.len() && matches!(bytes[end], b'"' | b'\'' | b')' | b']') {
            end += 1;
        }
        if end == bytes.len() || bytes[end].is_ascii_whitespace() {
            let piece = text[start..end].trim();
            if !piece.is_empty() {
                sentences.push(piece);
            }
            while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            start = end;
            i = end;
            continue;
        }
        i += 1;
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

fn is_non_terminal_dot(bytes: &[u8], pos: usize) -> bool {
    let prev = pos.checked_sub(1).map(|idx| bytes[idx]);
    let next = bytes.get(pos + 1).copied();
    if prev == Some(b'.') || next == Some(b'.') {
        return true;
    }
    matches!((prev, next), (Some(p), Some(n)) if is_dotted_atom(p) && is_dotted_atom(n))
}

const fn is_dotted_atom(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Counts prose words in a sentence, skipping pure punctuation tokens.
pub(super) fn count_words(sentence: &str) -> usize {
    sentence
        .split_whitespace()
        .filter(|token| token.chars().any(|ch| ch.is_ascii_alphanumeric()))
        .count()
}
