use std::{cmp::Ordering, ops::Range};

use anyhow::Result;
use kithara_devtools_ratchet::{
    fix::{ExpansionError, FixOutcome, SourceRewriter, expand_blocks},
    parse::self_ty_name,
    violation::Violation,
    walker::relative_to,
};
use syn::{ImplItem, Item, ItemImpl, ItemTrait, TraitItem, spanned::Spanned};

use super::{Check, Context, Fixer};
use crate::config::TraitItemOrderConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "trait_item_order";
}

pub(crate) struct TraitItemOrder;

impl TraitItemOrder {
    fn apply_fix(ctx: &Context<'_>, _apply: bool) -> Result<FixOutcome> {
        let cfg = &ctx.config.thresholds.trait_item_order;
        let mut outcome = FixOutcome::default();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(src) = ctx.scan.source(path) else {
                continue;
            };
            let Ok(file) = syn::parse_file(&src) else {
                continue;
            };
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            let mut rw = SourceRewriter::new(&src);
            fix_items(cfg, &rel, &src, &file.items, &mut rw, &mut outcome.skipped);
            if !rw.is_empty() {
                let new_src = rw.finish()?;
                ctx.scan.write(path, new_src)?;
                outcome.writes += 1;
            }
        }
        Ok(outcome)
    }
}

impl Check<crate::config::StyleConfig> for TraitItemOrder {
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
        let cfg = &ctx.config.thresholds.trait_item_order;
        ctx.scan
            .check_rust_sources(ctx.scope, |rel, src, violations| {
                let Ok(file) = syn::parse_file(src) else {
                    return Ok(());
                };
                scan_items(cfg, rel, &file.items, &mut Vec::new(), violations);
                Ok(())
            })
    }
}

fn fix_items<'src>(
    cfg: &TraitItemOrderConfig,
    rel: &str,
    src: &'src str,
    items: &[Item],
    rw: &mut SourceRewriter<'src>,
    skipped: &mut Vec<String>,
) {
    visit_blocks(cfg, items, &mut Vec::new(), &mut |_, block| {
        let result = match block {
            Block::Trait(item) => fix_trait(cfg, src, item, rw),
            Block::Impl(item, _) => fix_impl(cfg, src, item, rw),
        };
        if let Err(reason) = result {
            let (line, kind, name) = match block {
                Block::Trait(item) => (
                    item.ident.span().start().line,
                    "trait",
                    item.ident.to_string(),
                ),
                Block::Impl(item, _) => (
                    item.impl_token.span.start().line,
                    "impl",
                    self_ty_name(&item.self_ty).unwrap_or_else(|| "<anon>".to_owned()),
                ),
            };
            skipped.push(format!("{rel}:{line}: {kind} `{name}`: {reason}"));
        }
    });
}

#[derive(Clone, Copy)]
enum Block<'a> {
    Trait(&'a ItemTrait),
    Impl(&'a ItemImpl, &'static str),
}

/// The same admitted blocks, in source order, for detection and rewriting.
fn visit_blocks<'a>(
    cfg: &TraitItemOrderConfig,
    items: &'a [Item],
    mod_path: &mut Vec<String>,
    visit: &mut impl FnMut(&[String], Block<'a>),
) {
    for item in items {
        match item {
            Item::Trait(item) if cfg.apply_to.iter().any(|kind| kind == "trait") => {
                visit(mod_path, Block::Trait(item));
            }
            Item::Impl(item) => {
                let kind = if item.trait_.is_some() {
                    "impl_trait"
                } else {
                    "impl_inherent"
                };
                if cfg.apply_to.iter().any(|configured| configured == kind) {
                    visit(mod_path, Block::Impl(item, kind));
                }
            }
            Item::Mod(module) => {
                if let Some((_, inner)) = &module.content {
                    mod_path.push(module.ident.to_string());
                    visit_blocks(cfg, inner, mod_path, visit);
                    mod_path.pop();
                }
            }
            _ => {}
        }
    }
}

fn fix_trait<'src>(
    cfg: &TraitItemOrderConfig,
    src: &'src str,
    t: &ItemTrait,
    rw: &mut SourceRewriter<'src>,
) -> Result<(), String> {
    if t.items.len() < 2 {
        return Ok(());
    }
    let keys = build_trait_keys(cfg, &t.items);
    let item_spans: Vec<Range<usize>> = t.items.iter().map(|it| it.span().byte_range()).collect();
    let scope_start = t.brace_token.span.open().byte_range().end;
    let scope_end = t.brace_token.span.close().byte_range().start;
    apply_reorder(src, scope_start..scope_end, &item_spans, &keys, rw)
}

fn fix_impl<'src>(
    cfg: &TraitItemOrderConfig,
    src: &'src str,
    im: &ItemImpl,
    rw: &mut SourceRewriter<'src>,
) -> Result<(), String> {
    if im.items.len() < 2 {
        return Ok(());
    }
    let keys = build_impl_keys(cfg, &im.items);
    let item_spans: Vec<Range<usize>> = im.items.iter().map(|it| it.span().byte_range()).collect();
    let scope_start = im.brace_token.span.open().byte_range().end;
    let scope_end = im.brace_token.span.close().byte_range().start;
    apply_reorder(src, scope_start..scope_end, &item_spans, &keys, rw)
}

fn build_trait_keys(cfg: &TraitItemOrderConfig, items: &[TraitItem]) -> Vec<ItemKey> {
    items
        .iter()
        .enumerate()
        .map(|(idx, it)| {
            let (kind, name) = trait_item_kind_and_name(it);
            ItemKey {
                idx,
                kind_bucket: kind_bucket(&cfg.kind_order, kind),
                priority_bucket: priority_bucket(&cfg.priority_fn_names, kind, &name),
                name,
            }
        })
        .collect()
}

fn build_impl_keys(cfg: &TraitItemOrderConfig, items: &[ImplItem]) -> Vec<ItemKey> {
    items
        .iter()
        .enumerate()
        .map(|(idx, it)| {
            let (kind, name) = impl_item_kind_and_name(it);
            ItemKey {
                idx,
                kind_bucket: kind_bucket(&cfg.kind_order, kind),
                priority_bucket: priority_bucket(&cfg.priority_fn_names, kind, &name),
                name,
            }
        })
        .collect()
}

/// Reorder a sequence of sibling items inside a brace-delimited scope.
/// Returns Ok if no swap is needed or after a successful rewrite; Err
/// with a human-readable reason if the engine refuses (floating comment,
/// macro/cfg adjacency).
fn apply_reorder<'src>(
    src: &'src str,
    scope_bytes: Range<usize>,
    item_spans: &[Range<usize>],
    keys: &[ItemKey],
    rw: &mut SourceRewriter<'src>,
) -> Result<(), String> {
    let mut expected = keys.to_vec();
    expected.sort_by(cmp_item_key);
    if keys
        .iter()
        .map(|k| k.idx)
        .eq(expected.iter().map(|k| k.idx))
    {
        return Ok(());
    }
    let blocks = match expand_blocks(src, scope_bytes, item_spans) {
        Ok(b) => b,
        Err(ExpansionError::FloatingComment { line, snippet }) => {
            return Err(format!("floating comment at line {line}: `{snippet}`"));
        }
        Err(other) => return Err(format!("engine error: {other:?}")),
    };
    let texts: Vec<String> = blocks
        .iter()
        .map(|b| src[b.bytes.clone()].to_string())
        .collect();
    for (slot_idx, expected_key) in expected.iter().enumerate() {
        let source_idx = expected_key.idx;
        if source_idx == slot_idx {
            continue;
        }
        rw.replace(blocks[slot_idx].bytes.clone(), texts[source_idx].clone());
    }
    Ok(())
}

fn scan_items(
    cfg: &TraitItemOrderConfig,
    rel: &str,
    items: &[Item],
    mod_path: &mut Vec<String>,
    out: &mut Vec<Violation>,
) {
    visit_blocks(cfg, items, mod_path, &mut |path, block| match block {
        Block::Trait(item) => check_trait(cfg, rel, path, item, out),
        Block::Impl(item, kind) => check_impl(cfg, rel, path, item, kind, out),
    });
}

#[derive(Debug, Clone)]
struct ItemKey {
    name: String,
    idx: usize,
    kind_bucket: usize,
    /// Within the `fn` kind, names listed in `priority_fn_names` get a low
    /// bucket index and rank above the alphabetical tail. Other kinds always
    /// share the same priority bucket so only `name` decides their order.
    priority_bucket: usize,
}

fn cmp_item_key(a: &ItemKey, b: &ItemKey) -> Ordering {
    a.kind_bucket
        .cmp(&b.kind_bucket)
        .then_with(|| a.priority_bucket.cmp(&b.priority_bucket))
        .then_with(|| a.name.cmp(&b.name))
}

fn kind_bucket(order: &[String], kind: &str) -> usize {
    order.iter().position(|k| k == kind).unwrap_or(order.len())
}

fn priority_bucket(priority_names: &[String], kind: &str, name: &str) -> usize {
    if kind != "fn" {
        return priority_names.len();
    }
    priority_names
        .iter()
        .position(|n| n == name)
        .unwrap_or(priority_names.len())
}

fn check_trait(
    cfg: &TraitItemOrderConfig,
    rel: &str,
    mod_path: &[String],
    t: &ItemTrait,
    out: &mut Vec<Violation>,
) {
    if t.items.len() < 2 {
        return;
    }
    let keys = build_trait_keys(cfg, &t.items);
    emit_if_misordered(rel, mod_path, &t.ident.to_string(), "trait", &keys, out);
}

fn check_impl(
    cfg: &TraitItemOrderConfig,
    rel: &str,
    mod_path: &[String],
    im: &ItemImpl,
    bucket: &str,
    out: &mut Vec<Violation>,
) {
    if im.items.len() < 2 {
        return;
    }
    let keys = build_impl_keys(cfg, &im.items);
    let target = self_ty_name(&im.self_ty).unwrap_or_else(|| "<anon>".to_string());
    let label = match (bucket, &im.trait_) {
        ("impl_trait", Some((p, _))) => {
            let trait_name = p
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            format!("{trait_name} for {target}")
        }
        _ => target,
    };
    emit_if_misordered(rel, mod_path, &label, bucket, &keys, out);
}

fn emit_if_misordered(
    rel: &str,
    mod_path: &[String],
    type_name: &str,
    block_kind: &str,
    keys: &[ItemKey],
    out: &mut Vec<Violation>,
) {
    let mut expected = keys.to_vec();
    expected.sort_by(cmp_item_key);
    if keys
        .iter()
        .map(|k| k.idx)
        .eq(expected.iter().map(|k| k.idx))
    {
        return;
    }
    let mod_prefix = if mod_path.is_empty() {
        String::new()
    } else {
        format!("{}::", mod_path.join("::"))
    };
    let key = format!("{rel}::{mod_prefix}{type_name}");
    let actual_summary = keys
        .iter()
        .map(|k| k.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let expected_summary = expected
        .iter()
        .map(|k| k.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let msg = format!(
        "{block_kind} `{type_name}` items should be ordered (kind, name): \
         expected [{expected_summary}], found [{actual_summary}]"
    );
    out.push(Violation::warn(consts::ID, key, msg));
}

fn trait_item_kind_and_name(it: &TraitItem) -> (&'static str, String) {
    match it {
        TraitItem::Type(t) => ("type", t.ident.to_string()),
        TraitItem::Const(c) => ("const", c.ident.to_string()),
        TraitItem::Fn(f) => ("fn", f.sig.ident.to_string()),
        TraitItem::Macro(m) => (
            "macro",
            m.mac
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default(),
        ),
        _ => ("other", String::new()),
    }
}

fn impl_item_kind_and_name(it: &ImplItem) -> (&'static str, String) {
    match it {
        ImplItem::Type(t) => ("type", t.ident.to_string()),
        ImplItem::Const(c) => ("const", c.ident.to_string()),
        ImplItem::Fn(f) => ("fn", f.sig.ident.to_string()),
        ImplItem::Macro(m) => (
            "macro",
            m.mac
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default(),
        ),
        _ => ("other", String::new()),
    }
}

#[cfg(test)]
mod fix_tests {
    use std::collections::BTreeMap;

    use super::*;

    fn default_cfg() -> TraitItemOrderConfig {
        TraitItemOrderConfig {
            apply_to: vec![
                "trait".to_string(),
                "impl_inherent".to_string(),
                "impl_trait".to_string(),
            ],
            kind_order: vec![
                "type".to_string(),
                "const".to_string(),
                "fn".to_string(),
                "macro".to_string(),
            ],
            priority_fn_names: vec!["new".to_string()],
        }
    }

    fn run_fix(src: &str) -> (String, Vec<String>) {
        let cfg = default_cfg();
        let file = syn::parse_file(src).unwrap_or_else(|e| panic!("parse failed: {e}\n---\n{src}"));
        let mut rw = SourceRewriter::new(src);
        let mut skipped = Vec::new();
        fix_items(&cfg, "fixture.rs", src, &file.items, &mut rw, &mut skipped);
        let out = if rw.is_empty() {
            src.to_string()
        } else {
            rw.finish().expect("rewriter finish")
        };
        (out, skipped)
    }

    fn comment_multiset(src: &str) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for line in src.lines() {
            let t = line.trim_start();
            if t.starts_with("//") {
                *counts.entry(t.trim_end().to_string()).or_insert(0) += 1;
            }
        }
        counts
    }

    #[test]
    fn nested_detection_and_fixes_use_the_same_admitted_blocks() -> Result<()> {
        let src = "mod outer {
    mod inner {
        trait Z {
            fn z();
            fn a();
        }
        impl Z for S {
            fn z() {}
            fn a() {}
        }
        impl S {
            fn z() {}
            fn a() {}
        }
    }
}
";
        let mut cfg = default_cfg();
        cfg.apply_to = vec!["trait".into(), "impl_inherent".into()];
        let file = syn::parse_file(src)?;
        let mut found = Vec::new();
        scan_items(&cfg, "fixture.rs", &file.items, &mut Vec::new(), &mut found);
        assert_eq!(
            found
                .iter()
                .map(|finding| finding.key.as_str())
                .collect::<Vec<_>>(),
            ["fixture.rs::outer::inner::Z", "fixture.rs::outer::inner::S"]
        );
        let mut rw = SourceRewriter::new(src);
        let mut skipped = Vec::new();
        fix_items(&cfg, "fixture.rs", src, &file.items, &mut rw, &mut skipped);
        assert!(skipped.is_empty());
        let fixed = rw.finish()?;
        assert!(
            fixed.contains(
                "impl Z for S {\n            fn z() {}\n            fn a() {}\n        }"
            )
        );
        let file = syn::parse_file(&fixed)?;
        let mut remaining = Vec::new();
        scan_items(
            &cfg,
            "fixture.rs",
            &file.items,
            &mut Vec::new(),
            &mut remaining,
        );
        assert!(remaining.is_empty());
        Ok(())
    }

    #[test]
    fn impl_methods_alphabetised() {
        let src = "\
struct Foo;

impl Foo {
    fn zebra(&self) {}
    fn alpha(&self) {}
}
";
        let (out, skipped) = run_fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        let alpha_pos = out.find("fn alpha").unwrap();
        let zebra_pos = out.find("fn zebra").unwrap();
        assert!(alpha_pos < zebra_pos, "alpha should precede zebra:\n{out}");
    }

    #[test]
    fn type_then_const_then_fn() {
        let src = "\
trait Foo {
    fn one();
    const C: u32;
    type Item;
}
";
        let (out, skipped) = run_fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        let type_pos = out.find("type Item").unwrap();
        let const_pos = out.find("const C").unwrap();
        let fn_pos = out.find("fn one").unwrap();
        assert!(
            type_pos < const_pos && const_pos < fn_pos,
            "kind order:\n{out}"
        );
    }

    #[test]
    fn already_ordered_is_no_op() {
        let src = "\
struct Foo;

impl Foo {
    fn alpha(&self) {}
    fn zebra(&self) {}
}
";
        let (out, _) = run_fix(src);
        assert_eq!(out, src);
    }

    #[test]
    fn doc_comments_travel_with_method() {
        let src = "\
struct Foo;

impl Foo {
    /// docs for zebra
    fn zebra(&self) {}

    /// docs for alpha
    fn alpha(&self) {}
}
";
        let (out, skipped) = run_fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        let alpha_doc = out.find("/// docs for alpha").unwrap();
        let alpha_fn = out.find("fn alpha").unwrap();
        let zebra_doc = out.find("/// docs for zebra").unwrap();
        let zebra_fn = out.find("fn zebra").unwrap();
        assert!(
            alpha_doc < alpha_fn && alpha_fn < zebra_doc && zebra_doc < zebra_fn,
            "docs must precede their fn:\n{out}"
        );
    }

    #[test]
    fn outer_comments_attached_no_blank_travel() {
        let src = "\
trait Foo {
    // inline note for zebra
    fn zebra();
    // inline note for alpha
    fn alpha();
}
";
        let (out, skipped) = run_fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        assert_eq!(comment_multiset(src), comment_multiset(&out));
        let alpha_note = out.find("// inline note for alpha").unwrap();
        let alpha_fn = out.find("fn alpha").unwrap();
        let zebra_note = out.find("// inline note for zebra").unwrap();
        assert!(
            alpha_note < alpha_fn && alpha_fn < zebra_note,
            "comments did not travel:\n{out}"
        );
    }

    #[test]
    fn a_moved_item_keeps_the_indentation_of_its_new_slot() {
        let src = "\
struct Foo;

impl Foo {
    fn zebra(&self) {}

    // why alpha
    fn alpha(&self) {}
}
";
        let (out, skipped) = run_fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        assert_eq!(
            out,
            "\
struct Foo;

impl Foo {
    // why alpha
    fn alpha(&self) {}

    fn zebra(&self) {}
}
"
        );
    }

    #[test]
    fn idempotent_run() {
        let src = "\
trait Foo {
    fn zebra();
    fn alpha();
}
";
        let (after_first, _) = run_fix(src);
        let (after_second, _) = run_fix(&after_first);
        assert_eq!(after_first, after_second, "I2: idempotency violated");
    }

    #[test]
    fn priority_fn_name_keeps_new_first() {
        let src = "\
struct Foo;

impl Foo {
    fn alpha(&self) {}
    fn new() -> Self { Foo }
}
";
        let (out, skipped) = run_fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        let new_pos = out.find("fn new").unwrap();
        let alpha_pos = out.find("fn alpha").unwrap();
        assert!(new_pos < alpha_pos, "priority fn `new` first:\n{out}");
    }
}
