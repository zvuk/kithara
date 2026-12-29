use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    ops::Range,
};

use anyhow::{Context as _, Result};
use kithara_devtools_context::manifest;
use kithara_devtools_ratchet::{
    fix::{FixOutcome, SourceRewriter, deletion_range, line_start},
    parse::{collect_scopes, self_ty_name},
    violation::{Severity, Violation},
    walker::relative_to,
};
use quote::ToTokens;
use syn::{
    Attribute, Expr, Fields, FnArg, GenericArgument, ImplItem, ImplItemFn, Item, ItemImpl,
    ItemStruct, Member, Meta, Pat, Path, PathArguments, ReceiverKind, ReturnType, Safety, Stmt,
    Token, Type, UseTree, Visibility, ext::IdentExt as _, parse_quote, punctuated::Punctuated,
    spanned::Spanned,
};

use super::{
    Check, Context, Fixer,
    derivable_support::{
        attr_path_is, attrs_match_config, cfg_tokens, conditional_attr, crate_manifest,
        field_declaration_start, impl_range, indent_attribute, merge_derive, meta_matches,
        method_blocks,
    },
};
#[cfg(test)]
use crate::config::DerivableGetterConfig;
use crate::config::QualifiedDerefRemap;

pub(crate) mod consts {
    pub(crate) const ID: &str = "derivable_getter";
}

pub(crate) struct DerivableGetter;

impl DerivableGetter {
    fn apply_fix(ctx: &Context<'_>, _apply: bool) -> Result<FixOutcome> {
        let cfg = &ctx.config.thresholds.derivable_getter;
        if !cfg.enabled {
            return Ok(FixOutcome::default());
        }
        let redundant = (ctx
            .redundant_accessors
            .context("missing redundant-accessor lookup")?)(
            ctx.metadata,
            ctx.workspace_root,
            ctx.scope,
        )?;
        let mut outcome = FixOutcome::default();
        let mut manifests = BTreeSet::new();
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
            let analysis = analyze(
                &src,
                &file,
                &rel,
                &redundant,
                &cfg.blocking_impl_attrs,
                &cfg.qualified_deref_remaps,
            );
            for finding in &analysis.findings {
                if let Some(reason) = &finding.skip {
                    outcome.skipped.push(format!(
                        "{rel}:{}: {}::{}: {reason}",
                        finding.line, finding.type_name, finding.method
                    ));
                } else {
                    outcome.changes.push(format!(
                        "{rel}:{}: derived {}::{} from field `{}`",
                        finding.line, finding.type_name, finding.method, finding.field
                    ));
                }
            }
            if analysis.edits.is_empty() {
                continue;
            }
            let mut rewriter = SourceRewriter::new(&src);
            for edit in analysis.edits {
                rewriter.replace(edit.range, edit.text);
            }
            let rewritten = rewriter.finish().context("apply derivable getter edits")?;
            ctx.scan.write(path, rewritten)?;
            outcome.writes += 1;
            if let Some(manifest) = crate_manifest(ctx.workspace_root, path) {
                manifests.insert(manifest);
            }
        }

        for manifest in manifests {
            let source = fs::read_to_string(&manifest)
                .with_context(|| format!("read {}", manifest.display()))?;
            let Some(rewritten) =
                manifest::add_workspace_dependency(&source, "fieldwork", &manifest, ctx.metadata)?
            else {
                continue;
            };
            fs::write(&manifest, rewritten)
                .with_context(|| format!("write {}", manifest.display()))?;
            outcome.writes += 1;
            outcome.changes.push(format!(
                "{}: added workspace fieldwork dependency",
                relative_to(ctx.workspace_root, &manifest).display()
            ));
        }
        Ok(outcome)
    }
}

impl Check<crate::config::IdiomsConfig> for DerivableGetter {
    /// A getter is skipped if paired with a public field by
    /// `redundant_accessors`. That declaration can live in another module, so
    /// this file's verdict depends on other files.
    fn caches_by_file(&self) -> bool {
        false
    }

    fn fixer(&self) -> Option<Fixer> {
        Some(Self::apply_fix)
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.derivable_getter;
        if !cfg.enabled {
            return Ok(Vec::new());
        }
        let redundant = (ctx
            .redundant_accessors
            .context("missing redundant-accessor lookup")?)(
            ctx.metadata,
            ctx.workspace_root,
            ctx.scope,
        )?;
        let mut violations = Vec::new();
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
            let analysis = analyze(
                &src,
                &file,
                &rel,
                &redundant,
                &cfg.blocking_impl_attrs,
                &cfg.qualified_deref_remaps,
            );
            for finding in analysis.findings {
                if !finding.lint {
                    continue;
                }
                let detail = finding.skip.map_or_else(
                    || {
                        format!(
                            "{} accessor {}::{} for field `{}` can be generated with fieldwork",
                            finding.kind.label(),
                            finding.type_name,
                            finding.method,
                            finding.field
                        )
                    },
                    |reason| {
                        format!(
                            "{} accessor {}::{} for field `{}` is derivable but autofix will skip: {reason}",
                            finding.kind.label(),
                            finding.type_name,
                            finding.method,
                            finding.field
                        )
                    },
                );
                violations.push(emit(
                    cfg.severity,
                    format!("{rel}:{}:0", finding.line),
                    detail,
                ));
            }
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

fn emit(severity: Severity, key: String, message: String) -> Violation {
    severity.violation(consts::ID, key, message)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum AccessorKind {
    Get,
    GetMut,
    Set,
    With,
}

impl AccessorKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Get => "read",
            Self::GetMut => "mutable",
            Self::Set => "mutating setter",
            Self::With => "owned chainable setter",
        }
    }
}

fn method_attr_is_reproducible(attr: &Attribute, kind: AccessorKind) -> bool {
    if attr.path().is_ident("doc") {
        return matches!(
            &attr.meta,
            syn::Meta::NameValue(value)
                if matches!(&value.value, Expr::Lit(literal) if matches!(&literal.lit, syn::Lit::Str(_)))
        );
    }
    matches!(&attr.meta, syn::Meta::Path(_))
        && (attr.path().is_ident("inline")
            || (kind == AccessorKind::With && attr.path().is_ident("must_use")))
}

fn unreproducible_method_reason(
    method: &ImplItemFn,
    detected: &DetectedAccessor<'_>,
    impl_block: &ItemImpl,
    strukt: Option<&ItemStruct>,
) -> Option<String> {
    let kind = detected.kind;
    if strukt.is_some_and(fieldwork_configured) {
        return Some("struct already has fieldwork configuration".to_owned());
    }
    if strukt.is_some_and(|item| conditional_field_target(item, &detected.field)) {
        return Some("conditional compilation can change the target field".to_owned());
    }
    let unsupported_doc =
        |meta: &Meta| attr_path_is(meta.path(), "doc") && !matches!(meta, Meta::NameValue(_));
    if strukt.is_some_and(|item| {
        item.fields
            .iter()
            .flat_map(|field| &field.attrs)
            .any(|attr| meta_matches(&attr.meta, &unsupported_doc))
    }) {
        return Some("fieldwork requires name-value field doc attributes".to_owned());
    }
    if matches!(kind, AccessorKind::Set | AccessorKind::With) {
        if let Some(Stmt::Expr(Expr::Assign(assign), _)) = method.block.stmts.first()
            && (!assign.attrs.is_empty()
                || matches!(&*assign.left, Expr::Field(field) if !field.attrs.is_empty()))
        {
            return Some("fieldwork cannot reproduce assignment attributes".to_owned());
        }
        if method.sig.constness.is_some() {
            return Some("const accessor is outside this autofix".to_owned());
        }
        if strukt.is_some_and(|strukt| cfg_tokens(&strukt.attrs) != cfg_tokens(&impl_block.attrs)) {
            return Some("#[cfg] on impl differs from struct".to_owned());
        }
    }
    let attr = method
        .attrs
        .iter()
        .find(|attr| !method_attr_is_reproducible(attr, kind))?;
    let name = attr.path().segments.last().map_or_else(
        || attr.path().to_token_stream().to_string(),
        |segment| segment.ident.to_string(),
    );
    Some(format!(
        "fieldwork cannot reproduce the `{name}` method attribute"
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BodyKind {
    Borrow,
    Move,
    BorrowMut,
    Assign,
    AssignUnit,
    OptionSetSome,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Adjustment {
    Default,
    CopyFalse,
    CopyTrue,
    DerefFalse,
    SetChainFalse,
    OptionSetSome,
}

impl Adjustment {
    const fn option(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::CopyFalse => Some("copy = false"),
            Self::CopyTrue => Some("copy"),
            Self::DerefFalse => Some("deref = false"),
            Self::SetChainFalse => Some("chain = false"),
            Self::OptionSetSome => Some("option_set_some"),
        }
    }
}

struct DetectedAccessor<'a> {
    kind: AccessorKind,
    body: BodyKind,
    return_ty: Option<&'a Type>,
    value_ty: Option<&'a Type>,
    field: String,
}

#[derive(Clone)]
struct RawAccessor<'a> {
    method: &'a ImplItemFn,
    impl_block: &'a ItemImpl,
    kind: AccessorKind,
    body: BodyKind,
    block: Option<Range<usize>>,
    block_error: Option<String>,
    return_ty: Option<&'a Type>,
    value_ty: Option<&'a Type>,
    field: String,
    type_name: String,
}

struct Converted<'a> {
    plan: Adjustment,
    raw: RawAccessor<'a>,
}

struct Finding {
    kind: AccessorKind,
    skip: Option<String>,
    field: String,
    method: String,
    type_name: String,
    lint: bool,
    line: usize,
}

struct Edit {
    range: Range<usize>,
    text: String,
}

struct FileAnalysis {
    edits: Vec<Edit>,
    findings: Vec<Finding>,
}

enum FieldworkMode {
    Concise { default_visibility: String },
    OptIn,
}

struct Completion<'a, 'out> {
    insertions: &'out mut BTreeMap<usize, Vec<String>>,
    scoped_names: &'a BTreeSet<String>,
    edits: &'out mut Vec<Edit>,
    findings: &'out mut Vec<Finding>,
    qualified_deref_remaps: &'a [QualifiedDerefRemap],
    src: &'a str,
}

#[derive(Default)]
struct FieldMethods<'a> {
    field: Option<&'a syn::Field>,
    get: Option<&'a Converted<'a>>,
    get_mut: Option<&'a Converted<'a>>,
    set: Option<&'a Converted<'a>>,
    with: Option<&'a Converted<'a>>,
}

fn analyze(
    src: &str,
    file: &syn::File,
    rel: &str,
    redundant: &BTreeSet<String>,
    blocking_impl_attrs: &[String],
    qualified_deref_remaps: &[QualifiedDerefRemap],
) -> FileAnalysis {
    let mut findings = Vec::new();
    let mut insertions = BTreeMap::<usize, Vec<String>>::new();
    let mut edits = Vec::new();
    let import_scopes = qualified_deref_import_scopes(file, qualified_deref_remaps);

    for scope in collect_scopes(file) {
        let mod_prefix = if scope.path.is_empty() {
            String::new()
        } else {
            format!("{}::", scope.path.join("::"))
        };
        let mut by_type = BTreeMap::new();
        for &impl_block in &scope.impls {
            if impl_block.trait_.is_some()
                || attrs_match_config(&impl_block.attrs, blocking_impl_attrs)
            {
                continue;
            }
            let Some(type_name) = self_ty_name(&impl_block.self_ty) else {
                continue;
            };
            let name = type_name.strip_prefix("r#").unwrap_or(&type_name);
            let mut declarations = scope
                .structs
                .iter()
                .copied()
                .filter(|item| item.ident.unraw() == name);
            let strukt = declarations.next();
            let ambiguous = declarations.next().is_some();
            let blocks = method_blocks(src, impl_block);
            for (index, item) in impl_block.items.iter().enumerate() {
                let ImplItem::Fn(method) = item else {
                    continue;
                };
                let Some(detected) = detect(method) else {
                    continue;
                };
                let reason = if ambiguous {
                    Some("multiple struct declarations in the same scope".to_owned())
                } else {
                    unreproducible_method_reason(method, &detected, impl_block, strukt)
                };
                if let Some(reason) = reason {
                    findings.push(Finding {
                        skip: Some(reason),
                        field: detected.field,
                        kind: detected.kind,
                        line: method.sig.fn_token.span.start().line,
                        method: method.sig.ident.to_string(),
                        type_name: type_name.clone(),
                        lint: false,
                    });
                    continue;
                }
                let key = format!("{rel}::{mod_prefix}{type_name}::{}", method.sig.ident);
                if redundant.contains(&key) {
                    continue;
                }
                let (block, block_error) = match &blocks {
                    Ok(blocks) => (blocks.get(index).cloned(), None),
                    Err(reason) => (None, Some(reason.clone())),
                };
                let (_, accessors) = by_type
                    .entry(name.to_owned())
                    .or_insert_with(|| (strukt, Vec::new()));
                accessors.push(RawAccessor {
                    block,
                    block_error,
                    impl_block,
                    method,
                    body: detected.body,
                    field: detected.field,
                    kind: detected.kind,
                    return_ty: detected.return_ty,
                    type_name: type_name.clone(),
                    value_ty: detected.value_ty,
                });
            }
        }

        let scoped_names = import_scopes
            .iter()
            .filter(|(_, scopes)| scopes.contains(&scope.path))
            .map(|(name, _)| name.clone())
            .collect();
        for (local, raw) in by_type.into_values() {
            let mut completion = Completion {
                qualified_deref_remaps,
                src,
                edits: &mut edits,
                findings: &mut findings,
                insertions: &mut insertions,
                scoped_names: &scoped_names,
            };
            complete_type(&mut completion, local, raw);
        }
    }

    for (at, values) in insertions {
        edits.push(Edit {
            range: at..at,
            text: values.concat(),
        });
    }
    FileAnalysis { edits, findings }
}

fn complete_type<'a>(
    completion: &mut Completion<'_, '_>,
    strukt: Option<&'a ItemStruct>,
    raw: Vec<RawAccessor<'a>>,
) {
    let mut claimed = BTreeSet::new();
    let mut converted = Vec::new();
    for accessor in raw {
        let (plan, skip) = match conversion_reason(completion, strukt, &accessor, &claimed) {
            Ok(plan) => const_accessor_reason(strukt, &accessor).map_or_else(
                || {
                    qualification_guard_reason(completion, strukt, &accessor, plan)
                        .map_or((Some(plan), None), |reason| (None, Some(reason)))
                },
                |reason| (None, Some(reason.to_owned())),
            ),
            Err(reason) => (None, Some(reason.to_owned())),
        };
        completion.findings.push(Finding {
            skip,
            field: accessor.field.clone(),
            kind: accessor.kind,
            line: accessor.method.sig.fn_token.span.start().line,
            method: accessor.method.sig.ident.to_string(),
            type_name: accessor.type_name.clone(),
            lint: true,
        });
        if let Some(plan) = plan {
            claimed.insert((accessor.field.clone(), accessor.kind));
            converted.push(Converted {
                plan,
                raw: accessor,
            });
        }
    }
    let Some(strukt) = strukt else { return };
    if converted.is_empty() {
        return;
    }

    let mode = fieldwork_mode(strukt, &converted);

    add_struct_attributes(
        completion.src,
        strukt,
        &converted,
        &mode,
        completion.insertions,
        completion.edits,
    );
    let mut fields = BTreeMap::<String, FieldMethods<'_>>::new();
    for conversion in &converted {
        let entry = fields.entry(conversion.raw.field.clone()).or_default();
        entry.field = struct_field(strukt, &conversion.raw.field);
        match conversion.raw.kind {
            AccessorKind::Get => entry.get = Some(conversion),
            AccessorKind::GetMut => entry.get_mut = Some(conversion),
            AccessorKind::Set => entry.set = Some(conversion),
            AccessorKind::With => entry.with = Some(conversion),
        }
    }
    for methods in fields.values() {
        let Some(field) = methods.field else { continue };
        add_field_attributes(completion.src, field, methods, &mode, completion.insertions);
    }

    for &impl_block in collect_impls(&converted).values() {
        let matching: Vec<_> = converted
            .iter()
            .filter(|conversion| std::ptr::eq(conversion.raw.impl_block, impl_block))
            .collect();
        if matching.len() == impl_block.items.len() {
            completion.edits.push(Edit {
                range: impl_range(completion.src, impl_block),
                text: String::new(),
            });
        } else {
            for conversion in matching {
                if let Some(range) = &conversion.raw.block {
                    completion.edits.push(Edit {
                        range: deletion_range(completion.src, range.clone()),
                        text: String::new(),
                    });
                }
            }
        }
    }
}

fn const_accessor_reason(
    strukt: Option<&ItemStruct>,
    accessor: &RawAccessor<'_>,
) -> Option<&'static str> {
    accessor.method.sig.constness?;
    let field = struct_field(strukt?, &accessor.field)?;
    (!const_body_is_reproducible(accessor, &field.ty))
        .then_some("fieldwork cannot reproduce a const accessor for this return type")
}

fn const_body_is_reproducible(accessor: &RawAccessor<'_>, field_ty: &Type) -> bool {
    let Some(return_ty) = accessor.return_ty else {
        return false;
    };
    match accessor.kind {
        AccessorKind::Get => {
            (accessor.body == BodyKind::Move && return_ty == field_ty)
                || (accessor.body == BodyKind::Borrow
                    && is_reference_to(return_ty, field_ty, false))
        }
        AccessorKind::GetMut => {
            accessor.body == BodyKind::BorrowMut && is_reference_to(return_ty, field_ty, true)
        }
        AccessorKind::Set | AccessorKind::With => false,
    }
}

fn conversion_reason<'a>(
    completion: &Completion<'_, '_>,
    strukt: Option<&ItemStruct>,
    accessor: &RawAccessor<'a>,
    claimed: &BTreeSet<(String, AccessorKind)>,
) -> Result<Adjustment, &'static str> {
    let Some(strukt) = strukt else {
        return Err("struct declared in another file");
    };
    if cfg_tokens(&strukt.attrs) != cfg_tokens(&accessor.impl_block.attrs) {
        return Err("#[cfg] on impl differs from struct");
    }
    if !impl_scope_matches_struct(strukt, accessor.impl_block) {
        return Err("impl generics or bounds differ from struct");
    }
    if accessor
        .impl_block
        .attrs
        .iter()
        .any(|attr| !attr_path_is(attr.path(), "cfg"))
    {
        return Err("impl has a non-cfg attribute");
    }
    if method_body_has_comment(completion.src, accessor.method) {
        return Err("method body contains a comment");
    }
    if accessor.block_error.is_some() {
        return Err("comment-preserving block expansion failed");
    }
    if claimed.contains(&(accessor.field.clone(), accessor.kind)) {
        return Err("field already has a convertible accessor of this kind");
    }
    let Some(field) = struct_field(strukt, &accessor.field) else {
        return Err("target is not a field on the same-file struct");
    };
    if !field_is_line_aligned(completion.src, field) {
        return Err("field declaration is not line-aligned");
    }
    let remap = qualified_deref_remap_in_scope(
        &field.ty,
        completion.qualified_deref_remaps,
        completion.scoped_names,
    );
    plan_method(
        &field.ty,
        accessor.return_ty,
        accessor.value_ty,
        accessor.kind,
        accessor.body,
        remap.is_some(),
    )
}

fn impl_scope_matches_struct(strukt: &ItemStruct, impl_block: &ItemImpl) -> bool {
    let (struct_generics, type_generics, struct_where) = strukt.generics.split_for_impl();
    let (impl_generics, _, impl_where) = impl_block.generics.split_for_impl();
    let name = &strukt.ident;
    let expected_type: Type = parse_quote!(#name #type_generics);
    struct_generics.to_token_stream().to_string() == impl_generics.to_token_stream().to_string()
        && struct_where == impl_where
        && *impl_block.self_ty == expected_type
}

fn qualification_guard_reason(
    completion: &Completion<'_, '_>,
    strukt: Option<&ItemStruct>,
    accessor: &RawAccessor<'_>,
    plan: Adjustment,
) -> Option<String> {
    if plan != Adjustment::Default
        || !matches!(accessor.kind, AccessorKind::Get | AccessorKind::GetMut)
    {
        return None;
    }
    let field = struct_field(strukt?, &accessor.field)?;
    let remap = qualified_deref_remap_in_scope(
        &field.ty,
        completion.qualified_deref_remaps,
        completion.scoped_names,
    )?;
    Some(format!(
        "fieldwork fully qualifies the imported {} deref target",
        remap.scoped_name
    ))
}

fn qualified_deref_remap_in_scope<'a>(
    ty: &Type,
    remaps: &'a [QualifiedDerefRemap],
    scoped_names: &BTreeSet<String>,
) -> Option<&'a QualifiedDerefRemap> {
    let Type::Path(path) = ty else { return None };
    let field_type = &path.path.segments.last()?.ident;
    remaps.iter().find(|remap| {
        field_type == remap.field_type.as_str() && scoped_names.contains(&remap.scoped_name)
    })
}

fn qualified_deref_import_scopes(
    file: &syn::File,
    remaps: &[QualifiedDerefRemap],
) -> BTreeMap<String, BTreeSet<Vec<String>>> {
    remaps
        .iter()
        .map(|remap| {
            (
                remap.scoped_name.clone(),
                import_scopes(file, &remap.scoped_name),
            )
        })
        .collect()
}

fn import_scopes(file: &syn::File, scoped_name: &str) -> BTreeSet<Vec<String>> {
    let mut scopes = BTreeSet::new();
    collect_import_scopes(&file.items, &mut Vec::new(), scoped_name, &mut scopes);
    scopes
}

fn collect_import_scopes(
    items: &[Item],
    path: &mut Vec<String>,
    scoped_name: &str,
    scopes: &mut BTreeSet<Vec<String>>,
) {
    if items
        .iter()
        .any(|item| matches!(item, Item::Use(item_use) if use_tree_imports_name(&item_use.tree, &mut Vec::new(), scoped_name)))
    {
        scopes.insert(path.clone());
    }
    for item in items {
        if let Item::Mod(module) = item
            && let Some((_, items)) = &module.content
        {
            path.push(module.ident.to_string());
            collect_import_scopes(items, path, scoped_name, scopes);
            path.pop();
        }
    }
}

fn use_tree_imports_name(tree: &UseTree, prefix: &mut Vec<String>, scoped_name: &str) -> bool {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            let imports = use_tree_imports_name(&path.tree, prefix, scoped_name);
            prefix.pop();
            imports
        }
        UseTree::Name(name) => name.ident == scoped_name,
        UseTree::Rename(rename) => rename.rename == scoped_name,
        UseTree::Glob(_) => prefix == &["std", "path"],
        UseTree::Group(group) => group
            .items
            .iter()
            .any(|item| use_tree_imports_name(item, prefix, scoped_name)),
    }
}

fn field_is_line_aligned(src: &str, field: &syn::Field) -> bool {
    let byte = match &field.vis {
        Visibility::Inherited => field.ident.as_ref().map_or_else(
            || field.ty.span().byte_range().start,
            |ident| ident.span().byte_range().start,
        ),
        visibility => visibility.span().byte_range().start,
    };
    src[line_start(src, byte)..byte]
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t'))
}

fn plan_method(
    field_ty: &Type,
    return_ty: Option<&Type>,
    value_ty: Option<&Type>,
    kind: AccessorKind,
    body: BodyKind,
    path_in_scope: bool,
) -> Result<Adjustment, &'static str> {
    if kind == AccessorKind::Set {
        if value_ty != Some(field_ty) {
            return Err("fieldwork cannot reproduce the exact setter parameter");
        }
        return match body {
            BodyKind::Assign => Ok(Adjustment::Default),
            BodyKind::AssignUnit => Ok(Adjustment::SetChainFalse),
            _ => Err("fieldwork cannot reproduce the exact mutating setter"),
        };
    }
    let Some(return_ty) = return_ty else {
        return Err("fieldwork cannot reproduce an accessor without a return type");
    };
    if kind == AccessorKind::With {
        if body == BodyKind::Assign && value_ty == Some(field_ty) && is_self_type(return_ty) {
            return Ok(Adjustment::Default);
        }
        if body == BodyKind::OptionSetSome
            && value_ty.is_some_and(|value_ty| option_inner(field_ty) == Some(value_ty))
            && is_self_type(return_ty)
        {
            return Ok(Adjustment::OptionSetSome);
        }
        return Err("fieldwork cannot reproduce the exact owned setter");
    }
    if kind == AccessorKind::Get
        && option_inner(field_ty).is_some()
        && is_reference_to(return_ty, field_ty, false)
    {
        return Err("direct &Option<T> access is outside this autofix");
    }

    let default = match kind {
        AccessorKind::Get => Some(get_return_type(field_ty, true, true, path_in_scope)),
        AccessorKind::GetMut => get_mut_return_type(field_ty, true, path_in_scope),
        AccessorKind::Set | AccessorKind::With => unreachable!(),
    };
    if default.as_ref().is_some_and(|ty| ty == return_ty) {
        return Ok(Adjustment::Default);
    }
    if kind == AccessorKind::Get && body == BodyKind::Move && field_ty == return_ty {
        return Ok(Adjustment::CopyTrue);
    }
    if kind == AccessorKind::Get && is_copy_type(field_ty) {
        let copy_false = get_return_type(field_ty, false, true, path_in_scope);
        if &copy_false == return_ty {
            return Ok(Adjustment::CopyFalse);
        }
    }
    if auto_deref_target(field_ty, kind, path_in_scope).is_some()
        || option_inner(field_ty)
            .is_some_and(|inner| auto_deref_target(inner, kind, path_in_scope).is_some())
    {
        let deref_false = match kind {
            AccessorKind::Get => Some(get_return_type(field_ty, true, false, path_in_scope)),
            AccessorKind::GetMut => get_mut_return_type(field_ty, false, path_in_scope),
            AccessorKind::Set | AccessorKind::With => unreachable!(),
        };
        if deref_false.as_ref().is_some_and(|ty| ty == return_ty) {
            return Ok(Adjustment::DerefFalse);
        }
    }
    Err("fieldwork cannot reproduce the exact return type")
}

fn detect(method: &ImplItemFn) -> Option<DetectedAccessor<'_>> {
    let signature = &method.sig;
    if signature.asyncness.is_some()
        || matches!(signature.safety, Safety::Unsafe(_))
        || signature.abi.is_some()
        || signature.variadic.is_some()
        || !signature.generics.params.is_empty()
        || signature.generics.where_clause.is_some()
    {
        return None;
    }
    if signature.inputs.iter().any(|input| match input {
        FnArg::Receiver(receiver) => !receiver.attrs.is_empty(),
        FnArg::Typed(argument) => !argument.attrs.is_empty(),
    }) {
        return None;
    }
    if signature.ident.to_string().starts_with("with_") {
        return detect_with(method);
    }
    if signature.ident.to_string().starts_with("set_") {
        return detect_set(method);
    }
    if signature.inputs.len() != 1 {
        return None;
    }
    let FnArg::Receiver(receiver) = signature.inputs.first()? else {
        return None;
    };
    let ReceiverKind::Reference(_, lifetime, mutability) = &receiver.kind else {
        return None;
    };
    if lifetime.is_some() {
        return None;
    }
    let ReturnType::Type(_, return_ty) = &signature.output else {
        return None;
    };
    let [Stmt::Expr(body, None)] = method.block.stmts.as_slice() else {
        return None;
    };

    if mutability.is_some() {
        let Expr::Reference(reference) = body else {
            return None;
        };
        if !reference.attrs.is_empty() || reference.mutability.is_none() {
            return None;
        }
        let field = direct_self_field(&reference.expr)?;
        return Some(DetectedAccessor {
            field,
            return_ty: Some(return_ty),
            body: BodyKind::BorrowMut,
            kind: AccessorKind::GetMut,
            value_ty: None,
        });
    }

    match body {
        Expr::Reference(reference)
            if reference.attrs.is_empty() && reference.mutability.is_none() =>
        {
            Some(DetectedAccessor {
                return_ty: Some(return_ty),
                body: BodyKind::Borrow,
                field: direct_self_field(&reference.expr)?,
                kind: AccessorKind::Get,
                value_ty: None,
            })
        }
        Expr::Field(_) => Some(DetectedAccessor {
            return_ty: Some(return_ty),
            body: BodyKind::Move,
            field: direct_self_field(body)?,
            kind: AccessorKind::Get,
            value_ty: None,
        }),
        _ => None,
    }
}

fn detect_with(method: &ImplItemFn) -> Option<DetectedAccessor<'_>> {
    let signature = &method.sig;
    let method_name = signature.ident.to_string();
    if method_name == "with_" || signature.inputs.len() != 2 {
        return None;
    }
    let FnArg::Receiver(receiver) = signature.inputs.first()? else {
        return None;
    };
    if !matches!(receiver.kind, ReceiverKind::Value) || receiver.mutability.is_none() {
        return None;
    }
    let FnArg::Typed(value) = signature.inputs.iter().nth(1)? else {
        return None;
    };
    let Pat::Ident(argument) = value.pat.as_ref() else {
        return None;
    };
    if argument.by_ref.is_some() || argument.mutability.is_some() || argument.subpat.is_some() {
        return None;
    }
    let ReturnType::Type(_, return_ty) = &signature.output else {
        return None;
    };
    if !is_self_type(return_ty) {
        return None;
    }
    let [
        Stmt::Expr(Expr::Assign(assign), Some(_)),
        Stmt::Expr(tail, None),
    ] = method.block.stmts.as_slice()
    else {
        return None;
    };
    if !expr_is_ident(tail, "self") {
        return None;
    }
    let argument_name = argument.ident.to_string();
    let body = if expr_is_ident(&assign.right, &argument_name) {
        BodyKind::Assign
    } else if is_some_of_ident(&assign.right, &argument_name) {
        BodyKind::OptionSetSome
    } else {
        return None;
    };
    Some(DetectedAccessor {
        body,
        return_ty: Some(return_ty),
        field: self_field_name(&assign.left)?,
        kind: AccessorKind::With,
        value_ty: Some(&value.ty),
    })
}

fn detect_set(method: &ImplItemFn) -> Option<DetectedAccessor<'_>> {
    let signature = &method.sig;
    if signature.ident == "set_" || signature.inputs.len() != 2 {
        return None;
    }
    let FnArg::Receiver(receiver) = signature.inputs.first()? else {
        return None;
    };
    let ReceiverKind::Reference(_, lifetime, mutability) = &receiver.kind else {
        return None;
    };
    if lifetime.is_some() || mutability.is_none() {
        return None;
    }
    let FnArg::Typed(value) = signature.inputs.iter().nth(1)? else {
        return None;
    };
    let Pat::Ident(argument) = value.pat.as_ref() else {
        return None;
    };
    if argument.by_ref.is_some() || argument.mutability.is_some() || argument.subpat.is_some() {
        return None;
    }
    let (return_ty, body_kind) = match &signature.output {
        ReturnType::Default => (None, BodyKind::AssignUnit),
        ReturnType::Type(_, ty) if matches!(ty.as_ref(), Type::Tuple(tuple) if tuple.elems.is_empty()) => {
            (None, BodyKind::AssignUnit)
        }
        ReturnType::Type(_, ty) if is_mut_self_reference(ty) => (Some(&**ty), BodyKind::Assign),
        ReturnType::Type(..) => return None,
    };
    let assign = match method.block.stmts.as_slice() {
        [Stmt::Expr(Expr::Assign(assign), _)] if return_ty.is_none() => assign,
        [
            Stmt::Expr(Expr::Assign(assign), Some(_)),
            Stmt::Expr(tail, None),
        ] if return_ty.is_some() && expr_is_ident(tail, "self") => assign,
        _ => return None,
    };
    if !expr_is_ident(&assign.right, &argument.ident.to_string()) {
        return None;
    }
    Some(DetectedAccessor {
        body: body_kind,
        return_ty,
        field: self_field_name(&assign.left)?,
        kind: AccessorKind::Set,
        value_ty: Some(&value.ty),
    })
}

fn is_mut_self_reference(ty: &Type) -> bool {
    let Type::Reference(reference) = ty else {
        return false;
    };
    reference.mutability.is_some() && is_self_type(&reference.elem)
}

fn expr_is_ident(expr: &Expr, ident: &str) -> bool {
    matches!(expr, Expr::Path(path) if path.attrs.is_empty() && path.path.is_ident(ident))
}

fn is_some_of_ident(expr: &Expr, ident: &str) -> bool {
    let Expr::Call(call) = expr else { return false };
    call.attrs.is_empty()
        && expr_is_ident(&call.func, "Some")
        && call.args.len() == 1
        && call
            .args
            .first()
            .is_some_and(|argument| expr_is_ident(argument, ident))
}

fn is_self_type(ty: &Type) -> bool {
    matches!(ty, Type::Path(path) if path.qself.is_none() && path.path.is_ident("Self"))
}

fn direct_self_field(expr: &Expr) -> Option<String> {
    if matches!(expr, Expr::Field(field) if !field.attrs.is_empty()) {
        return None;
    }
    self_field_name(expr)
}

fn self_field_name(expr: &Expr) -> Option<String> {
    let Expr::Field(field) = expr else {
        return None;
    };
    if !expr_is_ident(&field.base, "self") {
        return None;
    }
    match &field.member {
        Member::Named(ident) => Some(ident.to_string()),
        Member::Unnamed(index) => Some(index.index.to_string()),
    }
}

fn method_body_has_comment(src: &str, method: &ImplItemFn) -> bool {
    let range = method.block.span().byte_range();
    src.get(range)
        .is_some_and(|body| body.contains("//") || body.contains("/*"))
}

fn add_struct_attributes(
    src: &str,
    strukt: &ItemStruct,
    converted: &[Converted<'_>],
    mode: &FieldworkMode,
    insertions: &mut BTreeMap<usize, Vec<String>>,
    edits: &mut Vec<Edit>,
) {
    let start = struct_declaration_start(src, strukt);
    let derive = strukt
        .attrs
        .iter()
        .find(|attr| attr_path_is(attr.path(), "derive"));
    if let Some(attr) = derive {
        let range = attr.span().byte_range();
        if let Some(existing) = src.get(range.clone()) {
            edits.push(Edit {
                range,
                text: merge_derive(existing, attr, "fieldwork::Fieldwork"),
            });
        }
    } else {
        insertions.entry(start).or_default().push(indent_attribute(
            src,
            start,
            "#[derive(fieldwork::Fieldwork)]\n",
        ));
    }
    let has_get = converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::Get);
    let has_mut = converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::GetMut);
    let has_with = converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::With);
    let has_set = converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::Set);
    let mut methods = Vec::new();
    if has_get || has_mut {
        methods.push("get");
    }
    if matches!(mode, FieldworkMode::OptIn) && has_mut {
        methods.push("get_mut");
    }
    if has_set {
        methods.push("set");
    }
    if has_with {
        methods.push("with");
    }
    let methods = methods.join(", ");
    let attribute = match mode {
        FieldworkMode::Concise { default_visibility } if default_visibility == "pub" => {
            format!("#[fieldwork({methods})]\n")
        }
        FieldworkMode::Concise { default_visibility } => {
            format!("#[fieldwork({methods}, vis = \"{default_visibility}\")]\n")
        }
        FieldworkMode::OptIn => format!("#[fieldwork(opt_in, {methods})]\n"),
    };
    insertions
        .entry(start)
        .or_default()
        .push(indent_attribute(src, start, &attribute));
}

fn fieldwork_mode(strukt: &ItemStruct, converted: &[Converted<'_>]) -> FieldworkMode {
    if converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::Set)
    {
        return FieldworkMode::OptIn;
    }
    let has_get = converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::Get);
    let has_with = converted
        .iter()
        .any(|conversion| conversion.raw.kind == AccessorKind::With);
    let full_get = !has_get || has_full_coverage(strukt, converted, AccessorKind::Get);
    let full_with = !has_with || has_full_coverage(strukt, converted, AccessorKind::With);
    if (!has_get && !has_with) || !full_get || !full_with {
        return FieldworkMode::OptIn;
    }
    let mut visibilities = converted
        .iter()
        .filter(|conversion| matches!(conversion.raw.kind, AccessorKind::Get | AccessorKind::With))
        .map(|conversion| visibility_text(&conversion.raw.method.vis));
    let first = visibilities.next().unwrap_or_else(|| "pub".to_owned());
    let default_visibility = if visibilities.all(|visibility| visibility == first) {
        first
    } else {
        "pub".to_owned()
    };
    FieldworkMode::Concise { default_visibility }
}

fn has_full_coverage(strukt: &ItemStruct, converted: &[Converted<'_>], kind: AccessorKind) -> bool {
    let fields: BTreeSet<_> = converted
        .iter()
        .filter(|conversion| conversion.raw.kind == kind)
        .map(|conversion| conversion.raw.field.as_str())
        .collect();
    match &strukt.fields {
        Fields::Named(named) => {
            !named.named.is_empty()
                && named.named.iter().all(|field| {
                    field
                        .ident
                        .as_ref()
                        .is_some_and(|ident| fields.contains(ident.to_string().as_str()))
                })
        }
        Fields::Unnamed(unnamed) => {
            !unnamed.unnamed.is_empty()
                && unnamed
                    .unnamed
                    .iter()
                    .enumerate()
                    .all(|(index, _)| fields.contains(index.to_string().as_str()))
        }
        Fields::Unit => false,
    }
}

fn fieldwork_configured(strukt: &ItemStruct) -> bool {
    let configured = |meta: &Meta| {
        if let Meta::List(list) = meta
            && attr_path_is(&list.path, "derive")
        {
            return list
                .parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)
                .is_ok_and(|paths| {
                    paths
                        .iter()
                        .filter_map(|path| path.segments.last())
                        .any(|segment| segment.ident.unraw() == "Fieldwork")
                });
        }
        attr_path_is(meta.path(), "field") || attr_path_is(meta.path(), "fieldwork")
    };
    strukt
        .attrs
        .iter()
        .chain(strukt.fields.iter().flat_map(|field| &field.attrs))
        .any(|attr| meta_matches(&attr.meta, &configured))
}

fn struct_declaration_start(src: &str, strukt: &ItemStruct) -> usize {
    let byte = match &strukt.vis {
        Visibility::Inherited => strukt.struct_token.span.byte_range().start,
        visibility => visibility.span().byte_range().start,
    };
    let start = line_start(src, byte);
    if src[start..byte].trim().is_empty() {
        start
    } else {
        byte
    }
}

fn add_field_attributes(
    src: &str,
    field: &syn::Field,
    methods: &FieldMethods<'_>,
    mode: &FieldworkMode,
    insertions: &mut BTreeMap<usize, Vec<String>>,
) {
    let opt_in = matches!(mode, FieldworkMode::OptIn);
    let accessors = [methods.get, methods.get_mut, methods.with, methods.set];
    let visibility = match mode {
        FieldworkMode::Concise { default_visibility } => default_visibility.clone(),
        FieldworkMode::OptIn => {
            let mut visibilities = accessors
                .into_iter()
                .flatten()
                .map(|value| visibility_text(&value.raw.method.vis));
            visibilities
                .next()
                .filter(|first| visibilities.all(|other| other == *first))
                .unwrap_or_else(|| "pub".to_owned())
        }
    };
    let shared = if opt_in {
        shared_getter_adjustment(methods)
    } else {
        Adjustment::Default
    };
    let field_name = field
        .ident
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let mut parts: Vec<_> = accessors
        .into_iter()
        .flatten()
        .filter_map(|conversion| {
            let required = opt_in || conversion.raw.kind == AccessorKind::GetMut;
            method_config(conversion, &field_name, &visibility, shared, required)
        })
        .collect();
    if opt_in && visibility != "pub" {
        parts.push(format!("vis = \"{visibility}\""));
    }
    if let Some(option) = shared.option() {
        parts.push(option.to_owned());
    }
    if parts.is_empty() {
        return;
    }
    let start = field_declaration_start(src, field);
    let indent = leading_indent(&src[start..]);
    insertions
        .entry(start)
        .or_default()
        .push(format!("{indent}#[field({})]\n", parts.join(", ")));
}

fn shared_getter_adjustment(methods: &FieldMethods<'_>) -> Adjustment {
    match (
        methods.get.map(|get| get.plan),
        methods.get_mut.map(|get| get.plan),
    ) {
        (Some(copy @ (Adjustment::CopyTrue | Adjustment::CopyFalse)), _) => copy,
        (Some(Adjustment::DerefFalse), None | Some(Adjustment::DerefFalse))
        | (None, Some(Adjustment::DerefFalse)) => Adjustment::DerefFalse,
        _ => Adjustment::Default,
    }
}

fn method_config(
    conversion: &Converted<'_>,
    field: &str,
    default_visibility: &str,
    shared: Adjustment,
    required: bool,
) -> Option<String> {
    let kind = conversion.raw.kind;
    let method = match kind {
        AccessorKind::Get => "get",
        AccessorKind::GetMut => "get_mut",
        AccessorKind::Set => "set",
        AccessorKind::With => "with",
    };
    let default_name = match kind {
        AccessorKind::Get => field.to_owned(),
        AccessorKind::GetMut => format!("{field}_mut"),
        AccessorKind::Set => format!("set_{field}"),
        AccessorKind::With => format!("with_{field}"),
    };
    let actual_name = conversion.raw.method.sig.ident.to_string();
    let visibility = visibility_text(&conversion.raw.method.vis);
    let mut options = Vec::new();
    if actual_name != default_name {
        options.push(format!("name = {actual_name}"));
    }
    if visibility != default_visibility {
        options.push(format!("vis = \"{visibility}\""));
    }
    if conversion.plan != shared
        && let Some(option) = conversion.plan.option()
    {
        options.push(option.to_owned());
    }
    if conversion.raw.method.sig.constness.is_some() {
        options.push("const_fn".to_owned());
    }
    if options.is_empty() {
        return required.then(|| method.to_owned());
    }
    if options.len() == 1 && actual_name != default_name {
        Some(format!("{method} = {actual_name}"))
    } else {
        Some(format!("{method}({})", options.join(", ")))
    }
}

fn visibility_text(visibility: &Visibility) -> String {
    match visibility {
        Visibility::Inherited => String::new(),
        _ => visibility
            .to_token_stream()
            .to_string()
            .replace("pub (", "pub(")
            .replace(" :: ", "::")
            .replace(" ::", "::")
            .replace(":: ", "::"),
    }
}

fn leading_indent(src: &str) -> String {
    src.chars()
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect()
}

fn collect_impls<'a>(converted: &'a [Converted<'a>]) -> BTreeMap<usize, &'a ItemImpl> {
    converted
        .iter()
        .map(|conversion| {
            (
                conversion.raw.impl_block.span().byte_range().start,
                conversion.raw.impl_block,
            )
        })
        .collect()
}

fn conditional_field_target(strukt: &ItemStruct, name: &str) -> bool {
    let conditional = |field: &syn::Field| field.attrs.iter().any(conditional_attr);
    if let Fields::Unnamed(fields) = &strukt.fields {
        return name.parse::<usize>().is_ok_and(|index| {
            fields
                .unnamed
                .iter()
                .take(index.saturating_add(1))
                .any(conditional)
        });
    }
    struct_field(strukt, name).is_some_and(conditional)
}

fn struct_field<'a>(strukt: &'a ItemStruct, name: &str) -> Option<&'a syn::Field> {
    match &strukt.fields {
        Fields::Named(fields) => fields
            .named
            .iter()
            .find(|field| field.ident.as_ref().is_some_and(|ident| ident == name)),
        Fields::Unnamed(fields) => name
            .parse::<usize>()
            .ok()
            .and_then(|index| fields.unnamed.iter().nth(index)),
        Fields::Unit => None,
    }
}

fn is_copy_type(ty: &Type) -> bool {
    match ty {
        Type::Path(path) => path.path.segments.last().is_some_and(|segment| {
            matches!(
                segment.ident.to_string().as_str(),
                "bool"
                    | "char"
                    | "f32"
                    | "f64"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
            )
        }),
        Type::Reference(reference) => reference.mutability.is_none(),
        _ => false,
    }
}

fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        GenericArgument::Type(ty) => Some(ty),
        _ => None,
    })
}

fn get_return_type(field_ty: &Type, copy: bool, deref: bool, path_in_scope: bool) -> Type {
    if copy && (is_copy_type(field_ty) || option_inner(field_ty).is_some_and(is_copy_type)) {
        return field_ty.clone();
    }
    if let Some(inner) = option_inner(field_ty) {
        if matches!(inner, Type::Reference(_)) {
            return parse_quote!(&#field_ty);
        }
        let target = if deref {
            auto_deref_target(inner, AccessorKind::Get, path_in_scope)
                .unwrap_or_else(|| inner.clone())
        } else {
            inner.clone()
        };
        return parse_quote!(Option<&#target>);
    }
    let target = if deref {
        auto_deref_target(field_ty, AccessorKind::Get, path_in_scope)
            .unwrap_or_else(|| field_ty.clone())
    } else {
        field_ty.clone()
    };
    parse_quote!(&#target)
}

fn get_mut_return_type(field_ty: &Type, deref: bool, path_in_scope: bool) -> Option<Type> {
    if let Some(inner) = option_inner(field_ty) {
        if matches!(inner, Type::Reference(_)) {
            return None;
        }
        let target = if deref {
            auto_deref_target(inner, AccessorKind::GetMut, path_in_scope)
                .unwrap_or_else(|| inner.clone())
        } else {
            inner.clone()
        };
        return Some(parse_quote!(Option<&mut #target>));
    }
    let target = if deref {
        auto_deref_target(field_ty, AccessorKind::GetMut, path_in_scope)
            .unwrap_or_else(|| field_ty.clone())
    } else {
        field_ty.clone()
    };
    Some(parse_quote!(&mut #target))
}

fn auto_deref_target(ty: &Type, kind: AccessorKind, path_in_scope: bool) -> Option<Type> {
    let mut current = ty.clone();
    let mut changed = false;
    for _ in 0..8 {
        let Some(next) = deref_once(&current, kind, path_in_scope) else {
            break;
        };
        current = next;
        changed = true;
    }
    changed.then_some(current)
}

fn deref_once(ty: &Type, kind: AccessorKind, path_in_scope: bool) -> Option<Type> {
    match ty {
        Type::Reference(reference) if reference.mutability.is_some() => {
            return Some(reference.elem.as_ref().clone());
        }
        Type::Array(array) => {
            let elem = &array.elem;
            return Some(parse_quote!([#elem]));
        }
        Type::Path(_) => {}
        _ => return None,
    }
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    match segment.ident.to_string().as_str() {
        "String" => Some(parse_quote!(str)),
        "PathBuf" if path_in_scope => Some(parse_quote!(Path)),
        "PathBuf" => Some(parse_quote!(std::path::Path)),
        "OsString" => Some(parse_quote!(OsStr)),
        "Vec" => first_type_argument(segment).map(|inner| parse_quote!([#inner])),
        "Box" => first_type_argument(segment).cloned(),
        "Arc" | "Rc" if kind == AccessorKind::Get => first_type_argument(segment).cloned(),
        "Cow" if kind == AccessorKind::Get => segment.arguments_type_at(0).cloned(),
        _ => None,
    }
}

trait PathArgumentsExt {
    fn arguments_type_at(&self, index: usize) -> Option<&Type>;
}

impl PathArgumentsExt for syn::PathSegment {
    fn arguments_type_at(&self, index: usize) -> Option<&Type> {
        let PathArguments::AngleBracketed(arguments) = &self.arguments else {
            return None;
        };
        arguments
            .args
            .iter()
            .filter_map(|argument| match argument {
                GenericArgument::Type(ty) => Some(ty),
                _ => None,
            })
            .nth(index)
    }
}

fn first_type_argument(segment: &syn::PathSegment) -> Option<&Type> {
    segment.arguments_type_at(0)
}

fn is_reference_to(return_ty: &Type, target: &Type, mutable: bool) -> bool {
    let Type::Reference(reference) = return_ty else {
        return false;
    };
    reference.mutability.is_some() == mutable && reference.elem.as_ref() == target
}

#[cfg(test)]
fn fix_source(
    source: &str,
    redundant: &BTreeSet<String>,
) -> Result<(String, FixOutcome, Vec<Finding>)> {
    let config = DerivableGetterConfig::default();
    fix_source_with_remaps(source, redundant, &config.qualified_deref_remaps)
}

#[cfg(test)]
fn fix_source_with_remaps(
    source: &str,
    redundant: &BTreeSet<String>,
    qualified_deref_remaps: &[QualifiedDerefRemap],
) -> Result<(String, FixOutcome, Vec<Finding>)> {
    let file = syn::parse_file(source)?;
    let config = DerivableGetterConfig::default();
    let analysis = analyze(
        source,
        &file,
        "test.rs",
        redundant,
        &config.blocking_impl_attrs,
        qualified_deref_remaps,
    );
    let mut outcome = FixOutcome::default();
    for finding in &analysis.findings {
        if let Some(reason) = &finding.skip {
            outcome.skipped.push(reason.clone());
        } else {
            outcome.changes.push(finding.method.clone());
        }
    }
    let mut rewriter = SourceRewriter::new(source);
    for edit in analysis.edits {
        rewriter.replace(edit.range, edit.text);
    }
    let changed = !rewriter.is_empty();
    let rewritten = rewriter.finish()?;
    outcome.writes = usize::from(changed);
    Ok((rewritten, outcome, analysis.findings))
}

#[cfg(test)]
mod tests {
    use kithara_devtools_ratchet::violation::Severity;

    use super::*;

    fn fix(source: &str) -> Result<(String, FixOutcome, Vec<Finding>)> {
        fix_source(source, &BTreeSet::new())
    }

    fn fix_with_remaps(
        source: &str,
        qualified_deref_remaps: &[QualifiedDerefRemap],
    ) -> Result<(String, FixOutcome, Vec<Finding>)> {
        fix_source_with_remaps(source, &BTreeSet::new(), qualified_deref_remaps)
    }

    fn count(source: &str) -> usize {
        let file = syn::parse_file(source).expect("valid Rust source");
        let config = DerivableGetterConfig::default();
        analyze(
            source,
            &file,
            "test.rs",
            &BTreeSet::new(),
            &config.blocking_impl_attrs,
            &config.qualified_deref_remaps,
        )
        .findings
        .iter()
        .filter(|finding| finding.lint)
        .count()
    }

    fn emitted_severity(severity: Severity) -> Severity {
        emit(severity, String::new(), String::new()).severity
    }

    #[test]
    fn severity_is_warn_by_default_and_deny_when_configured() -> Result<()> {
        let default = DerivableGetterConfig::default();
        let omitted: DerivableGetterConfig = toml::from_str("")?;
        let denied: DerivableGetterConfig = toml::from_str(r#"severity = "deny""#)?;

        assert_eq!(emitted_severity(default.severity), Severity::Warn);
        assert_eq!(emitted_severity(omitted.severity), Severity::Warn);
        assert_eq!(emitted_severity(denied.severity), Severity::Deny);
        Ok(())
    }

    #[test]
    fn const_copy_getter_converts_and_const_owned_setter_is_skipped() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\nimpl S {\n    pub const fn value(&self) -> u8 { self.value }\n    pub const fn with_value(mut self, value: u8) -> Self { self.value = value; self }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert_eq!(findings.len(), 2);
        assert_eq!(outcome.changes, ["value"]);
        assert_eq!(outcome.skipped, ["const accessor is outside this autofix"]);
        assert!(fixed.contains("#[field(get(const_fn))]"), "{fixed}");
        assert!(!fixed.contains("pub const fn value"), "{fixed}");
        assert!(fixed.contains("pub const fn with_value"), "{fixed}");
        Ok(())
    }

    #[test]
    fn const_setters_are_diagnostic_skips_without_lint() -> Result<()> {
        for method in [
            "pub const fn set_value(&mut self, value: u8) { self.value = value; }",
            "pub const fn set_value(&mut self, value: u8) -> &mut Self { self.value = value; self }",
            "pub const fn with_value(mut self, value: u8) -> Self { self.value = value; self }",
        ] {
            let source = format!("struct S {{\n    value: u8,\n}}\nimpl S {{\n    {method}\n}}\n");
            let (fixed, outcome, findings) = fix(&source)?;

            assert_eq!(fixed, source);
            assert_eq!(outcome.writes, 0);
            assert!(outcome.changes.is_empty());
            assert_eq!(outcome.skipped, ["const accessor is outside this autofix"]);
            assert_eq!(findings.len(), 1);
            assert!(!findings[0].lint);
            assert_eq!(count(&source), 0);
        }
        Ok(())
    }

    #[test]
    fn cfg_mismatched_setter_is_a_diagnostic_skip_without_lint() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\n#[cfg(feature = \"enabled\")]\nimpl S {\n    pub fn set_value(&mut self, value: u8) { self.value = value; }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert!(outcome.changes.is_empty());
        assert_eq!(outcome.skipped, ["#[cfg] on impl differs from struct"]);
        assert_eq!(findings.len(), 1);
        assert!(!findings[0].lint);
        assert_eq!(count(source), 0);
        Ok(())
    }

    #[test]
    fn conditional_struct_declarations_keep_the_shared_setter() -> Result<()> {
        for alternate in ["S", "r#S"] {
            let source = format!(
                "#[cfg_attr(test, cfg(any()))]\nstruct S {{\n    value: u8,\n}}\n#[cfg(test)]\nstruct {alternate} {{\n    value: u8,\n}}\nimpl S {{\n    pub fn set_value(&mut self, v: u8) -> () {{ self.value = v; }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(outcome.writes, 0);
            assert_eq!(count(&source), 0);
            assert_eq!(
                outcome.skipped,
                ["multiple struct declarations in the same scope"]
            );
        }
        Ok(())
    }

    #[test]
    fn conditional_struct_and_unconditional_impl_keep_manual_setters() -> Result<()> {
        for gate in ["#[r#cfg(test)]", "#[cfg_attr(test, cfg(any()))]"] {
            let source = format!(
                "{gate}\nstruct S {{\n    value: u8,\n}}\nimpl S {{\n    pub fn set_value(&mut self, v: u8) -> () {{ self.value = v; }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(outcome.skipped, ["#[cfg] on impl differs from struct"]);
        }
        Ok(())
    }

    #[test]
    fn cfg_matched_setter_converts_with_its_gate() -> Result<()> {
        let source = "#[cfg(feature = \"enabled\")]\nstruct S {\n    value: u8,\n}\n#[cfg(feature = \"enabled\")]\nimpl S {\n    pub fn set_value(&mut self, value: u8) { self.value = value; }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert_eq!(outcome.changes, ["set_value"]);
        assert!(outcome.skipped.is_empty());
        assert_eq!(findings.len(), 1);
        assert!(findings[0].lint);
        assert!(fixed.contains("#[cfg(feature = \"enabled\")]"));
        assert!(fixed.contains("#[field(set(chain = false))]"));
        assert!(!fixed.contains("pub fn set_value"));
        Ok(())
    }

    #[test]
    fn getter_and_mutating_setter_convert_together() -> Result<()> {
        let source = "struct S {\n    foo: u32,\n}\nimpl S {\n    pub fn foo(&self) -> u32 { self.foo }\n    pub fn set_foo(&mut self, v: u32) -> &mut Self { self.foo = v; self }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(findings.len(), 2);
        assert!(fixed.contains("#[fieldwork(opt_in, get, set)]"), "{fixed}");
        assert!(fixed.contains("#[field(get, set)]"), "{fixed}");
        assert!(!fixed.contains("pub fn foo"), "{fixed}");
        assert!(!fixed.contains("pub fn set_foo"), "{fixed}");
        Ok(())
    }

    #[test]
    fn chained_setter_converts_to_field_set() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\nimpl S {\n    pub fn set_value(&mut self, value: u8) -> &mut Self { self.value = value; self }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].skip.is_none());
        assert!(fixed.contains("#[field(set)]"), "{fixed}");
        assert!(!fixed.contains("pub fn set_value"), "{fixed}");
        Ok(())
    }

    #[test]
    fn unit_setter_converts_to_field_set_without_chain() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\nimpl S {\n    pub fn set_value(&mut self, value: u8) { self.value = value; }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert!(outcome.skipped.is_empty(), "{:?}", outcome.skipped);
        assert_eq!(findings.len(), 1);
        assert!(fixed.contains("#[field(set(chain = false))]"), "{fixed}");
        Ok(())
    }

    #[test]
    fn setter_with_converted_parameter_type_is_skipped() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\nimpl S {\n    pub fn set_value(&mut self, value: u16) -> &mut Self { self.value = value; self }\n}\n";
        let (_, outcome, _) = fix(source)?;

        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the exact setter parameter"]
        );
        Ok(())
    }

    #[test]
    fn setter_with_unexpected_return_type_is_not_detected() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\nimpl S {\n    pub fn set_value(&mut self, value: u8) -> u8 { self.value = value; self.value }\n}\n";
        let (_, outcome, findings) = fix(source)?;

        assert!(outcome.changes.is_empty());
        assert!(findings.is_empty());
        Ok(())
    }

    #[test]
    fn setters_and_builders_with_parameter_attributes_stay_manual() -> Result<()> {
        for (field_ty, method) in [
            (
                "fn()",
                "pub fn set_value(&mut self, #[cfg(any())] value: fn()) { self.value = value; }",
            ),
            (
                "fn()",
                "pub fn set_value(&mut self, #[cfg(any())] value: fn()) -> &mut Self { self.value = value; self }",
            ),
            (
                "fn()",
                "pub fn with_value(mut self, #[cfg(any())] value: fn()) -> Self { self.value = value; self }",
            ),
            (
                "Option<fn()>",
                "pub fn with_value(mut self, #[cfg(any())] value: fn()) -> Self { self.value = Some(value); self }",
            ),
        ] {
            let source = format!("struct S {{ value: {field_ty} }}\nimpl S {{ {method} }}\n");
            let (fixed, outcome, findings) = fix(&source)?;

            assert_eq!(fixed, source, "{method}");
            assert!(outcome.changes.is_empty(), "{method}");
            assert!(outcome.skipped.is_empty(), "{method}");
            assert!(findings.is_empty(), "{method}");
        }
        Ok(())
    }

    #[test]
    fn accessors_with_receiver_attributes_stay_manual() -> Result<()> {
        for (field_ty, method) in [
            (
                "u8",
                "pub fn value(#[cfg(any())] &self) -> u8 { self.value }",
            ),
            (
                "u8",
                "pub fn value(#[cfg(any())] &self) -> &u8 { &self.value }",
            ),
            (
                "u8",
                "pub fn value_mut(#[cfg(any())] &mut self) -> &mut u8 { &mut self.value }",
            ),
            (
                "u8",
                "pub fn set_value(#[cfg(any())] &mut self, value: u8) { self.value = value; }",
            ),
            (
                "u8",
                "pub fn set_value(#[cfg(any())] &mut self, value: u8) -> &mut Self { self.value = value; self }",
            ),
            (
                "u8",
                "pub fn with_value(#[cfg(any())] mut self, value: u8) -> Self { self.value = value; self }",
            ),
            (
                "Option<u8>",
                "pub fn with_value(#[cfg(any())] mut self, value: u8) -> Self { self.value = Some(value); self }",
            ),
        ] {
            let source = format!("struct S {{ value: {field_ty} }}\nimpl S {{ {method} }}\n");
            let (fixed, outcome, findings) = fix(&source)?;

            assert_eq!(fixed, source, "{method}");
            assert!(outcome.changes.is_empty(), "{method}");
            assert!(outcome.skipped.is_empty(), "{method}");
            assert!(findings.is_empty(), "{method}");
        }
        Ok(())
    }

    #[test]
    fn borrowed_getters_with_reference_attributes_stay_manual() -> Result<()> {
        for qualifier in ["", "const "] {
            for (method_name, mutability) in [("value", ""), ("value_mut", "mut ")] {
                let source = format!(
                    "struct S {{ value: u8 }}\nimpl S {{ pub {qualifier}fn {method_name}(&{mutability}self) -> &{mutability}u8 {{ #[cfg(any())] &{mutability}self.value }} }}\n"
                );
                let (fixed, outcome, findings) = fix(&source)?;

                assert_eq!(fixed, source, "{qualifier}{method_name}");
                assert!(outcome.changes.is_empty(), "{qualifier}{method_name}");
                assert!(outcome.skipped.is_empty(), "{qualifier}{method_name}");
                assert!(findings.is_empty(), "{qualifier}{method_name}");
            }
        }
        Ok(())
    }

    #[test]
    fn setters_with_assignment_attributes_stay_manual() -> Result<()> {
        for method in [
            "pub fn set_value(&mut self, value: u8) { #[cfg(any())] self.value = value; }",
            "pub fn set_value(&mut self, value: u8) -> &mut Self { #[cfg(any())] self.value = value; self }",
            "pub fn with_value(mut self, value: u8) -> Self { #[cfg(any())] self.value = value; self }",
            "pub fn with_value(mut self, value: u8) -> Self { #[cfg(any())] self.value = Some(value); self }",
        ] {
            let ty = if method.contains("Some(") {
                "Option<u8>"
            } else {
                "u8"
            };
            let source = format!("struct S {{\n    value: {ty},\n}}\nimpl S {{ {method} }}\n");
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(count(&source), 0);
            assert_eq!(
                outcome.skipped,
                ["fieldwork cannot reproduce assignment attributes"]
            );
        }
        Ok(())
    }

    #[test]
    fn setters_with_attributed_operands_stay_manual() -> Result<()> {
        for method in [
            "pub fn set_value(&mut self, value: u8) { self.value = #[cfg(any())] value; }",
            "pub fn set_value(&mut self, value: u8) -> &mut Self { self.value = value; #[cfg(any())] self }",
            "pub fn with_value(mut self, value: u8) -> Self { self.value = Some(#[cfg(any())] value); self }",
            "pub fn with_value(mut self, value: u8) -> Self { self.value = #[cfg(any())] Some(value); self }",
        ] {
            let field_ty = if method.contains("Some(") {
                "Option<u8>"
            } else {
                "u8"
            };
            let source = format!("struct S {{ value: {field_ty} }}\nimpl S {{ {method} }}\n");
            let (fixed, outcome, findings) = fix(&source)?;

            assert_eq!(fixed, source, "{method}");
            assert!(outcome.changes.is_empty(), "{method}");
            assert!(outcome.skipped.is_empty(), "{method}");
            assert!(findings.is_empty(), "{method}");
        }
        Ok(())
    }

    #[test]
    fn option_builder_and_setter_keep_distinct_parameter_types() -> Result<()> {
        let source = "struct S {\n    value: Option<u8>,\n}\nimpl S {\n    pub fn with_value(mut self, value: u8) -> Self { self.value = Some(value); self }\n    pub fn set_value(&mut self, value: Option<u8>) -> &mut Self { self.value = value; self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["with_value", "set_value"]);
        assert!(outcome.skipped.is_empty());
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(opt_in, set, with)]\nstruct S {\n    #[field(with(option_set_some), set)]\n    value: Option<u8>,\n}\n"
        );
        let (again, second, _) = fix(&fixed)?;
        assert_eq!(again, fixed);
        assert_eq!(second.writes, 0);
        Ok(())
    }

    #[test]
    fn option_builder_wraps_values_and_setter_accepts_none() {
        #[derive(fieldwork::Fieldwork)]
        #[fieldwork(opt_in, set, with)]
        struct Item {
            #[field(with(option_set_some), set)]
            value: Option<u8>,
        }

        let mut item = Item { value: None }.with_value(1);
        assert_eq!(item.value, Some(1));
        assert_eq!(item.set_value(None).value, None);
    }

    #[test]
    fn concise_option_builder_keeps_its_method_setting() -> Result<()> {
        let source = "struct S {\n    value: Option<u8>,\n}\nimpl S {\n    pub fn with_value(mut self, v: u8) -> Self { self.value = Some(v); self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["with_value"]);
        assert!(fixed.contains("#[fieldwork(with)]"));
        assert!(fixed.contains("#[field(with(option_set_some))]"));
        Ok(())
    }

    #[test]
    fn explicit_unit_setter_reuses_the_trailing_derive_comma() -> Result<()> {
        let source = "#[derive(Debug,)]\nstruct S {\n    value: u8,\n}\nimpl S {\n    pub fn set_value(&mut self, v: u8) -> () { self.value = v; }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["set_value"]);
        assert_eq!(
            fixed,
            "#[derive(Debug, fieldwork::Fieldwork)]\n#[fieldwork(opt_in, set)]\nstruct S {\n    #[field(set(chain = false))]\n    value: u8,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn inline_derive_and_struct_have_disjoint_edits() -> Result<()> {
        let source = "#[derive(Debug,)] struct S {\n    value: u8,\n}\nimpl S {\n    pub fn set_value(&mut self, v: u8) -> () { self.value = v; }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["set_value"]);
        assert!(fixed.starts_with(
            "#[derive(Debug, fieldwork::Fieldwork)] #[fieldwork(opt_in, set)]\nstruct S"
        ));
        assert!(!fixed.contains("fn set_value"));
        syn::parse_file(&fixed)?;
        Ok(())
    }

    #[test]
    fn existing_fieldwork_settings_keep_manual_setters() -> Result<()> {
        for (outer, field) in [
            ("#[derive(fieldwork::Fieldwork)]", "#[fieldwork(get)]"),
            ("#[derive(fieldwork::r#Fieldwork)]", ""),
            ("#[cfg_attr(test, derive(Debug, r#Fieldwork))]", ""),
            ("#[derive(Fieldwork)]", "#[field(get)]"),
            ("#[derive(Fieldwork)]", ""),
            ("", "#[cfg_attr(test, fieldwork(get))]"),
            ("", "#[field(get)]"),
        ] {
            let source = format!(
                "{outer}\nstruct S {{\n    {field}\n    value: u8,\n}}\nimpl S {{\n    pub fn set_value(&mut self, v: u8) -> () {{ self.value = v; }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(outcome.writes, 0);
            assert_eq!(count(&source), 0);
            assert_eq!(
                outcome.skipped,
                ["struct already has fieldwork configuration"]
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_unit_setter_keeps_comments_after_the_impl() -> Result<()> {
        for suffix in [" // setters\n", " /* setters */\n", "\n// setters\n"] {
            let source = format!(
                "struct S {{\n    value: u8,\n}}\nimpl S {{\n    fn set_value(&mut self, v: u8) -> () {{ self.value = v; }}\n}}{suffix}"
            );
            let (fixed, outcome, _) = fix(&source)?;

            assert_eq!(outcome.changes, ["set_value"]);
            assert!(outcome.skipped.is_empty());
            assert!(!fixed.contains("impl S"));
            assert!(fixed.contains(suffix.trim()));
            syn::parse_file(&fixed)?;
        }
        Ok(())
    }

    #[test]
    fn explicit_unit_setter_and_renamed_option_builder_convert_together() -> Result<()> {
        let source = "struct S {\n    value: Option<u8>,\n}\nimpl S {\n    #[inline]\n    pub fn set_value(&mut self, v: Option<u8>) -> () { self.value = v; }\n    pub fn with_number(mut self, v: u8) -> Self { self.value = Some(v); self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["set_value", "with_number"]);
        assert!(outcome.skipped.is_empty());
        assert!(
            fixed.contains(
                "#[field(with(name = with_number, option_set_some), set(chain = false))]"
            )
        );
        Ok(())
    }

    #[test]
    fn pathbuf_getter_stays_manual_when_path_is_imported() -> Result<()> {
        let source = "use std::path::Path;\nuse std::path::PathBuf;\n\nstruct S {\n    p: PathBuf,\n}\nimpl S {\n    pub fn p(&self) -> &Path { &self.p }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(fixed, source);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["fieldwork fully qualifies the imported Path deref target"]
        );
        Ok(())
    }

    #[test]
    fn pathbuf_getter_converts_when_path_is_not_imported() -> Result<()> {
        let source = "use std::path::PathBuf;\n\nstruct S {\n    p: PathBuf,\n}\nimpl S {\n    pub fn p(&self) -> &std::path::Path { &self.p }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["p"]);
        assert!(outcome.skipped.is_empty());
        assert!(fixed.contains("#[fieldwork(get)]"));
        assert!(!fixed.contains("fn p"));
        Ok(())
    }

    #[test]
    fn disk_asset_store_pathbuf_getter_stays_manual() -> Result<()> {
        let source = "use std::path::{Path, PathBuf};\n\nstruct DiskAssetStore {\n    root_dir: PathBuf,\n}\nimpl DiskAssetStore {\n    pub fn root_dir(&self) -> &Path { &self.root_dir }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(fixed, source);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["fieldwork fully qualifies the imported Path deref target"]
        );
        Ok(())
    }

    #[test]
    fn pathbuf_getter_stays_manual_with_std_path_glob() -> Result<()> {
        let source = "use std::path::*;\n\nstruct S {\n    p: PathBuf,\n}\nimpl S {\n    pub fn p(&self) -> &Path { &self.p }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(fixed, source);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["fieldwork fully qualifies the imported Path deref target"]
        );
        Ok(())
    }

    #[test]
    fn pathbuf_get_mut_stays_manual_when_path_is_imported() -> Result<()> {
        let source = "use std::path::{Path, PathBuf};\n\nstruct S {\n    p: PathBuf,\n}\nimpl S {\n    pub fn p_mut(&mut self) -> &mut Path { &mut self.p }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(fixed, source);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["fieldwork fully qualifies the imported Path deref target"]
        );
        Ok(())
    }

    #[test]
    fn custom_qualified_deref_remap_replaces_the_default_guard() -> Result<()> {
        let source = "use custom::MyRef;\nuse std::path::Path;\n\nstruct S {\n    custom: custom::MyBuf,\n    path: std::path::PathBuf,\n}\nimpl S {\n    pub fn custom(&self) -> &custom::MyBuf { &self.custom }\n    pub fn path(&self) -> &std::path::Path { &self.path }\n}\n";
        let remaps = [QualifiedDerefRemap {
            field_type: "MyBuf".into(),
            scoped_name: "MyRef".into(),
        }];
        let (fixed, outcome, _) = fix_with_remaps(source, &remaps)?;

        assert_eq!(outcome.changes, ["path"]);
        assert_eq!(
            outcome.skipped,
            ["fieldwork fully qualifies the imported MyRef deref target"]
        );
        assert!(fixed.contains("fn custom"));
        assert!(!fixed.contains("fn path"));
        Ok(())
    }

    #[test]
    fn empty_qualified_deref_remaps_disable_the_guard() -> Result<()> {
        let source = "use std::path::Path;\n\nstruct S {\n    path: std::path::PathBuf,\n}\nimpl S {\n    pub fn path(&self) -> &std::path::Path { &self.path }\n}\n";
        let (fixed, outcome, _) = fix_with_remaps(source, &[])?;

        assert_eq!(outcome.changes, ["path"]);
        assert!(outcome.skipped.is_empty());
        assert!(!fixed.contains("fn path"));
        Ok(())
    }

    #[test]
    fn type_generic_pathbuf_getter_converts_when_path_is_not_imported() -> Result<()> {
        let source = "use std::path::PathBuf;\n\nstruct Foo<D: Trait> {\n    path: PathBuf,\n    driver: D,\n}\nimpl<D: Trait> Foo<D> {\n    pub fn path(&self) -> &std::path::Path { &self.path }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["path"]);
        assert!(outcome.skipped.is_empty());
        assert!(fixed.contains("#[derive(fieldwork::Fieldwork)]"));
        assert!(!fixed.contains("fn path"));
        Ok(())
    }

    #[test]
    fn const_generic_scalar_getter_converts() -> Result<()> {
        let source = "struct Foo<const N: usize> {\n    count: u64,\n    values: [u8; N],\n}\nimpl<const N: usize> Foo<N> {\n    pub fn count(&self) -> u64 { self.count }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["count"]);
        assert!(outcome.skipped.is_empty());
        assert!(fixed.contains("#[derive(fieldwork::Fieldwork)]"));
        assert!(!fixed.contains("fn count"));
        Ok(())
    }

    #[test]
    fn const_copy_getter_converts_with_const_fn() -> Result<()> {
        let source = "struct Foo {\n    count: u64,\n}\nimpl Foo {\n    pub const fn count(&self) -> u64 { self.count }\n}\n";

        assert_eq!(count(source), 1);
        let (fixed, outcome, findings) = fix(source)?;

        assert_eq!(findings.len(), 1);
        assert_eq!(outcome.changes, ["count"]);
        assert!(outcome.skipped.is_empty());
        assert!(fixed.contains("#[field(get(const_fn))]"), "{fixed}");
        assert!(!fixed.contains("pub const fn count"), "{fixed}");
        syn::parse_file(&fixed)?;
        Ok(())
    }

    #[test]
    fn const_borrow_getter_converts_when_return_matches_the_field() -> Result<()> {
        let source = "struct Foo {\n    name: String,\n}\nimpl Foo {\n    pub const fn name(&self) -> &String { &self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["name"]);
        assert!(
            fixed.contains("#[field(get(deref = false, const_fn))]"),
            "{fixed}"
        );
        assert!(!fixed.contains("pub const fn name"), "{fixed}");
        Ok(())
    }

    #[test]
    fn const_deref_getter_is_skipped() -> Result<()> {
        let source = "struct Foo {\n    name: String,\n}\nimpl Foo {\n    pub const fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert_eq!(fixed, source);
        assert_eq!(findings.len(), 1);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce a const accessor for this return type"]
        );
        Ok(())
    }

    #[test]
    fn const_mutable_borrow_getter_converts_with_const_fn() -> Result<()> {
        let source = "struct Foo {\n    count: u64,\n}\nimpl Foo {\n    pub const fn count_mut(&mut self) -> &mut u64 { &mut self.count }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["count_mut"]);
        assert!(fixed.contains("const_fn"), "{fixed}");
        assert!(!fixed.contains("pub const fn count_mut"), "{fixed}");
        Ok(())
    }

    #[test]
    fn lifetime_generic_struct_converts() -> Result<()> {
        let source = "struct Foo<'a> {\n    x: &'a str,\n}\nimpl<'a> Foo<'a> {\n    pub fn x(&self) -> &'a str { self.x }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["x"]);
        assert!(fixed.contains("#[derive(fieldwork::Fieldwork)]"));
        assert!(fixed.contains("#[fieldwork(get)]"));
        assert!(!fixed.contains("fn x"));
        Ok(())
    }

    #[test]
    fn extra_impl_bounds_stay_manual() -> Result<()> {
        for header in ["impl<T: Copy> S<T>", "impl<T> S<T> where T: Copy"] {
            let source = format!(
                "struct S<T> {{\n    value: T,\n}}\n{header} {{\n    pub fn value(&self) -> T {{ self.value }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert!(outcome.changes.is_empty());
            assert_eq!(
                outcome.skipped,
                ["impl generics or bounds differ from struct"]
            );
        }
        Ok(())
    }

    #[test]
    fn specialized_impl_setter_stays_manual() -> Result<()> {
        let source = "struct S<T> {\n    value: u32,\n    marker: std::marker::PhantomData<T>,\n}\nimpl S<u32> {\n    pub fn set_value(&mut self, value: u32) { self.value = value; }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(fixed, source);
        assert!(outcome.changes.is_empty());
        assert_eq!(
            outcome.skipped,
            ["impl generics or bounds differ from struct"]
        );
        Ok(())
    }

    #[test]
    fn matching_generic_bounds_and_defaults_convert() -> Result<()> {
        for source in [
            "struct S<T> where T: Copy {\n    value: T,\n}\nimpl<T> S<T> where T: Copy {\n    pub fn value(&self) -> T { self.value }\n}\n",
            "struct S<T = u32> {\n    value: T,\n}\nimpl<T> S<T> {\n    pub fn value(&self) -> &T { &self.value }\n}\n",
        ] {
            let (fixed, outcome, _) = fix(source)?;
            assert_eq!(outcome.changes, ["value"]);
            assert!(outcome.skipped.is_empty());
            assert!(!fixed.contains("pub fn value"), "{fixed}");
        }
        Ok(())
    }

    #[test]
    fn non_path_getters_convert_when_path_is_imported() -> Result<()> {
        let source = "use std::path::Path;\n\nstruct Foo {\n    name: String,\n    values: Vec<u8>,\n    count: u64,\n}\nimpl Foo {\n    pub fn name(&self) -> &str { &self.name }\n    pub fn values(&self) -> &[u8] { &self.values }\n    pub fn count(&self) -> u64 { self.count }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(outcome.changes, ["name", "values", "count"]);
        assert!(outcome.skipped.is_empty());
        assert!(fixed.contains("#[derive(fieldwork::Fieldwork)]"));
        assert!(fixed.contains("#[fieldwork(get)]"));
        assert!(!fixed.contains("fn name"));
        assert!(!fixed.contains("fn values"));
        assert!(!fixed.contains("fn count"));
        Ok(())
    }

    #[test]
    fn all_fields_use_concise_get() -> Result<()> {
        let source = "struct User {\n    name: String,\n    count: u64,\n}\nimpl User {\n    pub fn name(&self) -> &str { &self.name }\n    pub fn count(&self) -> u64 { self.count }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "count"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get)]\nstruct User {\n    name: String,\n    count: u64,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn concise_get_refines_only_deref_opt_out() -> Result<()> {
        let source = "struct User {\n    name: String,\n    title: String,\n}\nimpl User {\n    pub fn name(&self) -> &str { &self.name }\n    pub fn title(&self) -> &String { &self.title }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "title"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get)]\nstruct User {\n    name: String,\n    #[field(get(deref = false))]\n    title: String,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn concise_get_uses_uniform_crate_visibility() -> Result<()> {
        let source = "struct User {\n    name: String,\n    count: u64,\n}\nimpl User {\n    pub(crate) fn name(&self) -> &str { &self.name }\n    pub(crate) fn count(&self) -> u64 { self.count }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "count"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get, vis = \"pub(crate)\")]\nstruct User {\n    name: String,\n    count: u64,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn partial_get_coverage_stays_opt_in() -> Result<()> {
        let source = "struct User {\n    name: String,\n    count: u64,\n}\nimpl User {\n    pub fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(opt_in, get)]\nstruct User {\n    #[field(get)]\n    name: String,\n    count: u64,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn restricted_visibility_remains_valid_rust() -> Result<()> {
        let source = "struct User {\n    name: String,\n    count: u64,\n}\nimpl User {\n    pub(in crate::inner) fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name"]);
        assert!(
            fixed.contains("#[field(get, vis = \"pub(in crate::inner)\")]"),
            "{fixed}"
        );
        Ok(())
    }

    #[test]
    fn concise_get_adds_one_mutable_getter() -> Result<()> {
        let source = "struct User {\n    name: String,\n    count: u64,\n}\nimpl User {\n    pub fn name(&self) -> &str { &self.name }\n    pub fn edit_name(&mut self) -> &mut str { &mut self.name }\n    pub fn count(&self) -> u64 { self.count }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "edit_name", "count"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get)]\nstruct User {\n    #[field(get_mut = edit_name)]\n    name: String,\n    count: u64,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn tuple_setter_stays_manual_when_the_target_index_can_change() -> Result<()> {
        for fields in [
            "    #[cfg(test)] u8,\n    u8,\n    u8,",
            "    #[r#cfg(test)] u8,\n    u8,\n    u8,",
            "    #[r#cfg_attr(true, r#cfg(test))] u8,\n    u8,\n    u8,",
            "    #[cfg_attr(test, cfg(unix))] u8,\n    u8,\n    u8,",
            "    u8,\n    #[cfg(test)]\n    u8,\n    u8,",
        ] {
            let source = format!(
                "struct S(\n{fields}\n);\nimpl S {{\n    pub fn set_second(&mut self, v: u8) -> () {{ self.1 = v; }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(outcome.writes, 0);
            assert_eq!(count(&source), 0);
            assert_eq!(
                outcome.skipped,
                ["conditional compilation can change the target field"]
            );
        }
        Ok(())
    }

    #[test]
    fn later_conditional_fields_keep_the_tuple_setter_index() -> Result<()> {
        let source = "struct S(\n    u8,\n    u8,\n    #[cfg(test)] u8,\n);\nimpl S {\n    pub fn set_second(&mut self, v: u8) -> () { self.1 = v; }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["set_second"]);
        assert!(
            fixed.contains("    u8,\n    #[field(set(name = set_second, chain = false))]\n    u8,")
        );
        Ok(())
    }

    #[test]
    fn tuple_struct_full_coverage_is_concise() -> Result<()> {
        let source = "struct Pair(\n    String,\n    u64,\n);\nimpl Pair {\n    pub fn name(&self) -> &str { &self.0 }\n    pub fn count(&self) -> u64 { self.1 }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "count"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get)]\nstruct Pair(\n    #[field(get = name)]\n    String,\n    #[field(get = count)]\n    u64,\n);\n"
        );
        Ok(())
    }

    #[test]
    fn default_and_arbitrary_names_convert() -> Result<()> {
        let source = "struct User {\n    name: String,\n    title: String,\n}\nimpl User { pub fn name(&self) -> &str { &self.name } pub fn label(&self) -> &str { &self.title } }\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "label"]);
        assert!(fixed.contains("#[fieldwork(get)]"));
        assert!(!fixed.contains("#[field(get)]\n    name: String"));
        assert!(fixed.contains("#[field(get = label)]\n    title: String"));
        assert!(!fixed.contains("fn name"));
        assert!(!fixed.contains("fn label"));
        Ok(())
    }

    #[test]
    fn copy_and_string_return_models_convert() -> Result<()> {
        let source = "struct Values {\n    count: u64,\n    name: String,\n}\nimpl Values { pub fn count(&self) -> u64 { self.count } pub fn name(&self) -> &str { &self.name } }\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes.len(), 2);
        assert!(fixed.contains("#[fieldwork(get)]"));
        assert!(!fixed.contains("#[field("));
        Ok(())
    }

    #[test]
    fn copy_and_deref_opt_outs_convert_exact_references() -> Result<()> {
        let source = "struct Values {\n    count: u64,\n    name: String,\n}\nimpl Values { pub fn count(&self) -> &u64 { &self.count } pub fn name(&self) -> &String { &self.name } }\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes.len(), 2);
        assert!(fixed.contains("#[field(get(copy = false))]"));
        assert!(fixed.contains("#[field(get(deref = false))]"));
        Ok(())
    }

    #[test]
    fn move_getter_proves_copy_for_unknown_type() -> Result<()> {
        let source = "struct Values {\n    duration: Duration,\n    name: String,\n}\nimpl Values { pub(crate) fn duration(&self) -> Duration { self.duration } }\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["duration"]);
        assert!(fixed.contains("#[field(get, vis = \"pub(crate)\", copy)]"));
        Ok(())
    }

    #[test]
    fn clone_getters_are_not_detected() {
        let source = "struct Values { name: String } impl Values { pub fn name(&self) -> String { self.name.clone() } }";

        assert_eq!(count(source), 0);
    }

    #[test]
    fn option_reference_getters_stay_manual() -> Result<()> {
        let source = "struct Values {\n    item: Option<String>,\n}\nimpl Values { pub fn item(&self) -> &Option<String> { &self.item } }\n";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(
            outcome.skipped,
            ["direct &Option<T> access is outside this autofix"]
        );
        Ok(())
    }

    #[test]
    fn mutable_getter_is_signature_driven_and_named_exactly() -> Result<()> {
        let source = "struct User {\n    name: String,\n}\nimpl User { pub(crate) fn edit_name(&mut self) -> &mut String { &mut self.name } }\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["edit_name"]);
        assert!(fixed.contains("#[fieldwork(opt_in, get, get_mut)]"));
        assert!(fixed.contains("get_mut = edit_name"));
        assert!(fixed.contains("vis = \"pub(crate)\""));
        assert!(fixed.contains("deref = false"));
        Ok(())
    }

    #[test]
    fn absent_mutable_getter_never_enables_get_mut() -> Result<()> {
        let source = "struct User {\n    name: String,\n}\nimpl User { pub fn name(&self) -> &str { &self.name } }\n";
        let (fixed, _, _) = fix(source)?;
        assert!(!fixed.contains("get_mut"));
        Ok(())
    }

    #[test]
    fn trait_getters_are_ignored_but_cfg_test_getters_are_detected() {
        assert_eq!(
            count(
                "struct User { name: String } impl Named for User { fn name(&self) -> &str { &self.name } }"
            ),
            0
        );
        assert_eq!(
            count(
                "struct User { name: String } #[cfg(test)] impl User { fn name(&self) -> &str { &self.name } }"
            ),
            1
        );
    }

    #[test]
    fn blocking_impl_attributes_are_not_detected() {
        for attribute in [
            "#[async_trait]",
            "#[uniffi::export]",
            "#[wasm_bindgen]",
            "#[cfg_attr(feature = \"uniffi\", uniffi::export)]",
        ] {
            let source = format!(
                "struct User {{ name: String }} {attribute} impl User {{ pub fn name(&self) -> &str {{ &self.name }} }}"
            );
            assert_eq!(count(&source), 0, "{attribute}");
        }
    }

    #[test]
    fn blocking_attribute_names_in_cfg_predicates_do_not_block_detection() {
        let source = "struct User { name: String } #[cfg(feature = \"async_trait\")] impl User { pub fn name(&self) -> &str { &self.name } }";

        assert_eq!(count(source), 1);
    }

    #[test]
    fn cross_file_struct_is_reported_but_not_fixed() -> Result<()> {
        let source = "impl User { pub fn name(&self) -> &str { &self.name } }\n";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(fixed, source);
        assert_eq!(findings.len(), 1);
        assert_eq!(outcome.skipped, ["struct declared in another file"]);
        Ok(())
    }

    #[test]
    fn redundant_accessor_is_not_detected() -> Result<()> {
        let source = "pub struct User {\n    name: String,\n}\nimpl User { pub fn name(&self) -> &str { &self.name } }\n";
        let redundant = BTreeSet::from(["test.rs::User::name".to_owned()]);
        let (fixed, outcome, findings) = fix_source(source, &redundant)?;
        assert_eq!(fixed, source);
        assert!(outcome.skipped.is_empty());
        assert!(findings.is_empty());
        Ok(())
    }

    #[test]
    fn field_doc_is_unchanged_when_documented_getter_converts() -> Result<()> {
        let source = "// Struct comment.\n#[derive(Debug)]\nstruct User {\n    /// Stored user name.\n    name: String,\n}\nimpl User {\n    /// Returns the user name.\n    fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name"]);
        assert_eq!(
            fixed,
            "// Struct comment.\n#[derive(Debug, fieldwork::Fieldwork)]\n#[fieldwork(get, vis = \"\")]\nstruct User {\n    /// Stored user name.\n    name: String,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn documented_getter_does_not_add_a_field_doc() -> Result<()> {
        let source = "struct User {\n    name: String,\n}\nimpl User {\n    /// Returns the user name.\n    pub fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get)]\nstruct User {\n    name: String,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn documented_getters_do_not_append_to_the_field_doc() -> Result<()> {
        let source = "struct User {\n    /// Stored user name.\n    name: String,\n}\nimpl User {\n    /// Returns the user name.\n    pub fn name(&self) -> &str { &self.name }\n\n    /// Returns the mutable user name.\n    pub fn name_mut(&mut self) -> &mut str { &mut self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "name_mut"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get)]\nstruct User {\n    /// Stored user name.\n    #[field(get_mut)]\n    name: String,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn fix_is_idempotent() -> Result<()> {
        let source = "struct User {\n    /// Stored user name.\n    name: String,\n}\nimpl User {\n    /// Returns the user name.\n    pub fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, first, _) = fix(source)?;
        assert_eq!(first.writes, 1);
        let (again, second, _) = fix(&fixed)?;
        assert_eq!(again, fixed);
        assert_eq!(second.writes, 0);
        Ok(())
    }

    #[test]
    fn partial_impl_deletion_leaves_no_whitespace_lines() -> Result<()> {
        let source = "struct User {\n    name: String,\n    title: String,\n}\nimpl User {\n    pub fn name(&self) -> &str { &self.name }\n\n    pub fn title(&self) -> &str { &self.title }\n\n    fn new(name: String, title: String) -> Self { Self { name, title } }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["name", "title"]);
        assert!(fixed.contains("impl User {\n    fn new"));
        assert!(
            !fixed
                .lines()
                .any(|line| !line.is_empty() && line.trim().is_empty())
        );
        Ok(())
    }

    #[test]
    fn must_use_getter_reports_an_explicit_skip_reason() -> Result<()> {
        let source = "struct User {\n    name: String,\n}\nimpl User {\n    /// The name.\n    #[must_use]\n    pub fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(count(source), 0);
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert_eq!(findings.len(), 1);
        assert!(!findings[0].lint);
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the `must_use` method attribute"]
        );
        Ok(())
    }

    #[test]
    fn must_use_getter_does_not_block_a_plain_setter_on_the_same_field() -> Result<()> {
        let source = "struct S {\n    foo: u32,\n}\nimpl S {\n    #[must_use]\n    pub fn foo(&self) -> u32 { self.foo }\n    pub fn set_foo(&mut self, v: u32) -> &mut Self { self.foo = v; self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;

        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the `must_use` method attribute"]
        );
        assert!(fixed.contains("#[field(set)]"), "{fixed}");
        assert!(fixed.contains("pub fn foo"), "{fixed}");
        assert!(!fixed.contains("pub fn set_foo"), "{fixed}");
        Ok(())
    }

    #[test]
    fn must_use_mutable_getter_survives_unit_setter_conversion() -> Result<()> {
        let source = "struct S {\n    value: u8,\n}\nimpl S {\n    #[inline]\n    #[must_use]\n    pub fn value_mut(&mut self) -> &mut u8 { &mut self.value }\n    pub fn set_value(&mut self, value: u8) { self.value = value; }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;

        assert_eq!(outcome.changes, ["set_value"]);
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the `must_use` method attribute"]
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == AccessorKind::GetMut && !finding.lint)
        );
        assert!(fixed.contains("#[inline]\n    #[must_use]\n    pub fn value_mut"));
        assert!(fixed.contains("#[field(set(chain = false))]"));
        assert!(!fixed.contains("fn set_value"));
        Ok(())
    }

    #[test]
    fn must_use_reason_is_not_dropped_from_owned_setter() -> Result<()> {
        let source = "struct User { name: String } impl User { #[must_use = \"use the updated user\"] pub fn with_name(mut self, name: String) -> Self { self.name = name; self } }";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(count(source), 0);
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the `must_use` method attribute"]
        );
        Ok(())
    }

    #[test]
    fn structured_doc_attributes_are_not_detected() -> Result<()> {
        let source = "struct User { name: String } impl User { #[doc(hidden)] pub fn name(&self) -> &str { &self.name } }";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(count(source), 0);
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the `doc` method attribute"]
        );
        Ok(())
    }

    #[test]
    fn structured_field_docs_keep_unit_setters_manual() -> Result<()> {
        for fields in [
            "    #[doc(hidden)]\n    value: u8,",
            "    value: u8,\n    #[doc(hidden)]\n    other: u8,",
            "    #[cfg_attr(all(), doc(hidden))]\n    value: u8,",
            "    #[cfg_attr(true, doc(hidden))]\n    value: u8,",
            "    value: u8,\n    #[cfg_attr(true, doc(hidden))]\n    other: u8,",
        ] {
            let source = format!(
                "struct S {{\n{fields}\n}}\nimpl S {{\n    pub fn set_value(&mut self, v: u8) -> () {{ self.value = v; }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(outcome.writes, 0);
            assert_eq!(count(&source), 0);
            assert_eq!(
                outcome.skipped,
                ["fieldwork requires name-value field doc attributes"]
            );
        }
        Ok(())
    }

    #[test]
    fn inline_getters_convert() -> Result<()> {
        let source = "struct User {\n    name: String,\n}\nimpl User {\n    #[inline]\n    pub fn name(&self) -> &str { &self.name }\n    #[inline]\n    pub fn name_mut(&mut self) -> &mut str { &mut self.name }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(count(source), 2);
        assert_eq!(outcome.changes, ["name", "name_mut"]);
        assert!(outcome.skipped.is_empty());
        assert_eq!(findings.len(), 2);
        assert!(fixed.contains("#[fieldwork(get)]"), "{fixed}");
        assert!(fixed.contains("#[field(get_mut)]"), "{fixed}");
        assert!(!fixed.contains("pub fn name"), "{fixed}");
        Ok(())
    }

    #[test]
    fn inline_modes_stay_manual() -> Result<()> {
        for attribute in ["#[inline(always)]", "#[inline(never)]"] {
            let source = format!(
                "struct User {{\n    name: String,\n}}\nimpl User {{\n    {attribute}\n    pub fn name(&self) -> &str {{ &self.name }}\n}}\n"
            );
            let (fixed, outcome, _) = fix(&source)?;
            assert_eq!(fixed, source);
            assert_eq!(outcome.writes, 0);
            assert_eq!(
                outcome.skipped,
                ["fieldwork cannot reproduce the `inline` method attribute"]
            );
        }
        Ok(())
    }

    #[test]
    fn inline_does_not_drop_must_use() -> Result<()> {
        let source = "struct User {\n    name: String,\n}\nimpl User {\n    #[inline]\n    #[must_use]\n    pub fn name(&self) -> &str { &self.name }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert_eq!(
            outcome.skipped,
            ["fieldwork cannot reproduce the `must_use` method attribute"]
        );
        Ok(())
    }

    #[test]
    fn plain_with_setter_converts_in_opt_in_mode() -> Result<()> {
        let source = "struct Request {\n    url: String,\n    retries: usize,\n}\nimpl Request {\n    pub fn with_url(mut self, url: String) -> Self { self.url = url; self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["with_url"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(opt_in, with)]\nstruct Request {\n    #[field(with)]\n    url: String,\n    retries: usize,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn option_set_some_keeps_only_the_field_doc() -> Result<()> {
        let source = "struct Violation {\n    /// Optional long-form explanation (Summary / Why / Bad / Good /\n    /// Suppress block) shown in `--verbose` output and markdown reports.\n    /// `None` keeps the compact one-line render.\n    pub(crate) explanation: Option<&'static str>,\n    rule: &'static str,\n}\nimpl Violation {\n    /// Attach the long-form Summary / Why / Bad / Good / Suppress block\n    /// to this violation. Shown in `--verbose` and markdown report\n    /// renderers; the compact one-line form keeps using `message`.\n    #[must_use]\n    pub fn with_explanation(mut self, explanation: &'static str) -> Self { self.explanation = Some(explanation); self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["with_explanation"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(opt_in, with)]\nstruct Violation {\n    /// Optional long-form explanation (Summary / Why / Bad / Good /\n    /// Suppress block) shown in `--verbose` output and markdown reports.\n    /// `None` keeps the compact one-line render.\n    #[field(with(option_set_some))]\n    pub(crate) explanation: Option<&'static str>,\n    rule: &'static str,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn transformed_and_borrowed_with_setters_stay_manual() -> Result<()> {
        let source = "struct Values {\n    first: String,\n    second: String,\n}\nimpl Values {\n    pub fn with_first(mut self, value: &str) -> Self { self.first = value.into(); self }\n    pub fn with_second(&mut self, value: String) -> Self { self.second = value; self }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert!(findings.is_empty());
        Ok(())
    }

    #[test]
    fn full_get_and_with_coverage_share_concise_configuration() -> Result<()> {
        let source = "struct Request {\n    url: String,\n}\nimpl Request {\n    pub fn url(&self) -> &str { &self.url }\n    pub fn with_url(mut self, url: String) -> Self { self.url = url; self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["url", "with_url"]);
        assert_eq!(
            fixed,
            "#[derive(fieldwork::Fieldwork)]\n#[fieldwork(get, with)]\nstruct Request {\n    url: String,\n}\n"
        );
        Ok(())
    }

    #[test]
    fn with_method_can_be_renamed_independently_of_its_field() -> Result<()> {
        let source = "struct Request {\n    bar: String,\n    retries: usize,\n}\nimpl Request {\n    pub fn with_foo(mut self, value: String) -> Self { self.bar = value; self }\n}\n";
        let (fixed, outcome, _) = fix(source)?;
        assert_eq!(outcome.changes, ["with_foo"]);
        assert!(fixed.contains("#[fieldwork(opt_in, with)]"), "{fixed}");
        assert!(
            fixed.contains("#[field(with = with_foo)]\n    bar: String"),
            "{fixed}"
        );
        assert!(!fixed.contains("fn with_foo"), "{fixed}");
        Ok(())
    }

    #[test]
    fn with_setter_fix_is_idempotent() -> Result<()> {
        let source = "struct Request {\n    url: String,\n    retries: usize,\n}\nimpl Request {\n    pub fn with_url(mut self, url: String) -> Self { self.url = url; self }\n}\n";
        let (fixed, first, _) = fix(source)?;
        assert_eq!(first.writes, 1);
        let (again, second, _) = fix(&fixed)?;
        assert_eq!(again, fixed);
        assert_eq!(second.writes, 0);
        Ok(())
    }

    #[test]
    fn bare_set_and_with_prefix_methods_stay_manual() -> Result<()> {
        let source = "struct Request {\n    url: String,\n}\nimpl Request {\n    pub fn set_(&mut self, url: String) { self.url = url; }\n    pub fn with_(mut self, url: String) -> Self { self.url = url; self }\n}\n";
        let (fixed, outcome, findings) = fix(source)?;
        assert_eq!(fixed, source);
        assert_eq!(outcome.writes, 0);
        assert!(findings.is_empty());
        Ok(())
    }
}
