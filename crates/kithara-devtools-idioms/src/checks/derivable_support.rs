use std::{
    collections::BTreeMap,
    fs,
    ops::Range,
    path::{Path as FsPath, PathBuf},
};

use anyhow::{Context as _, Result};
use kithara_devtools_context::manifest;
use kithara_devtools_ratchet::{
    exclude::item_attrs,
    fix::{FixOutcome, SourceRewriter, block::BlockRange, expand_blocks, line_start},
    parse::{collect_scopes, self_ty_name},
    violation::Violation,
    walker::relative_to,
};
use proc_macro2::Span;
use quote::ToTokens;
use syn::{
    Attribute, Expr, Fields, FnArg, GenericArgument, GenericParam, ImplItem, Item, ItemImpl,
    ItemStruct, Lit, Member, Meta, Pat, Path, PathArguments, Stmt, Token, Type, Visibility,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::Context;
use crate::config::DerivableSeverity;

pub(super) fn check_impls(
    source: &str,
    trait_name: &str,
    predicate: impl Fn(&ItemImpl) -> bool,
) -> Vec<(String, usize)> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut visitor = DerivableVisitor {
        trait_name,
        predicate,
        findings: Vec::new(),
    };
    visitor.visit_file(&file);
    visitor.findings
}

/// Collect named `macro_rules!` items whose token text matches `predicate`.
pub(super) fn collect_named_macros(
    source: &str,
    mut predicate: impl FnMut(&str) -> bool,
) -> Vec<(String, usize)> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_named_macros_in(&file.items, &mut predicate, &mut out);
    out
}

fn collect_named_macros_in(
    items: &[Item],
    predicate: &mut impl FnMut(&str) -> bool,
    out: &mut Vec<(String, usize)>,
) {
    for item in items {
        match item {
            Item::Macro(item) => {
                let Some(name) = item.ident.as_ref().map(ToString::to_string) else {
                    continue;
                };
                let tokens = item.mac.tokens.to_string();
                if predicate(&tokens) {
                    out.push((name, item.mac.path.span().start().line));
                }
            }
            Item::Mod(module) => {
                if let Some((_, nested)) = &module.content {
                    collect_named_macros_in(nested, predicate, out);
                }
            }
            _ => {}
        }
    }
}

/// Ensure each crate manifest gains a workspace dependency named `dep`.
pub(super) fn ensure_workspace_deps(
    ctx: &Context<'_>,
    manifests: impl IntoIterator<Item = PathBuf>,
    dep: &str,
    outcome: &mut FixOutcome,
) -> Result<()> {
    for manifest_path in manifests {
        let source = fs::read_to_string(&manifest_path)
            .with_context(|| format!("read {}", manifest_path.display()))?;
        let Some(rewritten) =
            manifest::add_workspace_dependency(&source, dep, &manifest_path, ctx.metadata)?
        else {
            continue;
        };
        fs::write(&manifest_path, rewritten)
            .with_context(|| format!("write {}", manifest_path.display()))?;
        outcome.writes += 1;
        outcome.changes.push(format!(
            "{}: added workspace {dep} dependency",
            relative_to(ctx.workspace_root, &manifest_path).display()
        ));
    }
    Ok(())
}

struct DerivableVisitor<'name, Predicate> {
    trait_name: &'name str,
    predicate: Predicate,
    findings: Vec<(String, usize)>,
}

impl<'ast, Predicate: Fn(&ItemImpl) -> bool> Visit<'ast> for DerivableVisitor<'_, Predicate> {
    fn visit_item_impl(&mut self, implementation: &'ast ItemImpl) {
        let matches_trait = implementation
            .trait_
            .as_ref()
            .and_then(|(path, _)| path.segments.last())
            .is_some_and(|segment| segment.ident == self.trait_name);
        if matches_trait
            && (self.predicate)(implementation)
            && let Some(name) = self_ty_name(&implementation.self_ty)
        {
            self.findings
                .push((name, implementation.impl_token.span.start().line));
        }
        visit::visit_item_impl(self, implementation);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    From,
    Deref,
    Display,
}

pub(super) fn attrs_match_config(attrs: &[Attribute], configured: &[String]) -> bool {
    if configured.is_empty() {
        return false;
    }
    attrs.iter().any(|attr| {
        path_matches_config(attr.path(), configured)
            || (attr.path().is_ident("cfg_attr") && cfg_attr_matches_config(&attr.meta, configured))
    })
}

fn cfg_attr_matches_config(meta: &Meta, configured: &[String]) -> bool {
    let Meta::List(list) = meta else {
        return false;
    };
    let Ok(arguments) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
    else {
        return false;
    };
    arguments
        .iter()
        .skip(1)
        .any(|nested| meta_matches_config(nested, configured))
}

fn meta_matches_config(meta: &Meta, configured: &[String]) -> bool {
    path_matches_config(meta.path(), configured)
        || (meta.path().is_ident("cfg_attr") && cfg_attr_matches_config(meta, configured))
}

fn path_matches_config(path: &Path, configured: &[String]) -> bool {
    let path = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>()
        .join("::");
    configured
        .iter()
        .any(|entry| path == *entry || path.ends_with(&format!("::{entry}")))
}

impl Kind {
    const fn derive(self) -> &'static str {
        match self {
            Self::From => "derive_more::From",
            Self::Deref => "derive_more::Deref",
            Self::Display => "derive_more::Display",
        }
    }

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::From => "derivable_from",
            Self::Deref => "derivable_deref",
            Self::Display => "derivable_display",
        }
    }
}

#[derive(Clone, Debug)]
struct Candidate {
    skip: Option<&'static str>,
    type_name: String,
    additions: Vec<Insertion>,
    impl_ranges: Vec<Range<usize>>,
    replacements: Vec<Replacement>,
    scope_path: Vec<String>,
    line: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Insertion {
    text: String,
    at: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Replacement {
    range: Range<usize>,
    text: String,
}

pub(super) fn run(
    ctx: &Context<'_>,
    kind: Kind,
    enabled: bool,
    severity: DerivableSeverity,
) -> Result<Vec<Violation>> {
    if !enabled {
        return Ok(Vec::new());
    }
    super::runner::walk_sorted_violations(ctx, |src, rel, file, out| {
        for candidate in candidates(src, file, kind) {
            let detail = candidate.skip.map_or_else(
                || {
                    format!(
                        "manual implementation for {} can be collapsed to #[derive({})]",
                        candidate.type_name,
                        kind.derive()
                    )
                },
                |reason| {
                    format!(
                        "manual implementation for {} is derivable but autofix will skip: {reason}",
                        candidate.type_name
                    )
                },
            );
            let key = format!("{rel}:{}:0", candidate.line);
            out.push(super::runner::violation_with_severity(
                kind.id(),
                severity,
                key,
                detail,
            ));
        }
        Ok(())
    })
}

pub(super) fn fix(ctx: &Context<'_>, kind: Kind, enabled: bool) -> Result<FixOutcome> {
    if !enabled {
        return Ok(FixOutcome::default());
    }
    let outcome = super::runner::walk_rewrite_outcome(ctx, |path, src, rel, file, outcome| {
        let found = candidates(src, file, kind);
        let mut insertions = BTreeMap::<usize, Vec<String>>::new();
        let mut replacements = Vec::<Replacement>::new();
        let mut rewriter = SourceRewriter::new(src);
        for candidate in found {
            if let Some(reason) = candidate.skip {
                outcome.skipped.push(format!(
                    "{rel}:{}: {}: {reason}",
                    candidate.line, candidate.type_name
                ));
                continue;
            }
            for insertion in candidate.additions {
                let values = insertions.entry(insertion.at).or_default();
                if !values.contains(&insertion.text) {
                    values.push(insertion.text);
                }
            }
            replacements.extend(candidate.replacements);
            for range in candidate.impl_ranges {
                rewriter.replace(range, "");
            }
            outcome.changes.push(format!(
                "{rel}:{}: collapsed {} implementation for {}",
                candidate.line,
                kind.id().trim_start_matches("derivable_"),
                candidate.type_name
            ));
        }
        for (at, values) in insertions {
            rewriter.replace(at..at, values.concat());
        }
        replacements.sort_by(|a, b| {
            (a.range.start, a.range.end, &a.text).cmp(&(b.range.start, b.range.end, &b.text))
        });
        replacements.dedup();
        for replacement in replacements {
            rewriter.replace(replacement.range, replacement.text);
        }
        if rewriter.is_empty() {
            return Ok(());
        }
        let rewritten = rewriter.finish().context("apply derive-collapse edits")?;
        ctx.scan.write(path, rewritten)?;
        outcome.writes += 1;
        Ok(())
    })?;
    Ok(outcome)
}

#[cfg(test)]
pub(super) fn fix_source(source: &str, kind: Kind) -> Result<(String, FixOutcome)> {
    let file = syn::parse_file(source)?;
    let mut outcome = FixOutcome::default();
    let mut insertions = BTreeMap::<usize, Vec<String>>::new();
    let mut replacements = Vec::<Replacement>::new();
    let mut rewriter = SourceRewriter::new(source);
    for candidate in candidates(source, &file, kind) {
        if let Some(reason) = candidate.skip {
            outcome.skipped.push(reason.to_owned());
            continue;
        }
        for insertion in candidate.additions {
            let values = insertions.entry(insertion.at).or_default();
            if !values.contains(&insertion.text) {
                values.push(insertion.text);
            }
        }
        replacements.extend(candidate.replacements);
        for range in candidate.impl_ranges {
            rewriter.replace(range, "");
        }
        outcome.changes.push(candidate.type_name);
    }
    for (at, values) in insertions {
        rewriter.replace(at..at, values.concat());
    }
    replacements.sort_by(|a, b| {
        (a.range.start, a.range.end, &a.text).cmp(&(b.range.start, b.range.end, &b.text))
    });
    replacements.dedup();
    for replacement in replacements {
        rewriter.replace(replacement.range, replacement.text);
    }
    let changed = !rewriter.is_empty();
    let result = rewriter.finish()?;
    outcome.writes = usize::from(changed);
    Ok((result, outcome))
}

fn candidates(src: &str, file: &syn::File, kind: Kind) -> Vec<Candidate> {
    let mut out = Vec::new();
    for scope in collect_scopes(file) {
        for &impl_block in &scope.impls {
            let Some(mut candidate) = (match kind {
                Kind::From => from_candidate(src, impl_block),
                Kind::Deref => deref_candidate(src, impl_block, &scope.impls),
                Kind::Display => display_candidate(src, impl_block),
            }) else {
                continue;
            };
            candidate.scope_path.clone_from(&scope.path);
            let Some(item) = find_type_in_scope(&file.items, &scope.path, &candidate.type_name)
            else {
                candidate.skip = Some("type declared in another file");
                out.push(candidate);
                continue;
            };
            if has_nontrivial_generics(item) || impl_block.generics.where_clause.is_some() {
                candidate.skip = Some("generics with non-trivial bounds or where-clause");
            } else if cfg_tokens(item_attrs(item)) != cfg_tokens(&impl_block.attrs) {
                candidate.skip = Some("#[cfg] on impl differs from type");
            } else {
                complete_additions(src, item, impl_block, kind, &scope.impls, &mut candidate);
            }
            out.push(candidate);
        }
    }
    coalesce_deref_mut(src, file, out, kind)
}

fn find_type_in_scope<'a>(mut items: &'a [Item], scope: &[String], name: &str) -> Option<&'a Item> {
    for component in scope {
        items = items.iter().find_map(|item| match item {
            Item::Mod(module) if module.ident == component => {
                module.content.as_ref().map(|(_, nested)| nested.as_slice())
            }
            _ => None,
        })?;
    }
    items.iter().find(|item| match item {
        Item::Struct(value) => value.ident == name,
        Item::Enum(value) => value.ident == name,
        _ => false,
    })
}

fn item_generics(item: &Item) -> &syn::Generics {
    match item {
        Item::Struct(value) => &value.generics,
        Item::Enum(value) => &value.generics,
        _ => unreachable!(),
    }
}

fn has_nontrivial_generics(item: &Item) -> bool {
    let generics = item_generics(item);
    generics.where_clause.is_some()
        || generics.params.iter().any(|param| match param {
            GenericParam::Type(value) => !value.bounds.is_empty() || value.default.is_some(),
            GenericParam::Lifetime(value) => !value.bounds.is_empty(),
            GenericParam::Const(_) => true,
        })
}

pub(super) fn cfg_tokens(attrs: &[Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .map(|attr| attr.meta.to_token_stream().to_string())
        .collect()
}

fn impl_trait(impl_block: &ItemImpl) -> Option<&Path> {
    impl_block.trait_.as_ref().map(|(path, _)| path)
}

pub(super) fn default_impl_findings(
    source: &str,
    stmt_ok: impl Fn(&[Stmt]) -> bool,
) -> Vec<(String, usize)> {
    check_impls(source, "Default", |implementation| {
        implementation.items.len() == 1
            && implementation.items.iter().any(|item| {
                matches!(item, ImplItem::Fn(function) if function.sig.ident == "default" && stmt_ok(&function.block.stmts))
            })
    })
}

fn path_ends(path: &Path, expected: &str) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| segment.ident == expected)
}

fn self_field_member(stmts: &[Stmt], mutable: bool) -> Option<Member> {
    let [Stmt::Expr(Expr::Reference(reference), None)] = stmts else {
        return None;
    };
    let Expr::Field(field) = reference.expr.as_ref() else {
        return None;
    };
    if reference.mutability.is_some() != mutable
        || !matches!(field.base.as_ref(), Expr::Path(path) if path.path.is_ident("self"))
    {
        return None;
    }
    Some(field.member.clone())
}

pub(super) fn impl_range(src: &str, impl_block: &ItemImpl) -> Range<usize> {
    let mut range = impl_block.span().byte_range();
    let start = line_start(src, range.start);
    if src[start..range.start]
        .bytes()
        .all(|byte| byte.is_ascii_whitespace())
    {
        range.start = start;
    }
    while range.end < src.len() && src.as_bytes()[range.end].is_ascii_whitespace() {
        range.end += 1;
    }
    if range.end < src.len()
        && let Some(last_newline) = src[..range.end].rfind('\n')
    {
        range.end = last_newline + 1;
    }
    range
}

struct CandidateSeed {
    additions: Vec<Insertion>,
    skip: Option<&'static str>,
    type_name: String,
}

fn base_candidate(src: &str, impl_block: &ItemImpl, seed: CandidateSeed) -> Candidate {
    Candidate {
        skip: seed.skip,
        type_name: seed.type_name,
        additions: seed.additions,
        impl_ranges: vec![impl_range(src, impl_block)],
        replacements: Vec::new(),
        scope_path: Vec::new(),
        line: impl_block.impl_token.span.start().line,
    }
}

fn from_candidate(src: &str, impl_block: &ItemImpl) -> Option<Candidate> {
    let trait_path = impl_trait(impl_block)?;
    if !path_ends(trait_path, "From") || impl_block.items.len() != 1 {
        return None;
    }
    let segment = trait_path.segments.last()?;
    let PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    let GenericArgument::Type(source_ty) = args.args.first()? else {
        return None;
    };
    let ImplItem::Fn(method) = &impl_block.items[0] else {
        return None;
    };
    if method.sig.ident != "from" || method.sig.inputs.len() != 1 {
        return None;
    }
    let FnArg::Typed(arg) = method.sig.inputs.first()? else {
        return None;
    };
    if arg.ty.as_ref() != source_ty {
        return None;
    }
    let Pat::Ident(param) = arg.pat.as_ref() else {
        return None;
    };
    let [Stmt::Expr(body, None)] = method.block.stmts.as_slice() else {
        return None;
    };
    let type_name = self_ty_name(&impl_block.self_ty)?;
    if !is_from_ctor(body, &param.ident, &type_name) {
        return None;
    }
    Some(base_candidate(
        src,
        impl_block,
        CandidateSeed {
            additions: Vec::new(),
            skip: impl_block
                .generics
                .where_clause
                .as_ref()
                .map(|_| "impl has a where-clause"),
            type_name,
        },
    ))
}

fn is_from_ctor(expr: &Expr, param: &syn::Ident, type_name: &str) -> bool {
    match expr {
        Expr::Call(call) if call.args.len() == 1 => {
            let Some(arg) = call.args.first() else {
                return false;
            };
            if !matches!(arg, Expr::Path(path) if path.path.is_ident(param)) {
                return false;
            }
            matches!(call.func.as_ref(), Expr::Path(path) if {
                let names: Vec<_> = path.path.segments.iter().map(|s| s.ident.to_string()).collect();
                names == ["Self"] || names == [type_name] || (names.len() == 2 && (names[0] == "Self" || names[0] == type_name))
            })
        }
        Expr::Struct(value) if value.fields.len() == 1 && value.rest.is_none() => {
            let names: Vec<_> = value
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            (names == ["Self"] || names == [type_name])
                && matches!(value.fields.first().map(|f| &f.expr), Some(Expr::Path(path)) if path.path.is_ident(param))
        }
        _ => false,
    }
}

fn deref_candidate(src: &str, impl_block: &ItemImpl, _impls: &[&ItemImpl]) -> Option<Candidate> {
    let trait_path = impl_trait(impl_block)?;
    if !path_ends(trait_path, "Deref") || impl_block.items.len() != 2 {
        return None;
    }
    let target = impl_block.items.iter().find_map(|item| match item {
        ImplItem::Type(value) if value.ident == "Target" => Some(&value.ty),
        _ => None,
    })?;
    let method = impl_block.items.iter().find_map(|item| match item {
        ImplItem::Fn(value) if value.sig.ident == "deref" => Some(value),
        _ => None,
    })?;
    let member = self_field_member(&method.block.stmts, false)?;
    let type_name = self_ty_name(&impl_block.self_ty)?;
    Some(base_candidate(
        src,
        impl_block,
        CandidateSeed {
            additions: vec![Insertion {
                text: format!("{}|{}", member.to_token_stream(), target.to_token_stream()),
                at: 0,
            }],
            skip: None,
            type_name,
        },
    ))
}

fn display_candidate(src: &str, impl_block: &ItemImpl) -> Option<Candidate> {
    let trait_path = impl_trait(impl_block)?;
    if !path_ends(trait_path, "Display") || impl_block.items.len() != 1 {
        return None;
    }
    let ImplItem::Fn(method) = &impl_block.items[0] else {
        return None;
    };
    if method.sig.ident != "fmt" || method.block.stmts.len() != 1 {
        return None;
    }
    let formatter = method.sig.inputs.iter().find_map(|input| match input {
        FnArg::Typed(value) => match value.pat.as_ref() {
            Pat::Ident(ident) => Some(ident.ident.to_string()),
            _ => None,
        },
        FnArg::Receiver(_) => None,
    })?;
    let Stmt::Expr(body, None) = &method.block.stmts[0] else {
        return None;
    };
    let attr = display_attribute(src, body, &formatter)?;
    Some(base_candidate(
        src,
        impl_block,
        CandidateSeed {
            additions: vec![Insertion { text: attr, at: 0 }],
            skip: None,
            type_name: self_ty_name(&impl_block.self_ty)?,
        },
    ))
}

fn display_attribute(src: &str, body: &Expr, formatter: &str) -> Option<String> {
    if let Expr::MethodCall(call) = body {
        if call.method == "write_str"
            && matches!(call.receiver.as_ref(), Expr::Path(path) if path.path.is_ident(formatter))
            && call.args.len() == 1
        {
            let Expr::Lit(value) = call.args.first()? else {
                return None;
            };
            if !matches!(value.lit, Lit::Str(_)) {
                return None;
            }
            return Some(format!(
                "#[display({})]\n",
                source_slice(src, value.span())?
            ));
        }
        if call.method == "fmt" && call.args.len() == 1 {
            let Expr::Field(field) = call.receiver.as_ref() else {
                return None;
            };
            if matches!(call.args.first(), Some(Expr::Path(path)) if path.path.is_ident(formatter))
                && matches!(field.base.as_ref(), Expr::Path(path) if path.path.is_ident("self"))
                && matches!(&field.member, Member::Unnamed(index) if index.index == 0)
            {
                return Some("#[display(\"{_0}\")]\n".to_owned());
            }
        }
    }
    let Expr::Macro(mac) = body else { return None };
    if !path_ends(&mac.mac.path, "write") {
        return None;
    }
    let args = mac.mac.tokens.clone();
    let parsed = syn::parse2::<WriteArgs>(args).ok()?;
    if !matches!(&parsed.formatter, Expr::Path(path) if path.path.is_ident(formatter)) {
        return None;
    }
    if parsed.format.value().contains("{:#") {
        return None;
    }
    if parsed.args.len() == 1 && parsed.format.value() == "{}" && is_self_zero(&parsed.args[0]) {
        return Some("#[display(\"{_0}\")]\n".to_owned());
    }
    let lit = source_slice(src, parsed.format.span())?;
    let rendered = parsed
        .args
        .iter()
        .map(|arg| display_arg(src, arg))
        .collect::<Option<Vec<_>>>()?;
    if rendered.is_empty() {
        Some(format!("#[display({lit})]\n"))
    } else {
        Some(format!("#[display({lit}, {})]\n", rendered.join(", ")))
    }
}

struct WriteArgs {
    formatter: Expr,
    format: syn::LitStr,
    args: Vec<Expr>,
}

impl Parse for WriteArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let formatter = input.parse()?;
        input.parse::<syn::Token![,]>()?;
        let format = input.parse()?;
        let mut args = Vec::new();
        while input.parse::<Option<syn::Token![,]>>()?.is_some() && !input.is_empty() {
            args.push(input.parse()?);
        }
        Ok(Self {
            formatter,
            format,
            args,
        })
    }
}

fn source_slice(src: &str, span: Span) -> Option<&str> {
    src.get(span.byte_range())
}

fn display_arg(src: &str, arg: &Expr) -> Option<String> {
    let raw = source_slice(src, arg.span())?;
    Some(raw.strip_prefix("self.").unwrap_or(raw).to_owned())
}

fn is_self_zero(expr: &Expr) -> bool {
    matches!(expr, Expr::Field(field)
        if matches!(field.base.as_ref(), Expr::Path(path) if path.path.is_ident("self"))
            && matches!(&field.member, Member::Unnamed(index) if index.index == 0))
}

fn complete_additions(
    src: &str,
    item: &Item,
    impl_block: &ItemImpl,
    kind: Kind,
    impls: &[&ItemImpl],
    candidate: &mut Candidate,
) {
    let item_start = item_declaration_start(src, item);
    match kind {
        Kind::From => complete_from(src, item, impl_block, impls, item_start, candidate),
        Kind::Deref => complete_deref(src, item, item_start, candidate),
        Kind::Display => {
            if matches!(item, Item::Enum(_)) {
                candidate.skip = Some("enum Display requires per-variant analysis");
                return;
            }
            let attr = candidate
                .additions
                .pop()
                .expect("invariant: display_candidate always pushes exactly one addition");
            add_derive(src, item, kind.derive(), item_start, candidate);
            candidate.additions.push(Insertion {
                text: indent_attribute(src, item_start, &attr.text),
                at: item_start,
            });
        }
    }
}

/// `thiserror::Error` reads `#[from]` itself, on the field rather than the variant, and writes the
/// conversion from it; a second derive of `From` is what the compiler refuses, so the enum takes
/// the spelling its own derive already understands.
fn complete_from(
    src: &str,
    item: &Item,
    impl_block: &ItemImpl,
    impls: &[&ItemImpl],
    item_start: usize,
    candidate: &mut Candidate,
) {
    if let Item::Struct(value) = item {
        if field_count(&value.fields) != 1 {
            candidate.skip = Some("struct is not a single-field newtype");
            return;
        }
        let other_from = impls.iter().any(|other| {
            !std::ptr::eq(*other, impl_block)
                && self_ty_name(&other.self_ty).as_deref() == Some(&candidate.type_name)
                && impl_trait(other).is_some_and(|path| path_ends(path, "From"))
        });
        if other_from {
            candidate.skip = Some("other manual From impl conflicts with blanket newtype derive");
            return;
        }
    }
    let thiserror = derives_thiserror(item_attrs(item));
    if !thiserror {
        add_derive(src, item, Kind::From.derive(), item_start, candidate);
    }
    let Item::Enum(value) = item else {
        return;
    };
    let Some(variant_name) = from_variant(impl_block, &candidate.type_name) else {
        candidate.skip = Some("enum constructor is not an explicit variant");
        return;
    };
    let Some(variant) = value.variants.iter().find(|v| v.ident == variant_name) else {
        candidate.skip = Some("enum variant not found");
        return;
    };
    if thiserror {
        mark_thiserror_from(variant, candidate);
        return;
    }
    candidate.additions.push(Insertion {
        text: indent_attribute(
            src,
            line_start(src, variant.ident.span().byte_range().start),
            "#[from]\n",
        ),
        at: line_start(src, variant.ident.span().byte_range().start),
    });
}

fn derives_thiserror(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("derive"))
        .any(|attr| {
            attr.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)
                .is_ok_and(|derives| derives.iter().any(|path| path_ends(path, "Error")))
        })
}

/// Put `#[from]` on the field thiserror converts from. `#[from]` already
/// implies `#[source]`, and thiserror refuses to read both, so a `#[source]`
/// that is there becomes the `#[from]` rather than sitting beside it.
fn mark_thiserror_from(variant: &syn::Variant, candidate: &mut Candidate) {
    let [field] = variant.fields.iter().collect::<Vec<_>>()[..] else {
        candidate.skip = Some("thiserror `#[from]` needs a single-field variant");
        return;
    };
    if let Some(source) = field
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("source"))
    {
        candidate.replacements.push(Replacement {
            range: source.span().byte_range(),
            text: "#[from]".to_owned(),
        });
        return;
    }
    let at = field.attrs.first().map_or_else(
        || field.ty.span().byte_range().start,
        |attr| attr.span().byte_range().start,
    );
    candidate.additions.push(Insertion {
        at,
        text: "#[from] ".to_owned(),
    });
}

fn from_variant(impl_block: &ItemImpl, type_name: &str) -> Option<String> {
    let method = impl_block.items.iter().find_map(|item| match item {
        ImplItem::Fn(value) => Some(value),
        _ => None,
    })?;
    let [Stmt::Expr(Expr::Call(call), None)] = method.block.stmts.as_slice() else {
        return None;
    };
    let Expr::Path(path) = call.func.as_ref() else {
        return None;
    };
    let names: Vec<_> = path
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    if names.len() == 2 && (names[0] == "Self" || names[0] == type_name) {
        Some(names[1].clone())
    } else {
        None
    }
}

fn complete_deref(src: &str, item: &Item, item_start: usize, candidate: &mut Candidate) {
    let Item::Struct(value) = item else {
        candidate.skip = Some("Deref derive is limited to structs in this wave");
        return;
    };
    let Some(encoded) = candidate.additions.pop() else {
        return;
    };
    let Some((member, target)) = encoded.text.split_once('|') else {
        return;
    };
    let Some((field, field_ty)) = struct_field(value, member) else {
        candidate.skip = Some("multi-field struct has no clear deref field");
        return;
    };
    if normalized_tokens(field_ty) != target.replace(' ', "") {
        candidate.skip = Some("Target type differs from selected field type");
        return;
    }
    add_derive(src, item, Kind::Deref.derive(), item_start, candidate);
    if field_count(&value.fields) > 1 {
        let field_start = field_declaration_start(src, field);
        candidate.additions.push(Insertion {
            text: indent_attribute(src, field_start, "#[deref]\n"),
            at: field_start,
        });
    }
}

fn add_derive(src: &str, item: &Item, derive: &str, item_start: usize, candidate: &mut Candidate) {
    if let Some(attr) = item_attrs(item)
        .iter()
        .find(|attr| attr.path().is_ident("derive"))
    {
        let range = attr.span().byte_range();
        let Some(existing) = src.get(range.clone()) else {
            return;
        };
        if existing.contains(derive) {
            return;
        }
        candidate.replacements.push(Replacement {
            range,
            text: merge_derive(existing, derive),
        });
        return;
    }
    candidate.additions.push(Insertion {
        text: indent_attribute(src, item_start, &format!("#[derive({derive})]\n")),
        at: item_start,
    });
}

pub(super) fn merge_derive(existing: &str, derive: &str) -> String {
    let Some(close) = existing.rfind(')') else {
        return existing.to_owned();
    };
    if !existing.contains('\n') {
        let mut merged = existing.to_owned();
        merged.insert_str(close, &format!(", {derive}"));
        return merged;
    }
    let close_line = existing[..close].rfind('\n').map_or(0, |pos| pos + 1);
    let closing_indent = &existing[close_line..close];
    let before_close = existing[..close_line].trim_end_matches([' ', '\t', '\n']);
    let entry_start = before_close.rfind('\n').map_or(0, |pos| pos + 1);
    let entry_line = &before_close[entry_start..];
    let entry_indent: String = entry_line
        .chars()
        .take_while(char::is_ascii_whitespace)
        .collect();
    let indent = if entry_line.trim().is_empty() {
        format!("{closing_indent}    ")
    } else {
        entry_indent
    };
    let comma = if before_close.ends_with(',') { "" } else { "," };
    format!(
        "{}{}\n{indent}{derive},\n{}{}",
        before_close,
        comma,
        &existing[close_line..close],
        &existing[close..]
    )
}

fn item_declaration_start(src: &str, item: &Item) -> usize {
    let byte = match item {
        Item::Struct(value) => match &value.vis {
            Visibility::Inherited => value.struct_token.span.byte_range().start,
            visibility => visibility.span().byte_range().start,
        },
        Item::Enum(value) => match &value.vis {
            Visibility::Inherited => value.enum_token.span.byte_range().start,
            visibility => visibility.span().byte_range().start,
        },
        _ => item.span().byte_range().start,
    };
    line_start(src, byte)
}

pub(super) fn field_declaration_start(src: &str, field: &syn::Field) -> usize {
    let byte = match &field.vis {
        Visibility::Inherited => field.ident.as_ref().map_or_else(
            || field.ty.span().byte_range().start,
            |ident| ident.span().byte_range().start,
        ),
        visibility => visibility.span().byte_range().start,
    };
    line_start(src, byte)
}

pub(super) fn item_blocks(src: &str, impl_block: &ItemImpl) -> Result<Vec<BlockRange>, String> {
    let scope = impl_block.brace_token.span.open().byte_range().end
        ..impl_block.brace_token.span.close().byte_range().start;
    let spans: Vec<_> = impl_block
        .items
        .iter()
        .map(|item| item.span().byte_range())
        .collect();
    expand_blocks(src, scope, &spans).map_err(|error| format!("{error:?}"))
}

pub(super) fn method_blocks(src: &str, impl_block: &ItemImpl) -> Result<Vec<Range<usize>>, String> {
    item_blocks(src, impl_block).map(|blocks| blocks.into_iter().map(|block| block.bytes).collect())
}

pub(super) fn crate_manifest(workspace_root: &FsPath, source: &FsPath) -> Option<PathBuf> {
    source
        .ancestors()
        .take_while(|path| path.starts_with(workspace_root))
        .map(|path| path.join("Cargo.toml"))
        .find(|path| path.is_file())
}

pub(super) fn indent_attribute(src: &str, at: usize, attribute: &str) -> String {
    let indent: String = src[at..]
        .chars()
        .take_while(|ch| matches!(ch, ' ' | '\t'))
        .collect();
    attribute
        .lines()
        .map(|line| format!("{indent}{line}\n"))
        .collect()
}

fn normalized_tokens(ty: &Type) -> String {
    ty.to_token_stream().to_string().replace(' ', "")
}

fn field_count(fields: &Fields) -> usize {
    fields.iter().count()
}

fn struct_field<'a>(value: &'a ItemStruct, member: &str) -> Option<(&'a syn::Field, &'a Type)> {
    value.fields.iter().enumerate().find_map(|(index, field)| {
        let matches = field
            .ident
            .as_ref()
            .map_or_else(|| index.to_string() == member, |ident| ident == member);
        matches.then_some((field, &field.ty))
    })
}

fn coalesce_deref_mut(
    src: &str,
    file: &syn::File,
    mut candidates: Vec<Candidate>,
    kind: Kind,
) -> Vec<Candidate> {
    if kind != Kind::Deref {
        return candidates;
    }
    for scope in collect_scopes(file) {
        for mutable in scope.impls {
            let Some(path) = impl_trait(mutable) else {
                continue;
            };
            if !path_ends(path, "DerefMut") || mutable.items.len() != 1 {
                continue;
            }
            let Some(type_name) = self_ty_name(&mutable.self_ty) else {
                continue;
            };
            let Some(candidate) = candidates.iter_mut().find(|candidate| {
                candidate.type_name == type_name && candidate.scope_path == scope.path
            }) else {
                continue;
            };
            let ImplItem::Fn(method) = &mutable.items[0] else {
                continue;
            };
            let Some(member) = self_field_member(&method.block.stmts, true) else {
                continue;
            };
            candidate.impl_ranges.push(impl_range(src, mutable));
            if let Some(item) = find_type_in_scope(&file.items, &scope.path, &type_name) {
                let item_start = item_declaration_start(src, item);
                add_derive(src, item, "derive_more::DerefMut", item_start, candidate);
                if let Item::Struct(value) = item
                    && field_count(&value.fields) > 1
                    && let Some((selected, _)) =
                        struct_field(value, &member.to_token_stream().to_string())
                {
                    let field_start = field_declaration_start(src, selected);
                    candidate.additions.push(Insertion {
                        text: indent_attribute(src, field_start, "#[deref_mut]\n"),
                        at: field_start,
                    });
                }
            }
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::{check_impls, collect_named_macros};

    #[test]
    fn visits_nested_impls_in_source_order_with_check_specific_predicates() {
        let source = concat!(
            "impl Other for Outer {\n",
            " fn nested() {\n",
            "  impl fmt::Debug for module::Inner {}\n",
            " }\n",
            "}\n",
            "#[custom]\n",
            "impl Debug for Skipped {}\n",
            "impl Debug for Last {}\n",
            "impl Last {}\n",
        );
        let findings = check_impls(source, "Debug", |implementation| {
            implementation.attrs.is_empty()
        });
        assert_eq!(findings, [("Inner".to_owned(), 3), ("Last".to_owned(), 8)]);
    }

    #[test]
    fn ignores_invalid_source() {
        assert!(check_impls("impl {", "Debug", |_| true).is_empty());
    }

    #[test]
    fn collect_named_macros_filters_by_predicate_and_walks_modules() {
        let source = concat!(
            "macro_rules! keep { () => { enum X {} } }\n",
            "#[cfg(test)] mod tests { ",
            "macro_rules! nested { () => { const ALL: u8 = 0; } } ",
            "}\n",
            "macro_rules! drop { () => { struct Y; } }\n",
        );
        let findings = collect_named_macros(source, |tokens| {
            tokens.contains("enum") || tokens.contains("const ALL")
        });
        assert_eq!(findings, [("keep".to_owned(), 1), ("nested".to_owned(), 2)]);
    }
}
