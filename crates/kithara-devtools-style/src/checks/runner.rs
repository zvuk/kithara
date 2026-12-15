use std::{cmp::Ordering, ops::Range, path::Path};

use anyhow::Result;
use kithara_devtools_ratchet::{
    fix::{BlockRange, ExpansionError, FixOutcome, SourceRewriter, expand_blocks},
    violation::Violation,
    walker::relative_to,
};

use super::Context;

/// Workspace-relative path using forward slashes.
pub(crate) fn relative_path(root: &Path, path: &Path) -> String {
    relative_to(root, path).to_string_lossy().replace('\\', "/")
}

/// Return no findings when a check is disabled.
pub(crate) fn gated(
    enabled: bool,
    collect: impl FnOnce() -> Result<Vec<Violation>>,
) -> Result<Vec<Violation>> {
    if !enabled {
        return Ok(Vec::new());
    }
    collect()
}

/// Stable report order shared by every style check entrypoint.
pub(crate) fn sort_by_key(mut violations: Vec<Violation>) -> Vec<Violation> {
    violations.sort_by(|a, b| a.key.cmp(&b.key));
    violations
}

/// Walk scoped Rust files, parse each AST, visit, then sort by key.
pub(crate) fn run_rs_files(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &syn::File, &mut Vec<Violation>),
) -> Result<Vec<Violation>> {
    let mut violations = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let Ok(file) = ctx.scan.parse_file(path) else {
            continue;
        };
        let rel = relative_path(ctx.workspace_root, path);
        visit(path, &rel, &file, &mut violations);
    }
    Ok(sort_by_key(violations))
}

/// Walk scoped Rust files with both source text and AST, then sort by key.
pub(crate) fn run_rs_sources(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &str, &syn::File, &mut Vec<Violation>),
) -> Result<Vec<Violation>> {
    let mut violations = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let Some(src) = ctx.scan.source(path) else {
            continue;
        };
        let Ok(file) = syn::parse_file(&src) else {
            continue;
        };
        let rel = relative_path(ctx.workspace_root, path);
        visit(path, &rel, &src, &file, &mut violations);
    }
    Ok(sort_by_key(violations))
}

/// Walk scoped text files with source text, visit, then sort by key.
pub(crate) fn run_text_files(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &str, &mut Vec<Violation>) -> Result<()>,
) -> Result<Vec<Violation>> {
    let mut violations = Vec::new();
    for path in ctx.scan.text_files(ctx.scope)?.iter() {
        let Some(src) = ctx.scan.source(path) else {
            continue;
        };
        let rel = relative_path(ctx.workspace_root, path);
        visit(path, &rel, &src, &mut violations)?;
    }
    Ok(sort_by_key(violations))
}

/// Expand sibling spans into movable blocks, mapping engine errors to reasons.
pub(crate) fn expand_item_blocks(
    src: &str,
    scope_bytes: Range<usize>,
    item_spans: &[Range<usize>],
) -> Result<Vec<BlockRange>, String> {
    match expand_blocks(src, scope_bytes, item_spans) {
        Ok(blocks) => Ok(blocks),
        Err(ExpansionError::FloatingComment { line, snippet }) => {
            Err(format!("floating comment at line {line}: `{snippet}`"))
        }
        Err(other) => Err(format!("engine error: {other:?}")),
    }
}

/// `{rel}::{mod::path::}{type_name}` key used by order checks.
pub(crate) fn qualified_item_key(rel: &str, mod_path: &[String], type_name: &str) -> String {
    if mod_path.is_empty() {
        format!("{rel}::{type_name}")
    } else {
        format!("{rel}::{}::{type_name}", mod_path.join("::"))
    }
}

/// Comma-separated display list of item names.
pub(crate) fn name_summary<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.collect::<Vec<_>>().join(", ")
}

/// Sort `keys` by `cmp`; return each key's `idx` in canonical order when it differs.
pub(crate) fn reorder_indices<T>(
    keys: &[T],
    cmp: impl Fn(&T, &T) -> Ordering,
    idx: impl Fn(&T) -> usize,
) -> Option<Vec<usize>> {
    let mut order: Vec<usize> = (0..keys.len()).collect();
    order.sort_by(|&a, &b| cmp(&keys[a], &keys[b]));
    let mapped: Vec<usize> = order.iter().map(|&i| idx(&keys[i])).collect();
    if mapped.iter().copied().eq(keys.iter().map(idx)) {
        None
    } else {
        Some(mapped)
    }
}

/// Inputs for one file visit inside [`rewrite_rs_files`].
pub(crate) struct RewriteVisit<'a, 'src> {
    pub(crate) file: &'a syn::File,
    pub(crate) path: &'a Path,
    pub(crate) rel: &'a str,
    pub(crate) src: &'src str,
}

/// Parse and rewrite scoped `.rs` files, counting writes and collecting skips.
pub(crate) fn rewrite_rs_files(
    ctx: &Context<'_>,
    mut visit: impl for<'src> FnMut(RewriteVisit<'_, 'src>, &mut SourceRewriter<'src>, &mut Vec<String>),
) -> Result<FixOutcome> {
    let mut outcome = FixOutcome::default();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let Some(src) = ctx.scan.source(path) else {
            continue;
        };
        let Ok(file) = syn::parse_file(&src) else {
            continue;
        };
        let rel = relative_path(ctx.workspace_root, path);
        let mut rw = SourceRewriter::new(&src);
        visit(
            RewriteVisit {
                path,
                file: &file,
                rel: &rel,
                src: &src,
            },
            &mut rw,
            &mut outcome.skipped,
        );
        if !rw.is_empty() {
            let new_src = rw.finish()?;
            ctx.scan.write(path, new_src)?;
            outcome.writes += 1;
        }
    }
    Ok(outcome)
}

/// Inputs for [`apply_span_reorder`].
pub(crate) struct SpanReorder<'a, 'src> {
    pub(crate) item_spans: &'a [Range<usize>],
    pub(crate) order: &'a [usize],
    pub(crate) scope_bytes: Range<usize>,
    pub(crate) src: &'src str,
}

/// Reorder sibling spans inside a brace scope when `order` differs from identity.
pub(crate) fn apply_span_reorder<'src>(
    args: SpanReorder<'_, 'src>,
    rw: &mut SourceRewriter<'src>,
) -> Result<(), String> {
    let blocks = expand_item_blocks(args.src, args.scope_bytes, args.item_spans)?;
    permute_blocks(args.src, &blocks, args.order, rw);
    Ok(())
}

/// Stage a permutation of expanded block texts into `rw`.
pub(crate) fn permute_block_texts<'src>(
    blocks: &[BlockRange],
    order: &[usize],
    texts: &[String],
    rw: &mut SourceRewriter<'src>,
) {
    for (slot_idx, &source_idx) in order.iter().enumerate() {
        if source_idx == slot_idx {
            continue;
        }
        rw.replace(blocks[slot_idx].bytes.clone(), texts[source_idx].clone());
    }
}

/// Stage a permutation of expanded blocks using each block's source slice.
pub(crate) fn permute_blocks<'src>(
    src: &'src str,
    blocks: &[BlockRange],
    order: &[usize],
    rw: &mut SourceRewriter<'src>,
) {
    let texts: Vec<String> = blocks
        .iter()
        .map(|block| src[block.bytes.clone()].to_string())
        .collect();
    permute_block_texts(blocks, order, &texts, rw);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gated_disabled_returns_empty() {
        let out = gated(false, || {
            Ok(vec![Violation::deny(
                "test_rule",
                "z.rs",
                "should not appear",
            )])
        })
        .expect("gated");
        assert!(out.is_empty());
    }

    #[test]
    fn gated_enabled_preserves_findings() {
        let out = gated(true, || {
            Ok(vec![Violation::deny("test_rule", "a.rs", "hit")])
        })
        .expect("gated");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "a.rs");
        assert_eq!(out[0].check, "test_rule");
    }

    #[test]
    fn sort_by_key_orders_violations() {
        let out = sort_by_key(vec![
            Violation::deny("test_rule", "z.rs", "z"),
            Violation::deny("test_rule", "a.rs", "a"),
            Violation::warn("test_rule", "m.rs", "m"),
        ]);
        let keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, ["a.rs", "m.rs", "z.rs"]);
    }

    #[test]
    fn expand_item_blocks_maps_floating_comment() {
        let src = "    a,\n\n    // orphan\n\n    b,\n";
        let a_start = src.find('a').expect("a");
        let b_start = src.find('b').expect("b");
        let err = expand_item_blocks(
            src,
            0..src.len(),
            &[a_start..a_start + 2, b_start..b_start + 2],
        )
        .expect_err("floating");
        assert!(err.contains("floating comment"), "{err}");
        assert!(err.contains("orphan"), "{err}");
    }
}
