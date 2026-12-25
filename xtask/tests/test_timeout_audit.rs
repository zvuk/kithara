use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
};

use kithara_test_args::{CaseArgs, TestArgs};
use kithara_test_utils::TestBudget;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::quote;
use syn::{
    Attribute, Expr, ImplItemFn, Item, ItemFn, ItemMod, Meta, Token, TraitItemFn,
    parse::Parser,
    punctuated::Punctuated,
    visit::{self, Visit},
};

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

struct TimeoutObservation {
    expression: Expr,
    is_ignored: bool,
    allows_network: bool,
}

#[derive(Clone, Copy)]
struct ObservationContext {
    is_ignored: bool,
    allows_network: bool,
}

struct ObservationSink<'a> {
    path: &'a Path,
    observations: &'a mut Vec<TimeoutObservation>,
    problems: &'a mut Vec<String>,
}

impl ObservationSink<'_> {
    fn push(&mut self, expression: Expr, context: ObservationContext) {
        self.observations.push(TimeoutObservation {
            expression,
            is_ignored: context.is_ignored,
            allows_network: context.allows_network,
        });
    }
}

#[cfg(test)]
fn budget_seconds(expression: &Expr, path: &Path) -> Option<u64> {
    budget_seconds_in(expression, path, false, false)
}

fn budget_seconds_for(observation: &TimeoutObservation, path: &Path) -> Option<u64> {
    budget_seconds_in(
        &observation.expression,
        path,
        observation.is_ignored,
        observation.allows_network,
    )
}

fn budget_seconds_in(
    expression: &Expr,
    path: &Path,
    is_ignored: bool,
    allows_network: bool,
) -> Option<u64> {
    if matches!(expression, Expr::Path(path) if path.path.is_ident("Network"))
        && !is_ignored
        && !allows_network
        && !live_or_hand_run_target(path)
    {
        return None;
    }
    named_budget_seconds(expression)
}

fn live_or_hand_run_target(path: &Path) -> bool {
    if file_requires_webcodecs_feature(path) {
        return true;
    }
    let Some((manifest_dir, manifest)) = find_crate_manifest(path) else {
        return false;
    };
    let Ok(relative) = path.strip_prefix(&manifest_dir) else {
        return false;
    };
    manifest_allows_network(&manifest_dir, &manifest, relative, path)
}

fn find_crate_manifest(path: &Path) -> Option<(PathBuf, toml::Value)> {
    let mut directory = path.parent().map(Path::to_path_buf)?;
    loop {
        let manifest_path = directory.join("Cargo.toml");
        if manifest_path.is_file() {
            let source = fs::read_to_string(manifest_path).ok()?;
            let manifest = toml::from_str::<toml::Value>(&source).ok()?;
            return Some((directory, manifest));
        }
        if !directory.pop() {
            return None;
        }
    }
}

fn manifest_allows_network(
    manifest_dir: &Path,
    manifest: &toml::Value,
    relative: &Path,
    path: &Path,
) -> bool {
    let wanted = normalize_path(path);
    let has_network_test = manifest
        .get("test")
        .and_then(toml::Value::as_array)
        .is_some_and(|targets| {
            targets.iter().any(|target| {
                is_network_test_target(target)
                    && target_file_path(target).is_some_and(|target_rel| {
                        target_rel == relative
                            || file_reaches_submodule(
                                &manifest_dir.join(target_rel),
                                None,
                                true,
                                &wanted,
                            )
                    })
            })
        });
    if has_network_test {
        return true;
    }
    let lib_root = manifest_dir.join("src/lib.rs");
    lib_root.is_file() && file_reaches_submodule(&lib_root, Some("webcodecs"), false, &wanted)
}

fn is_network_test_target(target: &toml::Value) -> bool {
    target
        .get("required-features")
        .and_then(toml::Value::as_array)
        .is_some_and(|features| {
            features
                .iter()
                .any(|feature| matches!(feature.as_str(), Some("network" | "network-manual")))
        })
}

fn target_file_path(target: &toml::Value) -> Option<PathBuf> {
    if let Some(path) = target.get("path").and_then(toml::Value::as_str) {
        return Some(PathBuf::from(path));
    }
    let name = target.get("name").and_then(toml::Value::as_str)?;
    Some(PathBuf::from(format!("tests/{name}.rs")))
}

struct SubmoduleSearch<'a> {
    feature_gate: Option<&'a str>,
    wanted: &'a Path,
    visited: BTreeSet<PathBuf>,
}

fn file_reaches_submodule(
    root_file: &Path,
    feature_gate: Option<&str>,
    gate_active: bool,
    wanted: &Path,
) -> bool {
    let mut search = SubmoduleSearch {
        feature_gate,
        wanted,
        visited: BTreeSet::new(),
    };
    module_reaches_file(&mut search, root_file, true, gate_active)
}

fn module_reaches_file(
    search: &mut SubmoduleSearch<'_>,
    module_file: &Path,
    is_crate_root: bool,
    gate_active: bool,
) -> bool {
    let normalized = normalize_path(module_file);
    if !search.visited.insert(normalized.clone()) {
        return false;
    }
    let Ok(source) = fs::read_to_string(module_file) else {
        return false;
    };
    let Ok(file) = syn::parse_file(&source) else {
        return false;
    };
    let file_gated = gate_active
        || search
            .feature_gate
            .is_some_and(|feature| attrs_gate_feature(&file.attrs, feature));
    if file_gated && normalized == search.wanted {
        return true;
    }
    let default_dir = submodule_dir(module_file, is_crate_root);
    let Some(file_dir) = module_file.parent() else {
        return false;
    };
    items_reach_file(
        search,
        &file.items,
        default_dir.as_deref(),
        file_dir,
        file_gated,
    )
}

fn items_reach_file(
    search: &mut SubmoduleSearch<'_>,
    items: &[Item],
    mod_dir: Option<&Path>,
    file_dir: &Path,
    gate_active: bool,
) -> bool {
    for item in items {
        let Item::Mod(item_mod) = item else {
            continue;
        };
        let item_gated = gate_active
            || search
                .feature_gate
                .is_some_and(|feature| attrs_gate_feature(&item_mod.attrs, feature));
        if let Some((_, inline_items)) = &item_mod.content {
            let nested_dir = mod_dir.map(|dir| dir.join(item_mod.ident.to_string()));
            if items_reach_file(
                search,
                inline_items,
                nested_dir.as_deref(),
                file_dir,
                item_gated,
            ) {
                return true;
            }
            continue;
        }
        let candidates = resolve_submodule_candidates(item_mod, mod_dir, file_dir);
        if candidates
            .into_iter()
            .any(|candidate| module_reaches_file(search, &candidate, false, item_gated))
        {
            return true;
        }
    }
    false
}

fn submodule_dir(module_file: &Path, is_crate_root: bool) -> Option<PathBuf> {
    let parent = module_file.parent()?;
    if is_crate_root || module_file.file_name() == Some(OsStr::new("mod.rs")) {
        return Some(parent.to_path_buf());
    }
    let stem = module_file.file_stem()?;
    Some(parent.join(stem))
}

fn resolve_submodule_candidates(
    item_mod: &ItemMod,
    mod_dir: Option<&Path>,
    file_dir: &Path,
) -> Vec<PathBuf> {
    if let Some(explicit) = explicit_mod_path(&item_mod.attrs) {
        return [mod_dir, Some(file_dir)]
            .into_iter()
            .flatten()
            .map(|base| base.join(&explicit))
            .filter(|candidate| candidate.is_file())
            .collect();
    }
    let Some(base) = mod_dir else {
        return Vec::new();
    };
    let name = item_mod.ident.to_string();
    [
        base.join(format!("{name}.rs")),
        base.join(name).join("mod.rs"),
    ]
    .into_iter()
    .filter(|candidate| candidate.is_file())
    .collect()
}

fn explicit_mod_path(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("path") {
            return None;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            return None;
        };
        let Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(lit),
            ..
        }) = &nv.value
        else {
            return None;
        };
        Some(lit.value())
    })
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn file_requires_webcodecs_feature(path: &Path) -> bool {
    let Ok(source) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(file) = syn::parse_file(&source) else {
        return false;
    };
    attrs_gate_feature(&file.attrs, "webcodecs")
}

fn attrs_gate_feature(attrs: &[Attribute], feature: &str) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|meta| meta_requires_feature(&meta, feature))
    })
}

fn meta_requires_feature(meta: &Meta, feature: &str) -> bool {
    match meta {
        Meta::NameValue(nv) if nv.path.is_ident("feature") => matches!(
            &nv.value,
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit),
                ..
            }) if lit.value() == feature
        ),
        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|items| {
                items
                    .iter()
                    .any(|item| meta_requires_feature(item, feature))
            }),
        Meta::List(list) if list.path.is_ident("any") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|item| meta_requires_feature(item, feature))
            }),
        _ => false,
    }
}

#[test]
fn every_kithara_test_timeout_uses_a_valid_named_budget() {
    let root = workspace_root();
    let mut unsupported = Vec::new();
    let mut observed = 0_usize;
    for tree in ["crates", "tests"] {
        let pattern = root.join(tree).join("**/*.rs");
        let pattern = pattern.to_str().expect("source glob path is UTF-8");
        for path in glob::glob(pattern).expect("source glob is valid") {
            let path = path.expect("source path is readable");
            let source = fs::read_to_string(&path).expect("Rust source is readable");
            let file = match syn::parse_file(&source) {
                Ok(file) => file,
                Err(error) => {
                    unsupported.push(format!(
                        "{}: cannot parse Rust source: {error}",
                        path.display()
                    ));
                    continue;
                }
            };
            let mut observations = Vec::new();
            collect_file_timeouts(&file, &path, &mut observations, &mut unsupported);
            for observation in observations {
                observed = observed.saturating_add(1);
                if budget_seconds_for(&observation, &path).is_none() {
                    unsupported.push(format!(
                        "{}: unsupported kithara test timeout expression",
                        path.display()
                    ));
                }
            }
        }
    }

    assert!(observed > 0, "no kithara test timeout attributes found");
    assert!(
        unsupported.is_empty(),
        "kithara test timeouts escaped the closed source audit: {unsupported:?}"
    );
}

fn collect_file_timeouts(
    file: &syn::File,
    path: &Path,
    observations: &mut Vec<TimeoutObservation>,
    problems: &mut Vec<String>,
) {
    let mut visitor = TimeoutAuditVisitor {
        sink: ObservationSink {
            path,
            observations,
            problems,
        },
        current_fn_ignored: false,
        current_allows_network: attrs_gate_feature(&file.attrs, "webcodecs"),
    };
    visitor.visit_file(file);
}

struct TimeoutAuditVisitor<'a> {
    sink: ObservationSink<'a>,
    current_fn_ignored: bool,
    current_allows_network: bool,
}

impl TimeoutAuditVisitor<'_> {
    fn visit_fn_like<F>(&mut self, attrs: &[Attribute], visit_body: F)
    where
        F: FnOnce(&mut Self),
    {
        let previous_ignored = self.current_fn_ignored;
        let previous_allows = self.current_allows_network;
        self.current_fn_ignored = attrs.iter().any(is_ignore_attribute);
        self.current_allows_network = previous_allows || attrs_gate_feature(attrs, "webcodecs");
        let metas = attrs
            .iter()
            .map(|attr| attr.meta.clone())
            .collect::<Vec<_>>();
        collect_timeout_group(
            &metas,
            ObservationContext {
                is_ignored: self.current_fn_ignored,
                allows_network: self.current_allows_network,
            },
            &mut self.sink,
        );
        self.current_fn_ignored = false;
        visit_body(self);
        self.current_fn_ignored = previous_ignored;
        self.current_allows_network = previous_allows;
    }
}

impl<'ast> Visit<'ast> for TimeoutAuditVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        let previous_allows = self.current_allows_network;
        self.current_allows_network |= attrs_gate_feature(&node.attrs, "webcodecs");
        visit::visit_item_mod(self, node);
        self.current_allows_network = previous_allows;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        self.visit_fn_like(&node.attrs, |this| {
            visit::visit_signature(this, &node.sig);
            visit::visit_block(this, &node.block);
        });
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        self.visit_fn_like(&node.attrs, |this| {
            visit::visit_signature(this, &node.sig);
            visit::visit_block(this, &node.block);
        });
    }

    fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
        self.visit_fn_like(&node.attrs, |this| {
            visit::visit_signature(this, &node.sig);
            if let Some(default) = &node.default {
                visit::visit_block(this, default);
            }
        });
    }

    fn visit_attribute(&mut self, node: &'ast Attribute) {
        let context = ObservationContext {
            is_ignored: self.current_fn_ignored,
            allows_network: self.current_allows_network,
        };
        collect_timeout_group(std::slice::from_ref(&node.meta), context, &mut self.sink);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        collect_token_stream_observations(
            &node.tokens,
            self.current_allows_network,
            &mut self.sink,
        );
    }
}

fn is_ignore_attribute(attr: &Attribute) -> bool {
    attr.path().is_ident("ignore")
}

#[cfg(test)]
fn collect_timeout_attributes(
    stream: &TokenStream,
    path: &Path,
    expressions: &mut Vec<Expr>,
    problems: &mut Vec<String>,
) {
    let mut observations = Vec::new();
    let mut sink = ObservationSink {
        path,
        observations: &mut observations,
        problems,
    };
    collect_token_stream_observations(stream, false, &mut sink);
    expressions.extend(observations.into_iter().map(|entry| entry.expression));
}

fn collect_token_stream_observations(
    stream: &TokenStream,
    allows_network: bool,
    sink: &mut ObservationSink<'_>,
) {
    let tokens = stream.clone().into_iter().collect::<Vec<_>>();
    let mut index = 0;
    while index < tokens.len() {
        if let Some((next_index, run_streams)) = take_outer_attribute_run(&tokens, index) {
            let run_metas = run_streams
                .iter()
                .filter_map(|attr_tokens| parse_timeout_meta(attr_tokens, sink))
                .collect::<Vec<_>>();
            let is_ignored = run_metas.iter().any(|meta| meta.path().is_ident("ignore"));
            let run_allows = allows_network
                || run_metas.iter().any(|meta| {
                    meta.path().is_ident("cfg")
                        && meta
                            .require_list()
                            .and_then(syn::MetaList::parse_args::<Meta>)
                            .is_ok_and(|inner| meta_requires_feature(&inner, "webcodecs"))
                });
            let context = ObservationContext {
                is_ignored,
                allows_network: run_allows,
            };
            collect_timeout_group(&run_metas, context, sink);
            index = next_index;
            continue;
        }
        if matches!(&tokens[index], TokenTree::Punct(punct) if punct.as_char() == '#')
            && matches!(tokens.get(index + 1), Some(TokenTree::Punct(punct)) if punct.as_char() == '!')
            && let Some(TokenTree::Group(group)) = tokens.get(index + 2)
            && group.delimiter() == Delimiter::Bracket
        {
            let context = ObservationContext {
                allows_network,
                is_ignored: false,
            };
            let attr_tokens = group.stream();
            collect_timeout_meta(&attr_tokens, context, sink);
            collect_token_stream_observations(&attr_tokens, allows_network, sink);
            index += 3;
            continue;
        }
        if let TokenTree::Group(group) = &tokens[index] {
            collect_token_stream_observations(&group.stream(), allows_network, sink);
        }
        index += 1;
    }
}

fn take_outer_attribute_run(
    tokens: &[TokenTree],
    mut index: usize,
) -> Option<(usize, Vec<TokenStream>)> {
    let mut streams = Vec::new();
    while let Some(TokenTree::Punct(punct)) = tokens.get(index)
        && punct.as_char() == '#'
        && let Some(TokenTree::Group(group)) = tokens.get(index + 1)
        && group.delimiter() == Delimiter::Bracket
    {
        streams.push(group.stream());
        index += 2;
    }
    (!streams.is_empty()).then_some((index, streams))
}

fn collect_timeout_meta(
    tokens: &TokenStream,
    context: ObservationContext,
    sink: &mut ObservationSink<'_>,
) {
    if let Some(meta) = parse_timeout_meta(tokens, sink) {
        collect_timeout_group(std::slice::from_ref(&meta), context, sink);
    }
}

fn parse_timeout_meta(tokens: &TokenStream, sink: &mut ObservationSink<'_>) -> Option<Meta> {
    let meta = match syn::parse2::<Meta>(tokens.clone()) {
        Ok(meta) => meta,
        Err(error) => {
            if starts_with_ident(tokens, "kithara")
                || starts_with_ident(tokens, "case")
                || starts_with_ident(tokens, "cfg_attr")
            {
                sink.problems.push(format!(
                    "{}: cannot parse timeout-bearing attribute: {error}",
                    sink.path.display()
                ));
            }
            return None;
        }
    };
    Some(meta)
}

fn collect_timeout_group(
    metas: &[Meta],
    context: ObservationContext,
    sink: &mut ObservationSink<'_>,
) {
    let mut attributes = Vec::new();
    for meta in metas {
        flatten_timeout_meta(meta, context, &mut attributes, sink);
    }
    let cases = attributes
        .iter()
        .filter(|(meta, _)| is_case_attr(meta.path()))
        .collect::<Vec<_>>();
    let has_tests = attributes
        .iter()
        .any(|(meta, _)| is_kithara_test(meta.path()));
    let unconditional_case = metas.iter().any(has_unconditional_case);
    for (meta, context) in &attributes {
        if is_case_attr(meta.path()) && has_tests {
            continue;
        }
        collect_parsed_timeout_meta(meta, *context, &cases, unconditional_case, sink);
        if let Meta::List(list) = meta
            && !is_kithara_test(meta.path())
            && !is_case_attr(meta.path())
        {
            collect_token_stream_observations(&list.tokens, context.allows_network, sink);
        }
    }
}

fn flatten_timeout_meta(
    meta: &Meta,
    context: ObservationContext,
    attributes: &mut Vec<(Meta, ObservationContext)>,
    sink: &mut ObservationSink<'_>,
) {
    if meta.path().is_ident("cfg_attr")
        && let Meta::List(list) = meta
    {
        let nested =
            match Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone()) {
                Ok(nested) => nested,
                Err(error) => {
                    sink.problems.push(format!(
                        "{}: cannot parse cfg_attr while auditing timeouts: {error}",
                        sink.path.display()
                    ));
                    return;
                }
            };
        let context = ObservationContext {
            allows_network: context.allows_network
                || nested
                    .first()
                    .is_some_and(|pred| meta_requires_feature(pred, "webcodecs")),
            ..context
        };
        for nested_meta in nested.iter().skip(1) {
            flatten_timeout_meta(nested_meta, context, attributes, sink);
        }
    } else {
        attributes.push((meta.clone(), context));
    }
}

fn has_unconditional_case(meta: &Meta) -> bool {
    is_case_attr(meta.path())
        || (meta.path().is_ident("cfg_attr")
            && meta
                .require_list()
                .and_then(|list| {
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                })
                .is_ok_and(|nested| {
                    nested
                        .first()
                        .is_some_and(|pred| cfg_constant(pred) == Some(true))
                        && nested.iter().skip(1).any(has_unconditional_case)
                }))
}

fn collect_parsed_timeout_meta(
    meta: &Meta,
    context: ObservationContext,
    cases: &[&(Meta, ObservationContext)],
    unconditional_case: bool,
    sink: &mut ObservationSink<'_>,
) {
    if is_kithara_test(meta.path()) {
        match meta {
            Meta::Path(_) => collect_test_budgets(
                &TestArgs::default(),
                context,
                cases,
                unconditional_case,
                sink,
            ),
            Meta::List(list) => match syn::parse2::<TestArgs>(list.tokens.clone()) {
                Ok(args) => {
                    collect_test_budgets(&args, context, cases, unconditional_case, sink);
                }
                Err(error) => {
                    if let Some((patched, invalid_expr)) =
                        extract_timeout_with_replacement(&list.tokens, false)
                        && syn::parse2::<TestArgs>(patched).is_ok()
                    {
                        sink.push(invalid_expr, context);
                    } else {
                        sink.problems.push(format!(
                            "{}: cannot parse kithara test attribute: {error}",
                            sink.path.display()
                        ));
                    }
                }
            },
            Meta::NameValue(_) => {
                sink.problems.push(format!(
                    "{}: cannot parse kithara test attribute: expected list or path",
                    sink.path.display()
                ));
            }
        }
        return;
    }

    if is_case_attr(meta.path()) {
        collect_case_budget(meta, None, context, sink);
    }
}

fn collect_test_budgets(
    args: &TestArgs,
    context: ObservationContext,
    cases: &[&(Meta, ObservationContext)],
    unconditional_case: bool,
    sink: &mut ObservationSink<'_>,
) {
    if cases.is_empty() || !unconditional_case {
        record_timeout(args, context, sink);
    }
    for (meta, case_context) in cases {
        let context = ObservationContext {
            is_ignored: context.is_ignored || case_context.is_ignored,
            allows_network: context.allows_network || case_context.allows_network,
        };
        collect_case_budget(meta, Some(args), context, sink);
    }
}

fn record_timeout(args: &TestArgs, context: ObservationContext, sink: &mut ObservationSink<'_>) {
    let expression = args.timeout().as_ref().map_or_else(
        || syn::parse_quote!(Quick),
        |budget| syn::parse_quote!(#budget),
    );
    sink.push(expression, context);
}

fn collect_case_budget(
    meta: &Meta,
    inherited: Option<&TestArgs>,
    context: ObservationContext,
    sink: &mut ObservationSink<'_>,
) {
    if !matches!(meta, Meta::List(_)) {
        if let Some(args) = inherited {
            record_timeout(args, context, sink);
        }
        return;
    }
    if let Meta::List(list) = meta {
        match syn::parse2::<CaseArgs>(list.tokens.clone()) {
            Ok(args) => {
                if args.timeout().is_some() || inherited.is_some() {
                    let context = ObservationContext {
                        is_ignored: context.is_ignored
                            || args.ignore().as_ref().is_some_and(|(condition, _)| {
                                syn::parse2::<Meta>(condition.clone())
                                    .is_ok_and(|meta| cfg_constant(&meta) == Some(true))
                            }),
                        ..context
                    };
                    let mut effective = inherited.cloned().unwrap_or_default();
                    if let Some(budget) = args.timeout() {
                        effective.set_timeout(Some(budget.clone()));
                    }
                    record_timeout(&effective, context, sink);
                }
            }
            Err(error) => {
                if let Some((patched, invalid_expr)) =
                    extract_timeout_with_replacement(&list.tokens, true)
                    && syn::parse2::<CaseArgs>(patched).is_ok()
                {
                    sink.push(invalid_expr, context);
                } else {
                    sink.problems.push(format!(
                        "{}: cannot parse case attribute: {error}",
                        sink.path.display()
                    ));
                }
            }
        }
    }
}

fn cfg_constant(meta: &Meta) -> Option<bool> {
    let Meta::List(list) = meta else {
        return None;
    };
    let operands = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    if list.path.is_ident("all") || list.path.is_ident("any") {
        let identity = list.path.is_ident("all");
        let mut unknown = false;
        for operand in &operands {
            match cfg_constant(operand) {
                Some(value) if value != identity => return Some(value),
                None => unknown = true,
                _ => {}
            }
        }
        (!unknown).then_some(identity)
    } else if list.path.is_ident("not") && operands.len() == 1 {
        cfg_constant(operands.first()?).map(|value| !value)
    } else {
        None
    }
}

fn extract_timeout_with_replacement(
    tokens: &TokenStream,
    after_semicolon_only: bool,
) -> Option<(TokenStream, Expr)> {
    let trees = tokens.clone().into_iter().collect::<Vec<_>>();
    let mut index = 0;
    let mut in_options = !after_semicolon_only;
    while index < trees.len() {
        if after_semicolon_only
            && !in_options
            && matches!(&trees[index], TokenTree::Punct(punct) if punct.as_char() == ';')
        {
            in_options = true;
            index += 1;
            continue;
        }
        if in_options
            && matches!(&trees[index], TokenTree::Ident(ident) if ident == "timeout")
            && let Some(TokenTree::Group(group)) = trees.get(index + 1)
            && group.delimiter() == Delimiter::Parenthesis
        {
            let invalid_expr: Expr = syn::parse2(group.stream()).ok()?;
            let prefix = &trees[..index];
            let suffix = &trees[index + 2..];
            let patched = quote!(#(#prefix)* timeout(Quick) #(#suffix)*);
            return Some((patched, invalid_expr));
        }
        index += 1;
    }
    None
}

fn starts_with_ident(tokens: &TokenStream, expected: &str) -> bool {
    matches!(tokens.clone().into_iter().next(), Some(TokenTree::Ident(ident)) if ident == expected)
}

fn is_kithara_test(path: &syn::Path) -> bool {
    let mut segments = path.segments.iter();
    segments
        .next()
        .is_some_and(|segment| segment.ident == "kithara")
        && segments
            .next()
            .is_some_and(|segment| segment.ident == "test")
        && segments.next().is_none()
}

fn is_case_attr(path: &syn::Path) -> bool {
    let mut segments = path.segments.iter();
    segments
        .next()
        .is_some_and(|segment| segment.ident == "case")
        && segments.count() <= 1
}

#[test]
fn timeout_source_audit_reads_macro_rules_and_cfg_attr_tokens() {
    let source = r##"
        const TEXT: &str = "#[kithara::test(timeout(Duration::from_secs(999)))]";
        macro_rules! generated_test {
            () => {
                #[cfg_attr(unix, kithara::test(tokio, timeout(Duration::from_secs(5))))]
                async fn legacy() {}
                #[cfg_attr(unix, kithara::test(tokio, timeout(Long)))]
                async fn budgeted() {}
            };
        }
    "##;
    let tokens = source.parse::<TokenStream>().expect("fixture tokenizes");
    let mut expressions = Vec::new();
    let mut problems = Vec::new();
    collect_timeout_attributes(
        &tokens,
        Path::new("macro-fixture.rs"),
        &mut expressions,
        &mut problems,
    );

    assert!(
        problems.is_empty(),
        "unexpected audit problems: {problems:?}"
    );
    assert_eq!(expressions.len(), 2);
    assert_eq!(named_budget_seconds(&expressions[0]), None);
    assert_eq!(
        budget_seconds(&expressions[0], Path::new("macro-fixture.rs")),
        None,
        "a duration in a generated test must be rejected"
    );
    assert_eq!(named_budget_seconds(&expressions[1]), Some(30));
}

#[test]
fn timeout_source_audit_resolves_named_budgets_from_their_owner() {
    for (name, budget) in [
        ("Quick", TestBudget::Quick),
        ("Long", TestBudget::Long),
        ("Heavy", TestBudget::Heavy),
        ("Network", TestBudget::Network),
    ] {
        let expression = syn::parse_str(name).expect("budget identifier");
        assert_eq!(
            named_budget_seconds(&expression),
            Some(budget.timeout(false).as_secs()),
            "{name}"
        );
    }
    let unknown = syn::parse_str("UnknownBudget").expect("unknown identifier");
    assert_eq!(named_budget_seconds(&unknown), None);
}

#[test]
fn network_budget_requires_a_live_or_hand_run_target() {
    let root = tempfile::tempdir().expect("network target fixture");
    let target = root.path().join("tests/network.rs");
    fs::create_dir_all(target.parent().expect("test directory")).expect("create test directory");
    fs::write(&target, "fn case() {}").expect("test source");
    let manifest = root.path().join("Cargo.toml");
    let expression = syn::parse_str("Network").expect("network expression");

    fs::write(&manifest, "[[test]]\npath = \"tests/network.rs\"\n").expect("gate manifest");
    assert_eq!(
        budget_seconds(&expression, &target),
        None,
        "gate test must reject Network"
    );

    fs::write(
        &manifest,
        "[[test]]\npath = \"tests/network.rs\"\nrequired-features = [\"network-manual\"]\n",
    )
    .expect("manual manifest");
    assert_eq!(
        budget_seconds(&expression, &target),
        Some(600),
        "hand-run target must accept Network"
    );

    let sub = root.path().join("tests/sub.rs");
    let sibling = root.path().join("tests/undeclared.rs");
    fs::write(&target, "mod sub;\n").expect("network entry source");
    fs::write(&sub, "#[kithara::test(timeout(Network))]\nfn live() {}\n").expect("submodule");
    fs::write(
        &sibling,
        "#[kithara::test(timeout(Network))]\nfn stray() {}\n",
    )
    .expect("sibling");
    assert_eq!(
        budget_seconds(&expression, &sub),
        Some(600),
        "declared submodule of a network target must accept Network"
    );
    assert_eq!(
        budget_seconds(&expression, &sibling),
        None,
        "undeclared sibling beside a network target must reject Network"
    );

    fs::write(&manifest, "[[test]]\npath = \"tests/other.rs\"\n").expect("other manifest");
    assert_eq!(
        budget_seconds(&expression, &target),
        None,
        "a different test target must not inherit the classification"
    );

    fs::write(&manifest, "[[test]]\npath = \"tests/network.rs\"\n").expect("ignored manifest");
    for source in [
        "// #[ignore]\n#[kithara::test(timeout(Network))]\nfn case() {}",
        "#[ignore]\nfn ignored_sibling() {}\n#[kithara::test(timeout(Network))]\nfn case() {}",
    ] {
        fs::write(&target, source).expect("gate source");
        let parsed = syn::parse_file(source).expect("fixture file parses");
        let mut observations = Vec::new();
        let mut problems = Vec::new();
        collect_file_timeouts(&parsed, &target, &mut observations, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(observations.len(), 1);
        assert_eq!(
            budget_seconds_for(&observations[0], &target),
            None,
            "ignore text or a sibling cannot turn a gate target into a hand-run target"
        );
    }

    for source in [
        "#[ignore]\n#[kithara::test(timeout(Network))]\nfn case() {}",
        "#[kithara::test(timeout(Network))]\n#[ignore = \"manual\"]\nfn case() {}",
    ] {
        fs::write(&target, source).expect("ignored source");
        let parsed = syn::parse_file(source).expect("ignored fixture parses");
        let mut observations = Vec::new();
        let mut problems = Vec::new();
        collect_file_timeouts(&parsed, &target, &mut observations, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(observations.len(), 1);
        assert_eq!(
            budget_seconds_for(&observations[0], &target),
            Some(600),
            "ignored test function must accept Network"
        );
    }

    let webcodecs_test = root.path().join("tests/webcodecs_browser.rs");
    fs::write(
        &webcodecs_test,
        "#![cfg(all(target_arch = \"wasm32\", feature = \"webcodecs\"))]\n#[kithara::test(timeout(Network))]\nfn browser() {}\n",
    )
    .expect("webcodecs test source");
    assert_eq!(
        budget_seconds(&expression, &webcodecs_test),
        Some(600),
        "webcodecs-gated test file must accept Network"
    );

    let src_dir = root.path().join("src/webcodecs");
    fs::create_dir_all(&src_dir).expect("create webcodecs src dir");
    fs::write(
        root.path().join("src/lib.rs"),
        "#[cfg(all(target_arch = \"wasm32\", feature = \"webcodecs\"))]\nmod webcodecs;\n",
    )
    .expect("lib.rs source");
    fs::write(src_dir.join("mod.rs"), "mod host;\n").expect("webcodecs mod.rs");
    let host_rs = src_dir.join("host.rs");
    fs::write(
        &host_rs,
        "#[kithara::test(timeout(Network))]\nfn host() {}\n",
    )
    .expect("host.rs");
    assert_eq!(
        budget_seconds(&expression, &host_rs),
        Some(600),
        "submodule under webcodecs-gated module must accept Network"
    );
}

#[test]
fn case_timeout_source_audit_validates_case_options() {
    let source = r#"
        #[kithara::test]
        #[case::quick(1)]
        #[case::slow(2; timeout(Long), miri)]
        #[case::heavy(3; timeout(Heavy))]
        fn matrix(#[case] v: u8) {}
    "#;
    let parsed = syn::parse_file(source).expect("case matrix parses");
    let mut observations = Vec::new();
    let mut problems = Vec::new();
    collect_file_timeouts(
        &parsed,
        Path::new("cases.rs"),
        &mut observations,
        &mut problems,
    );
    assert!(problems.is_empty(), "{problems:?}");
    let budgets = observations
        .iter()
        .filter_map(|obs| named_budget_seconds(&obs.expression))
        .collect::<Vec<_>>();
    assert_eq!(
        budgets,
        [TestBudget::Quick, TestBudget::Long, TestBudget::Heavy]
            .map(|budget| budget.timeout(false).as_secs())
    );

    let bad_source = "#[kithara::test]\n#[case::bad(1; timeout(Duration::from_secs(5)))]\nfn bad(#[case] v: u8) {}";
    let bad_parsed = syn::parse_file(bad_source).expect("bad case parses");
    observations.clear();
    collect_file_timeouts(
        &bad_parsed,
        Path::new("bad_cases.rs"),
        &mut observations,
        &mut problems,
    );
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(observations.len(), 1);
    assert_eq!(
        budget_seconds_for(&observations[0], Path::new("bad_cases.rs")),
        None
    );
}

#[test]
fn case_network_budget_honors_only_its_own_ignore() {
    let source = r#"
        #[kithara::test]
        #[case::manual(1; timeout(Network), ignore(all(), "run manually"))]
        #[case::gate(2; timeout(Network))]
        #[case::active(3; timeout(Network), ignore(any(), "never ignored"))]
        #[case::conditional(4; timeout(Network), ignore(wasm, "manual on wasm"))]
        #[case::nested(5; timeout(Network), ignore(not(any()), "run manually"))]
        #[case::always(6; timeout(Network), ignore(any(wasm, all()), "run manually"))]
        #[case::never(7; timeout(Network), ignore(all(wasm, any()), "never ignored"))]
        fn matrix(#[case] v: u8) {}
    "#;
    let parsed = syn::parse_file(source).expect("case matrix parses");
    let path = Path::new("cases.rs");
    let mut observations = Vec::new();
    let mut problems = Vec::new();
    collect_file_timeouts(&parsed, path, &mut observations, &mut problems);
    assert!(problems.is_empty(), "{problems:?}");
    let budgets = observations
        .iter()
        .map(|observation| budget_seconds_for(observation, path))
        .collect::<Vec<_>>();
    assert_eq!(
        budgets,
        vec![Some(600), None, None, None, Some(600), Some(600), None]
    );
    assert!(observations[0].is_ignored);
    assert!(!observations[1].is_ignored);
}

#[test]
fn case_budget_audit_uses_the_effective_budget_and_ignore_together() {
    for (attributes, expected) in [
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]",
            vec![Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]\n#[case::gate(2; timeout(Long))]",
            vec![Some(600), Some(30)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]\n#[case::gate(2)]",
            vec![Some(600), None],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::gate(1; timeout(Long))]",
            vec![Some(30)],
        ),
        (
            "#[cfg_attr(unix, kithara::test(timeout(Network)))]\n#[case::manual(1; ignore(all(), \"manual\"))]",
            vec![Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[cfg_attr(all(), case::manual(1; ignore(all(), \"manual\")))]",
            vec![Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[cfg_attr(unix, case::manual(1; ignore(all(), \"manual\")))]",
            vec![None, Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]\n#[cfg_attr(unix, case::gate(2))]",
            vec![Some(600), None],
        ),
    ] {
        let source = format!("{attributes}\nfn matrix(#[case] value: u8) {{}}");
        for source in [
            source.clone(),
            format!("macro_rules! matrix {{ () => {{ {source} }}; }}"),
        ] {
            let parsed = syn::parse_file(&source).expect("case matrix parses");
            let path = Path::new("inherited_cases.rs");
            let mut observations = Vec::new();
            let mut problems = Vec::new();
            collect_file_timeouts(&parsed, path, &mut observations, &mut problems);
            assert!(problems.is_empty(), "{problems:?}");
            let budgets = observations
                .iter()
                .map(|observation| budget_seconds_for(observation, path))
                .collect::<Vec<_>>();
            assert_eq!(budgets, expected, "{source}");
        }
    }

    let parsed = syn::parse_file("#[kithara::test(timeout(Network))]\n#[case]\nfn gate() {}")
        .expect("empty case parses");
    let path = Path::new("empty_case.rs");
    let mut observations = Vec::new();
    let mut problems = Vec::new();
    collect_file_timeouts(&parsed, path, &mut observations, &mut problems);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(observations.len(), 1);
    assert_eq!(budget_seconds_for(&observations[0], path), None);
}

#[test]
fn timeout_source_audit_includes_default_budgets() {
    let tokens = "#[kithara::test] fn bare() {} #[kithara::test(tokio)] async fn async_test() {}"
        .parse()
        .expect("fixture tokenizes");
    let mut expressions = Vec::new();
    let mut problems = Vec::new();
    collect_timeout_attributes(
        &tokens,
        Path::new("defaults.rs"),
        &mut expressions,
        &mut problems,
    );
    assert!(problems.is_empty());
    assert_eq!(expressions.len(), 2);
    for expression in expressions {
        assert_eq!(
            named_budget_seconds(&expression),
            Some(TestBudget::default().timeout(false).as_secs())
        );
    }
}

fn named_budget_seconds(expression: &Expr) -> Option<u64> {
    let Expr::Path(path) = expression else {
        return None;
    };
    let ident = path.path.get_ident()?;
    let budget: TestBudget = ident.to_string().parse().ok()?;
    Some(budget.timeout(false).as_secs())
}
