use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use kithara_devtools_context::common::scope::Scope;
use kithara_devtools_ratchet::{
    exclude::{attrs_are_test_only, attrs_have_test_marker, item_attrs, item_is_test_only},
    violation::Violation,
    walker::{relative_to, workspace_rs_files_scoped},
};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{
    Arm, Attribute, Expr, ExprCall, ExprMethodCall, ExprPath, Ident, ImplItem, Item, LitBool,
    LitStr, Meta, Path as SynPath, Stmt, Token, parenthesized,
    parse::{Parse, ParseStream, Parser as _},
    parse_file, parse2,
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::{Check, Context, cancel_root_sites::scan_source};
use crate::config::DspKernelRoutesThreshold;

pub(crate) mod consts {
    pub(crate) const ID: &str = "dsp_kernel_routes";

    pub(super) const SELECTION_EXPLANATION: &str = "\
DSP backend selection (`Level::new()`, `Level::fallback()`, `dispatch!`, \
`platform::`, `as platform`) belongs solely in the central route table and its \
helpers so every routed kernel has one source of truth, parity test, and \
benchmark.";
}

pub(crate) struct DspKernelRoutes;

impl Check for DspKernelRoutes {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.dsp_kernel_routes;
        if !cfg.enabled {
            return Ok(Vec::new());
        }

        let scoped_files = workspace_rs_files_scoped(ctx.workspace_root, ctx.scope)?;
        let mut violations = check_out_of_table_selection(ctx, cfg, &scoped_files)?;

        let src_dir = normalize_scope_path(&cfg.crate_src_dir);
        let bench_dir = normalize_scope_path(&cfg.bench_dir);
        let table_rel = normalize_scope_path(&cfg.route_table);
        let tests_dir = Path::new(&src_dir)
            .parent()
            .map(|parent| normalize_scope_path(&parent.join("tests").to_string_lossy()));

        let src_in_scope =
            scope_touches_path(ctx.workspace_root, ctx.scope, &src_dir, &scoped_files);
        let bench_in_scope =
            scope_touches_path(ctx.workspace_root, ctx.scope, &bench_dir, &scoped_files);
        let tests_in_scope = tests_dir.as_deref().is_some_and(|dir| {
            scope_touches_path(ctx.workspace_root, ctx.scope, dir, &scoped_files)
        });
        let table_in_scope =
            scope_touches_path(ctx.workspace_root, ctx.scope, &table_rel, &scoped_files);
        let any_dsp_in_scope = table_in_scope || src_in_scope || tests_in_scope || bench_in_scope;

        if bench_in_scope || table_in_scope {
            check_bench_src_includes(ctx.workspace_root, cfg, &mut violations)?;
        }
        if !any_dsp_in_scope {
            return Ok(violations);
        }

        let Some(routes) = parse_table_routes(ctx.workspace_root, &table_rel, &mut violations)
        else {
            return Ok(violations);
        };

        if table_in_scope || src_in_scope || tests_in_scope {
            check_parity_coverage(
                ctx.workspace_root,
                cfg,
                &table_rel,
                &routes,
                &mut violations,
            )?;
        }
        if table_in_scope || bench_in_scope {
            check_bench_coverage(
                ctx.workspace_root,
                cfg,
                &table_rel,
                &routes,
                &mut violations,
            )?;
        }
        Ok(violations)
    }
}

fn normalize_rel(raw: &str) -> String {
    raw.replace('\\', "/")
}

fn normalize_scope_path(raw: &str) -> String {
    let normalized = normalize_rel(raw);
    normalized
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_owned()
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

fn scope_touches_path(
    workspace_root: &Path,
    scope: &Scope,
    target: &str,
    scoped_files: &[PathBuf],
) -> bool {
    let target = normalize_scope_path(target);
    if target.is_empty() {
        return false;
    }
    if scope.key_in_scope(&target) || scope.key_in_scope(&format!("{target}/_")) {
        return true;
    }
    if scope.roots(workspace_root).iter().any(|root| {
        let rel = normalize_scope_path(&relative_to(workspace_root, root).to_string_lossy());
        !rel.is_empty() && paths_overlap(&rel, &target)
    }) {
        return true;
    }
    scoped_files.iter().any(|path| {
        let rel = normalize_scope_path(&relative_to(workspace_root, path).to_string_lossy());
        rel == target || rel.starts_with(&format!("{target}/"))
    })
}

fn check_out_of_table_selection(
    ctx: &Context<'_>,
    cfg: &DspKernelRoutesThreshold,
    scoped_files: &[PathBuf],
) -> Result<Vec<Violation>> {
    let src_dir = normalize_rel(&cfg.crate_src_dir);
    let route_dir = normalize_rel(&cfg.route_dir);
    let mut violations = Vec::new();

    for path in scoped_files {
        let rel = normalize_rel(&relative_to(ctx.workspace_root, path).to_string_lossy());
        if !rel.starts_with(src_dir.as_str())
            || rel.starts_with(route_dir.as_str())
            || rel.ends_with("/tests.rs")
            || rel.contains("/tests/")
            || rel.contains("/benches/")
        {
            continue;
        }
        let content = fs::read_to_string(path)?;
        for (line, pattern) in scan_source(&content, &cfg.selection_patterns) {
            violations.push(
                Violation::deny(
                    consts::ID,
                    format!("{rel}:{line}"),
                    format!(
                        "backend selection `{pattern}` outside `{route_dir}` in production code"
                    ),
                )
                .with_explanation(consts::SELECTION_EXPLANATION.into()),
            );
        }
    }
    Ok(violations)
}

fn parse_table_routes(
    workspace_root: &Path,
    table_rel: &str,
    violations: &mut Vec<Violation>,
) -> Option<BTreeSet<String>> {
    let table_path = workspace_root.join(table_rel);
    let Ok(content) = fs::read_to_string(&table_path) else {
        violations.push(Violation::deny(
            consts::ID,
            table_rel.to_owned(),
            format!("missing DSP route table `{table_rel}`"),
        ));
        return None;
    };

    let Ok(file) = parse_file(&content) else {
        violations.push(Violation::deny(
            consts::ID,
            table_rel.to_owned(),
            format!("failed to parse DSP route table `{table_rel}`"),
        ));
        return None;
    };

    let mut routes = BTreeSet::new();
    collect_routes_from_items(&file.items, &mut routes);
    if routes.is_empty() {
        violations.push(Violation::deny(
            consts::ID,
            table_rel.to_owned(),
            format!("no routed kernels declared in `{table_rel}`"),
        ));
        return None;
    }
    Some(routes)
}

fn collect_routes_from_items(items: &[Item], out: &mut BTreeSet<String>) {
    for item in items {
        match item {
            Item::Mod(item_mod) => {
                if let Some((_, inner)) = &item_mod.content {
                    collect_routes_from_items(inner, out);
                }
            }
            Item::Macro(item_macro) => {
                let name = item_macro
                    .mac
                    .path
                    .segments
                    .last()
                    .map(|segment| segment.ident.to_string());
                if matches!(
                    name.as_deref(),
                    Some("routes" | "dispatch_routes" | "type_routes")
                ) {
                    extract_table_entries(item_macro.mac.tokens.clone(), out);
                } else {
                    collect_routes_from_stream(item_macro.mac.tokens.clone(), out);
                }
            }
            _ => {}
        }
    }
}

fn collect_routes_from_stream(stream: TokenStream, out: &mut BTreeSet<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut index = 0;
    while let Some(tree) = trees.get(index) {
        if let TokenTree::Ident(ident) = tree
            && matches!(
                ident.to_string().as_str(),
                "routes" | "dispatch_routes" | "type_routes"
            )
            && matches!(trees.get(index + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            && let Some(TokenTree::Group(group)) = trees.get(index + 2)
        {
            extract_table_entries(group.stream(), out);
            index += 3;
            continue;
        }
        if let TokenTree::Group(group) = tree {
            collect_routes_from_stream(group.stream(), out);
        }
        index += 1;
    }
}

fn extract_table_entries(stream: TokenStream, out: &mut BTreeSet<String>) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut index = 0;
    while let Some(tree) = trees.get(index) {
        match tree {
            TokenTree::Punct(punct) if punct.as_char() == '@' => {
                index += 2;
            }
            TokenTree::Punct(punct) if punct.as_char() == '$' => {
                index = skip_macro_var(&trees, index);
            }
            TokenTree::Ident(ident) if is_entry_header(trees.get(index + 1)) => {
                out.insert(ident.to_string());
                index = skip_to_body_end(&trees, index + 1);
            }
            _ => {
                index += 1;
            }
        }
    }
}

fn skip_macro_var(trees: &[TokenTree], start: usize) -> usize {
    let mut next = start + 1;
    if let Some(TokenTree::Group(_)) = trees.get(next) {
        next += 1;
        if matches!(trees.get(next), Some(TokenTree::Punct(p)) if matches!(p.as_char(), '*' | '+' | '?'))
        {
            next += 1;
        }
    } else if matches!(trees.get(next), Some(TokenTree::Ident(_))) {
        next += 1;
    }
    next
}

fn is_entry_header(next: Option<&TokenTree>) -> bool {
    matches!(next, Some(TokenTree::Group(_)))
}

fn skip_to_body_end(trees: &[TokenTree], start: usize) -> usize {
    let mut index = start;
    while let Some(tree) = trees.get(index) {
        if let TokenTree::Group(group) = tree
            && group.delimiter() == Delimiter::Brace
        {
            return index + 1;
        }
        index += 1;
    }
    index
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out)?;
        } else if path.extension().and_then(OsStr::to_str) == Some("rs") {
            out.push(path);
        }
    }
    Ok(())
}

#[derive(Default)]
struct SrcIncludeVisitor {
    lines: BTreeSet<usize>,
}

impl<'ast> Visit<'ast> for SrcIncludeVisitor {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "include")
            && stream_points_to_src(&mac.tokens)
        {
            self.lines.insert(mac.path.span().start().line);
        }
        scan_macro_stream_for_src_includes(&mac.tokens, &mut self.lines);
        visit::visit_macro(self, mac);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        check_attr_for_src_path(attr, &mut self.lines);
        visit::visit_attribute(self, attr);
    }
}

fn check_attr_for_src_path(attr: &Attribute, lines: &mut BTreeSet<usize>) {
    if attr.path().is_ident("path") {
        let mut literals = Vec::new();
        collect_lit_strs(&attr.meta.to_token_stream(), &mut literals);
        if literals_point_to_src(&literals) {
            lines.insert(attr.path().span().start().line);
        }
        return;
    }
    if attr.path().is_ident("cfg_attr")
        && let Ok(nested) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
    {
        for meta in nested.iter().skip(1) {
            check_nested_meta_for_src_path(meta, lines);
        }
    }
}

fn check_nested_meta_for_src_path(meta: &Meta, lines: &mut BTreeSet<usize>) {
    if meta.path().is_ident("path") {
        let mut literals = Vec::new();
        collect_lit_strs(&meta.to_token_stream(), &mut literals);
        if literals_point_to_src(&literals) {
            lines.insert(meta.path().span().start().line);
        }
        return;
    }
    if let Meta::List(list) = meta
        && list.path.is_ident("cfg_attr")
        && let Ok(nested) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
    {
        for inner in nested.iter().skip(1) {
            check_nested_meta_for_src_path(inner, lines);
        }
    }
}

fn scan_macro_stream_for_src_includes(stream: &TokenStream, lines: &mut BTreeSet<usize>) {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let mut index = 0;
    while let Some(tree) = trees.get(index) {
        if let TokenTree::Ident(ident) = tree
            && ident == "include"
            && matches!(trees.get(index + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            && let Some(TokenTree::Group(group)) = trees.get(index + 2)
        {
            if stream_points_to_src(&group.stream()) {
                lines.insert(ident.span().start().line);
            }
            scan_macro_stream_for_src_includes(&group.stream(), lines);
            index += 3;
            continue;
        }
        if let TokenTree::Group(group) = tree {
            scan_macro_stream_for_src_includes(&group.stream(), lines);
        }
        index += 1;
    }
}

fn stream_points_to_src(stream: &TokenStream) -> bool {
    let mut literals = Vec::new();
    collect_lit_strs(stream, &mut literals);
    literals_point_to_src(&literals)
}

fn collect_lit_strs(stream: &TokenStream, out: &mut Vec<String>) {
    for tree in stream.clone() {
        match tree {
            TokenTree::Literal(lit) => {
                let ts: TokenStream = TokenTree::Literal(lit).into();
                if let Ok(parsed) = parse2::<LitStr>(ts) {
                    out.push(parsed.value());
                }
            }
            TokenTree::Group(group) => collect_lit_strs(&group.stream(), out),
            _ => {}
        }
    }
}

fn literals_point_to_src(literals: &[String]) -> bool {
    if literals
        .iter()
        .any(|lit| path_points_to_src(&normalize_rel(lit)))
    {
        return true;
    }
    let joined = literals.concat();
    path_points_to_src(&normalize_rel(&joined))
}

fn path_points_to_src(normalized: &str) -> bool {
    let trimmed = normalized.trim();
    trimmed == "src"
        || trimmed == "../src"
        || trimmed.starts_with("src/")
        || trimmed.ends_with("/src")
        || trimmed.contains("/src/")
}

fn collect_file_src_includes(content: &str) -> BTreeSet<usize> {
    if let Ok(file) = parse_file(content) {
        let mut visitor = SrcIncludeVisitor::default();
        visitor.visit_file(&file);
        return visitor.lines;
    }
    let mut lines = BTreeSet::new();
    if let Ok(stream) = syn::parse_str::<TokenStream>(content) {
        scan_macro_stream_for_src_includes(&stream, &mut lines);
    }
    lines
}

fn check_bench_src_includes(
    workspace_root: &Path,
    cfg: &DspKernelRoutesThreshold,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let bench_root = workspace_root.join(&cfg.bench_dir);
    let mut files = Vec::new();
    collect_rs_files(&bench_root, &mut files)?;
    files.sort();

    for path in files {
        let rel = normalize_rel(&relative_to(workspace_root, &path).to_string_lossy());
        let content = fs::read_to_string(&path)?;
        for line in collect_file_src_includes(&content) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{rel}:{line}"),
                "benchmark includes `src/` directly instead of measuring `kithara_dsp::routes`",
            ));
        }
    }
    Ok(())
}

#[derive(Clone)]
enum CfgPredicate {
    Bool(bool),
    Atom(String),
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
}

impl Parse for CfgPredicate {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(LitBool) {
            return Ok(Self::Bool(input.parse::<LitBool>()?.value));
        }
        let key: Ident = input.parse()?;
        if input.peek(syn::token::Paren) {
            let content;
            parenthesized!(content in input);
            let args: Vec<_> = Punctuated::<Self, Token![,]>::parse_terminated(&content)?
                .into_iter()
                .collect();
            return match key.to_string().as_str() {
                "all" => Ok(Self::All(args)),
                "any" => Ok(Self::Any(args)),
                "not" => match <[Self; 1]>::try_from(args) {
                    Ok([inner]) => Ok(Self::Not(Box::new(inner))),
                    Err(_) => Err(syn::Error::new(key.span(), "expected one arg in `not`")),
                },
                _ => Err(syn::Error::new(key.span(), "unsupported cfg predicate")),
            };
        }
        if input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            let value: LitStr = input.parse()?;
            return Ok(Self::Atom(format!("{key}={}", value.value())));
        }
        Ok(Self::Atom(key.to_string()))
    }
}

impl CfgPredicate {
    fn eval_opt(&self, mask: Option<(&[String], usize)>, test_build: Option<bool>) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            Self::Atom(a) if a == "test" && test_build.is_some() => test_build,
            Self::Atom(a) => mask.map(|(atoms, bits)| {
                atoms
                    .iter()
                    .position(|k| k == a)
                    .is_some_and(|idx| (bits >> idx) & 1 == 1)
            }),
            Self::Not(inner) => inner.eval_opt(mask, test_build).map(|v| !v),
            Self::All(items) | Self::Any(items) => {
                let short = matches!(self, Self::Any(_));
                let mut all_known = true;
                for item in items {
                    match item.eval_opt(mask, test_build) {
                        Some(b) if b == short => return Some(short),
                        Some(_) => {}
                        None => all_known = false,
                    }
                }
                all_known.then_some(!short)
            }
        }
    }

    fn collect_atoms(&self, test_build: Option<bool>, out: &mut BTreeSet<String>) {
        if self.eval_opt(None, test_build).is_some() {
            return;
        }
        match self {
            Self::Bool(_) => {}
            Self::Atom(atom) => {
                out.insert(atom.clone());
            }
            Self::Not(inner) => inner.collect_atoms(test_build, out),
            Self::All(items) | Self::Any(items) => {
                for item in items {
                    item.collect_atoms(test_build, out);
                }
            }
        }
    }
}

fn assignment_is_consistent(atoms: &[String], mask: usize) -> bool {
    const SINGLE: [&str; 7] = [
        "target_arch",
        "target_os",
        "target_env",
        "target_abi",
        "target_endian",
        "target_pointer_width",
        "target_vendor",
    ];
    let mut seen = BTreeSet::new();
    atoms.iter().enumerate().all(|(idx, atom)| {
        (mask >> idx) & 1 == 0
            || atom
                .split_once('=')
                .filter(|(k, _)| SINGLE.contains(k))
                .is_none_or(|(key, _)| seen.insert(key))
    })
}

fn meta_to_cfg_predicate(meta: &Meta) -> Option<CfgPredicate> {
    let Meta::List(list) = meta else {
        return None;
    };
    if list.path.is_ident("cfg") {
        return parse2(list.tokens.clone()).ok();
    }
    if !list.path.is_ident("cfg_attr") {
        return None;
    }
    let (cond, attrs) = (|input: ParseStream<'_>| {
        let cond: CfgPredicate = input.parse()?;
        let _: Token![,] = input.parse()?;
        let attrs = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        Ok((cond, attrs))
    })
    .parse2(list.tokens.clone())
    .ok()?;
    let nested: Vec<_> = attrs.iter().filter_map(meta_to_cfg_predicate).collect();
    (!nested.is_empty()).then(|| {
        CfgPredicate::Any(vec![
            CfgPredicate::Not(Box::new(cond)),
            CfgPredicate::All(nested),
        ])
    })
}

fn extract_cfg_predicates(attrs: &[Attribute]) -> Vec<CfgPredicate> {
    attrs
        .iter()
        .filter_map(|attr| meta_to_cfg_predicate(&attr.meta))
        .collect()
}

fn combined_cfgs(inherited: &[CfgPredicate], attrs: &[Attribute]) -> Vec<CfgPredicate> {
    let mut out = inherited.to_vec();
    out.extend(extract_cfg_predicates(attrs));
    out
}

fn cfg_is_satisfiable(predicates: &[CfgPredicate], test_build: Option<bool>) -> bool {
    if predicates.is_empty() {
        return true;
    }
    let root = CfgPredicate::All(predicates.to_vec());
    if let Some(known) = root.eval_opt(None, test_build) {
        return known;
    }
    let mut atom_set = BTreeSet::new();
    root.collect_atoms(test_build, &mut atom_set);
    let atoms: Vec<String> = atom_set.into_iter().collect();
    atoms.len() > 10
        || (0_usize..(1_usize << atoms.len())).any(|mask| {
            assignment_is_consistent(&atoms, mask)
                && root.eval_opt(Some((&atoms, mask)), test_build) == Some(true)
        })
}

fn stmt_attrs(stmt: &Stmt) -> &[Attribute] {
    match stmt {
        Stmt::Local(local) => &local.attrs,
        Stmt::Item(item) => item_attrs(item),
        Stmt::Macro(mac) => &mac.attrs,
        Stmt::Expr(_, _) => &[],
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Block(e) => &e.attrs,
        Expr::Call(e) => &e.attrs,
        Expr::MethodCall(e) => &e.attrs,
        Expr::Macro(e) => &e.attrs,
        Expr::If(e) => &e.attrs,
        Expr::Match(e) => &e.attrs,
        Expr::ForLoop(e) => &e.attrs,
        Expr::While(e) => &e.attrs,
        Expr::Loop(e) => &e.attrs,
        Expr::Closure(e) => &e.attrs,
        Expr::Tuple(e) => &e.attrs,
        Expr::Array(e) => &e.attrs,
        Expr::Path(e) => &e.attrs,
        Expr::Assign(e) => &e.attrs,
        Expr::Return(e) => &e.attrs,
        Expr::Unsafe(e) => &e.attrs,
        Expr::Async(e) => &e.attrs,
        Expr::Let(e) => &e.attrs,
        Expr::Paren(e) => &e.attrs,
        Expr::Group(e) => &e.attrs,
        _ => &[],
    }
}

#[derive(Default)]
struct SymbolNode {
    route_calls: BTreeSet<String>,
    refs: BTreeSet<String>,
    local_children: BTreeMap<String, usize>,
}

#[derive(Default)]
struct CallGraph {
    nodes: Vec<SymbolNode>,
    by_name: BTreeMap<String, Vec<usize>>,
}

impl CallGraph {
    fn new_node(&mut self) -> usize {
        let id = self.nodes.len();
        self.nodes.push(SymbolNode::default());
        id
    }

    fn register_named_node(&mut self, name: String) -> usize {
        let id = self.new_node();
        self.by_name.entry(name).or_default().push(id);
        id
    }

    fn visitor(
        &mut self,
        current: usize,
        cfgs: &[CfgPredicate],
        test_build: Option<bool>,
    ) -> BodyVisitor<'_> {
        BodyVisitor {
            graph: self,
            current,
            cfgs: cfgs.to_vec(),
            test_build,
        }
    }

    fn reachable_routes(&self, roots: &[usize]) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut queue: VecDeque<usize> = roots.iter().copied().collect();
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            out.extend(node.route_calls.iter().cloned());
            for name in &node.refs {
                if let Some(&child_id) = node.local_children.get(name) {
                    queue.push_back(child_id);
                }
                if let Some(targets) = self.by_name.get(name) {
                    for &target_id in targets {
                        queue.push_back(target_id);
                    }
                }
            }
        }
        out
    }
}

struct BodyVisitor<'a> {
    graph: &'a mut CallGraph,
    current: usize,
    cfgs: Vec<CfgPredicate>,
    test_build: Option<bool>,
}

impl<'ast> Visit<'ast> for BodyVisitor<'_> {
    fn visit_expr(&mut self, expr: &'ast Expr) {
        self.with_attrs(expr_attrs(expr), |this| visit::visit_expr(this, expr));
    }

    fn visit_arm(&mut self, arm: &'ast Arm) {
        self.with_attrs(&arm.attrs, |this| visit::visit_arm(this, arm));
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if call.args.is_empty()
            && let Expr::Path(expr_path) = &*call.func
            && let Some(route) = route_name_from_path(&expr_path.path)
        {
            self.graph.nodes[self.current].route_calls.insert(route);
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_path(&mut self, expr_path: &'ast ExprPath) {
        if let Some(last) = expr_path.path.segments.last() {
            self.graph.nodes[self.current]
                .refs
                .insert(last.ident.to_string());
        }
        visit::visit_expr_path(self, expr_path);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.graph.nodes[self.current]
            .refs
            .insert(call.method.to_string());
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        scan_token_stream_calls(&mac.tokens, &mut self.graph.nodes[self.current]);
        visit::visit_macro(self, mac);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        self.with_attrs(stmt_attrs(stmt), |this| {
            if let Stmt::Item(item) = stmt {
                this.visit_local_item(item);
            } else {
                visit::visit_stmt(this, stmt);
            }
        });
    }
}

impl BodyVisitor<'_> {
    fn with_attrs(&mut self, attrs: &[Attribute], f: impl FnOnce(&mut Self)) {
        let saved = self.cfgs.len();
        self.cfgs.extend(extract_cfg_predicates(attrs));
        if cfg_is_satisfiable(&self.cfgs, self.test_build) {
            f(self);
        }
        self.cfgs.truncate(saved);
    }

    fn with_local_child(&mut self, ident: &Ident, f: impl FnOnce(&mut Self)) {
        let child_id = self.graph.new_node();
        self.graph.nodes[self.current]
            .local_children
            .insert(ident.to_string(), child_id);
        let prev = self.current;
        self.current = child_id;
        f(self);
        self.current = prev;
    }

    fn visit_local_item(&mut self, item: &Item) {
        match item {
            Item::Fn(f) => self.with_local_child(&f.sig.ident, |this| this.visit_block(&f.block)),
            Item::Const(c) => self.with_local_child(&c.ident, |this| this.visit_expr(&c.expr)),
            Item::Static(s) => self.with_local_child(&s.ident, |this| this.visit_expr(&s.expr)),
            _ => {}
        }
    }
}

fn route_name_from_path(path: &SynPath) -> Option<String> {
    let mut segments = path.segments.iter().rev();
    let last = segments.next()?;
    let route = segments.next()?;
    (last.ident == "routes").then(|| route.ident.to_string())
}

fn scan_token_stream_calls(stream: &TokenStream, node: &mut SymbolNode) {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let mut index = 0;
    while let Some(tree) = trees.get(index) {
        if let TokenTree::Ident(route) = tree
            && matches!(trees.get(index + 1), Some(TokenTree::Punct(p)) if p.as_char() == ':')
            && matches!(trees.get(index + 2), Some(TokenTree::Punct(p)) if p.as_char() == ':')
            && matches!(trees.get(index + 3), Some(TokenTree::Ident(r)) if r == "routes")
            && let Some(TokenTree::Group(group)) = trees.get(index + 4)
            && group.delimiter() == Delimiter::Parenthesis
            && group.stream().is_empty()
        {
            node.route_calls.insert(route.to_string());
        }
        match tree {
            TokenTree::Ident(ident) => {
                node.refs.insert(ident.to_string());
            }
            TokenTree::Group(group) => scan_token_stream_calls(&group.stream(), node),
            _ => {}
        }
        index += 1;
    }
}

fn is_test_entrypoint(attrs: &[Attribute]) -> bool {
    attrs_have_test_marker(attrs)
        || attrs.iter().any(|attr| {
            attr.path().segments.last().is_some_and(|segment| {
                matches!(
                    segment.ident.to_string().as_str(),
                    "rstest" | "wasm_bindgen_test"
                )
            })
        })
}

fn record_test_attr_refs(attrs: &[Attribute], node: &mut SymbolNode) {
    for attr in attrs {
        let skip = attr.path().segments.last().is_some_and(|segment| {
            matches!(
                segment.ident.to_string().as_str(),
                "cfg"
                    | "cfg_attr"
                    | "doc"
                    | "allow"
                    | "expect"
                    | "warn"
                    | "deny"
                    | "forbid"
                    | "ignore"
                    | "should_panic"
                    | "inline"
                    | "must_use"
            )
        });
        if skip {
            continue;
        }
        if let Meta::List(list) = &attr.meta {
            collect_ident_tokens(&list.tokens, &mut node.refs);
        }
    }
}

fn collect_ident_tokens(stream: &TokenStream, out: &mut BTreeSet<String>) {
    for tree in stream.clone() {
        match tree {
            TokenTree::Ident(ident) => {
                out.insert(ident.to_string());
            }
            TokenTree::Group(group) => collect_ident_tokens(&group.stream(), out),
            _ => {}
        }
    }
}

fn register_parity_items(
    items: &[Item],
    in_test_ctx: bool,
    inherited_cfgs: &[CfgPredicate],
    graph: &mut CallGraph,
    roots: &mut Vec<usize>,
) {
    for item in items {
        let cfgs = combined_cfgs(inherited_cfgs, item_attrs(item));
        if !cfg_is_satisfiable(&cfgs, Some(true)) {
            continue;
        }
        let child_ctx = in_test_ctx || item_is_test_only(item);
        match item {
            Item::Mod(item_mod) => {
                if let Some((_, inner)) = &item_mod.content {
                    register_parity_items(inner, child_ctx, &cfgs, graph, roots);
                }
            }
            Item::Fn(function) => {
                if !child_ctx {
                    continue;
                }
                let node_id = graph.register_named_node(function.sig.ident.to_string());
                graph
                    .visitor(node_id, &cfgs, Some(true))
                    .visit_block(&function.block);
                if is_test_entrypoint(&function.attrs) {
                    record_test_attr_refs(&function.attrs, &mut graph.nodes[node_id]);
                    roots.push(node_id);
                }
            }
            Item::Impl(item_impl) => {
                register_parity_impl_items(item_impl, child_ctx, &cfgs, graph, roots);
            }
            Item::Const(constant) if child_ctx => {
                let node_id = graph.register_named_node(constant.ident.to_string());
                graph
                    .visitor(node_id, &cfgs, Some(true))
                    .visit_expr(&constant.expr);
            }
            Item::Static(static_item) if child_ctx => {
                let node_id = graph.register_named_node(static_item.ident.to_string());
                graph
                    .visitor(node_id, &cfgs, Some(true))
                    .visit_expr(&static_item.expr);
            }
            _ => {}
        }
    }
}

fn register_parity_impl_items(
    item_impl: &syn::ItemImpl,
    in_test_ctx: bool,
    inherited_cfgs: &[CfgPredicate],
    graph: &mut CallGraph,
    roots: &mut Vec<usize>,
) {
    for member in &item_impl.items {
        let attrs = match member {
            ImplItem::Fn(method) => &method.attrs,
            ImplItem::Const(constant) => &constant.attrs,
            _ => continue,
        };
        let cfgs = combined_cfgs(inherited_cfgs, attrs);
        if !cfg_is_satisfiable(&cfgs, Some(true)) {
            continue;
        }
        match member {
            ImplItem::Fn(method)
                if in_test_ctx || attrs_are_test_only(attrs) || attrs_have_test_marker(attrs) =>
            {
                let node_id = graph.register_named_node(method.sig.ident.to_string());
                graph
                    .visitor(node_id, &cfgs, Some(true))
                    .visit_block(&method.block);
                if is_test_entrypoint(attrs) {
                    record_test_attr_refs(attrs, &mut graph.nodes[node_id]);
                    roots.push(node_id);
                }
            }
            ImplItem::Const(constant) if in_test_ctx || attrs_are_test_only(attrs) => {
                let node_id = graph.register_named_node(constant.ident.to_string());
                graph
                    .visitor(node_id, &cfgs, Some(true))
                    .visit_expr(&constant.expr);
            }
            _ => {}
        }
    }
}

fn check_parity_coverage(
    workspace_root: &Path,
    cfg: &DspKernelRoutesThreshold,
    table_rel: &str,
    routes: &BTreeSet<String>,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let route_dir = normalize_rel(&cfg.route_dir);
    let src_dir = workspace_root.join(&cfg.crate_src_dir);
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files)?;
    if let Some(crate_root) = src_dir.parent() {
        collect_rs_files(&crate_root.join("tests"), &mut files)?;
    }

    let mut graph = CallGraph::default();
    let mut roots = Vec::new();
    for path in files {
        let rel = normalize_rel(&relative_to(workspace_root, &path).to_string_lossy());
        if rel.starts_with(route_dir.as_str()) {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        let Ok(file) = parse_file(&content) else {
            continue;
        };
        let file_cfgs = extract_cfg_predicates(&file.attrs);
        if !cfg_is_satisfiable(&file_cfgs, Some(true)) {
            continue;
        }
        let file_in_test = is_test_file(&rel) || attrs_are_test_only(&file.attrs);
        register_parity_items(
            &file.items,
            file_in_test,
            &file_cfgs,
            &mut graph,
            &mut roots,
        );
    }

    let tested = graph.reachable_routes(&roots);
    for route in routes {
        if !tested.contains(route) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{table_rel}:{route}"),
                format!("routed kernel `{route}` has no parity test calling `{route}::routes()`"),
            ));
        }
    }
    Ok(())
}

fn bench_target_roots(bench_root: &Path) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    collect_rs_files(bench_root, &mut all)?;
    all.sort();
    Ok(all
        .into_iter()
        .filter(|path| {
            let direct_file = path.parent() == Some(bench_root);
            let sub_main = path.file_name() == Some(OsStr::new("main.rs"))
                && path.parent().and_then(Path::parent) == Some(bench_root);
            direct_file || sub_main
        })
        .collect())
}

fn inside_bench_root(candidate: &Path, bench_root: &Path) -> Option<PathBuf> {
    if !candidate.is_file() {
        return None;
    }
    let canon_root = bench_root.canonicalize().ok()?;
    let canon_target = candidate.canonicalize().ok()?;
    canon_target
        .starts_with(&canon_root)
        .then_some(canon_target)
}

struct BenchFileRefCollector<'a> {
    base_file: &'a Path,
    bench_root: &'a Path,
    next_files: Vec<PathBuf>,
}

impl<'ast> Visit<'ast> for BenchFileRefCollector<'_> {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "include")
            && let Ok(lit) = parse2::<LitStr>(mac.tokens.clone())
            && let Some(parent) = self.base_file.parent()
            && let Some(resolved) = inside_bench_root(&parent.join(lit.value()), self.bench_root)
        {
            self.next_files.push(resolved);
        }
        visit::visit_macro(self, mac);
    }

    fn visit_item_mod(&mut self, item_mod: &'ast syn::ItemMod) {
        if item_mod.content.is_none()
            && let Some(resolved) = resolve_bench_mod(self.base_file, self.bench_root, item_mod)
        {
            self.next_files.push(resolved);
        }
        visit::visit_item_mod(self, item_mod);
    }
}

fn resolve_bench_mod(
    base_file: &Path,
    bench_root: &Path,
    item_mod: &syn::ItemMod,
) -> Option<PathBuf> {
    let parent = base_file.parent()?;
    for attr in &item_mod.attrs {
        if attr.path().is_ident("path")
            && let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(expr_lit) = &nv.value
            && let syn::Lit::Str(lit) = &expr_lit.lit
        {
            return inside_bench_root(&parent.join(lit.value()), bench_root);
        }
    }
    let name = item_mod.ident.to_string();
    let stem = base_file.file_stem()?.to_str()?;
    let candidates = [
        parent.join(format!("{name}.rs")),
        parent.join(&name).join("mod.rs"),
        parent.join(stem).join(format!("{name}.rs")),
        parent.join(stem).join(&name).join("mod.rs"),
    ];
    candidates
        .into_iter()
        .find_map(|candidate| inside_bench_root(&candidate, bench_root))
}

fn collect_bench_target_files(entry: &Path, bench_root: &Path) -> Result<Vec<syn::File>> {
    let Some(start) = inside_bench_root(entry, bench_root) else {
        return Ok(Vec::new());
    };
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::from([start]);
    let mut files = Vec::new();
    while let Some(path) = queue.pop_front() {
        if !visited.insert(path.clone()) {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        let Ok(parsed) = parse_file(&content) else {
            continue;
        };
        let mut collector = BenchFileRefCollector {
            base_file: &path,
            bench_root,
            next_files: Vec::new(),
        };
        collector.visit_file(&parsed);
        for next in collector.next_files {
            if !visited.contains(&next) {
                queue.push_back(next);
            }
        }
        files.push(parsed);
    }
    Ok(files)
}

#[derive(Default)]
struct BenchRegistry {
    graph: CallGraph,
    roots: Vec<usize>,
    root_names: BTreeSet<String>,
    criterion_groups: BTreeMap<String, Vec<String>>,
    criterion_mains: Vec<String>,
    metabench_defs: BTreeMap<String, Vec<String>>,
    metabench_ids: Vec<String>,
}

impl BenchRegistry {
    fn register_items(&mut self, items: &[Item], inherited_cfgs: &[CfgPredicate]) {
        for item in items {
            let cfgs = combined_cfgs(inherited_cfgs, item_attrs(item));
            if !cfg_is_satisfiable(&cfgs, None) {
                continue;
            }
            match item {
                Item::Mod(item_mod) => {
                    if let Some((_, inner)) = &item_mod.content {
                        self.register_items(inner, &cfgs);
                    }
                }
                Item::Fn(function) => self.register_fn(function, &cfgs),
                Item::Impl(item_impl) => self.register_impl(item_impl, &cfgs),
                Item::Const(constant) => {
                    let id = self.graph.register_named_node(constant.ident.to_string());
                    self.graph
                        .visitor(id, &cfgs, None)
                        .visit_expr(&constant.expr);
                }
                Item::Static(static_item) => {
                    let id = self
                        .graph
                        .register_named_node(static_item.ident.to_string());
                    self.graph
                        .visitor(id, &cfgs, None)
                        .visit_expr(&static_item.expr);
                }
                Item::Macro(item_macro) => self.register_macro(&item_macro.mac),
                _ => {}
            }
        }
    }

    fn register_fn(&mut self, function: &syn::ItemFn, cfgs: &[CfgPredicate]) {
        let fn_name = function.sig.ident.to_string();
        let node_id = self.graph.register_named_node(fn_name.clone());
        self.graph
            .visitor(node_id, cfgs, None)
            .visit_block(&function.block);
        if fn_name == "main"
            || function
                .attrs
                .iter()
                .any(|attr| attr.path().is_ident("bench"))
        {
            self.roots.push(node_id);
        }
        for attr in &function.attrs {
            if attr
                .path()
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "benchmark")
                && let Meta::List(list) = &attr.meta
                && let Some((bench_id, mut targets)) = parse_metabench_attr(&list.tokens, &fn_name)
            {
                self.metabench_defs
                    .entry(bench_id)
                    .or_default()
                    .append(&mut targets);
            }
        }
    }

    fn register_impl(&mut self, item_impl: &syn::ItemImpl, inherited_cfgs: &[CfgPredicate]) {
        for member in &item_impl.items {
            let attrs = match member {
                ImplItem::Fn(method) => &method.attrs,
                ImplItem::Const(constant) => &constant.attrs,
                _ => continue,
            };
            let cfgs = combined_cfgs(inherited_cfgs, attrs);
            if !cfg_is_satisfiable(&cfgs, None) {
                continue;
            }
            match member {
                ImplItem::Fn(method) => {
                    let id = self.graph.register_named_node(method.sig.ident.to_string());
                    self.graph
                        .visitor(id, &cfgs, None)
                        .visit_block(&method.block);
                }
                ImplItem::Const(constant) => {
                    let id = self.graph.register_named_node(constant.ident.to_string());
                    self.graph
                        .visitor(id, &cfgs, None)
                        .visit_expr(&constant.expr);
                }
                _ => {}
            }
        }
    }

    fn register_macro(&mut self, mac: &syn::Macro) {
        let Some(last) = mac.path.segments.last() else {
            return;
        };
        let last_name = last.ident.to_string();
        if last_name == "criterion_group" {
            if let Some((group, mut targets)) = parse_criterion_group(&mac.tokens) {
                self.criterion_groups
                    .entry(group)
                    .or_default()
                    .append(&mut targets);
            }
        } else if last_name == "criterion_main" {
            self.criterion_mains
                .extend(parse_criterion_main(&mac.tokens));
        } else if last_name == "main"
            && mac
                .path
                .segments
                .iter()
                .any(|segment| segment.ident == "metabench")
        {
            parse_metabench_main(&mac.tokens, &mut self.root_names, &mut self.metabench_ids);
        }
    }

    fn resolve_roots(&mut self) -> Vec<usize> {
        for group in &self.criterion_mains {
            if let Some(targets) = self.criterion_groups.get(group) {
                self.root_names.extend(targets.iter().cloned());
            }
        }
        for bench_id in &self.metabench_ids {
            if let Some(targets) = self.metabench_defs.get(bench_id) {
                self.root_names.extend(targets.iter().cloned());
            }
        }
        for name in &self.root_names {
            if let Some(nodes) = self.graph.by_name.get(name) {
                self.roots.extend(nodes.iter().copied());
            }
        }
        self.roots.clone()
    }
}

fn split_top_level(stream: &TokenStream, separator: char) -> Vec<TokenStream> {
    let mut parts = Vec::new();
    let mut current = TokenStream::new();
    for tree in stream.clone() {
        if let TokenTree::Punct(ref p) = tree
            && p.as_char() == separator
        {
            if !current.is_empty() {
                parts.push(current);
                current = TokenStream::new();
            }
            continue;
        }
        current.extend(std::iter::once(tree));
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn last_path_ident(stream: &TokenStream) -> Option<String> {
    parse2::<SynPath>(stream.clone()).ok().and_then(|path| {
        path.segments
            .last()
            .map(|segment| segment.ident.to_string())
    })
}

fn parse_criterion_group(tokens: &TokenStream) -> Option<(String, Vec<String>)> {
    let has_eq = tokens
        .clone()
        .into_iter()
        .any(|tree| matches!(tree, TokenTree::Punct(p) if p.as_char() == '='));
    if !has_eq {
        let parsed = Punctuated::<SynPath, Token![,]>::parse_terminated
            .parse2(tokens.clone())
            .ok()?;
        let mut iter = parsed.iter();
        let group = iter.next()?.segments.last()?.ident.to_string();
        let targets = iter
            .filter_map(|path| path.segments.last().map(|s| s.ident.to_string()))
            .collect();
        return Some((group, targets));
    }
    let mut group = None;
    let mut targets = Vec::new();
    for clause in split_top_level(tokens, ';') {
        let trees: Vec<TokenTree> = clause.into_iter().collect();
        let [TokenTree::Ident(key), TokenTree::Punct(eq), rest @ ..] = trees.as_slice() else {
            continue;
        };
        if eq.as_char() != '=' {
            continue;
        }
        let rhs: TokenStream = rest.iter().cloned().collect();
        if key == "name" {
            group = last_path_ident(&rhs);
        } else if key == "targets" {
            for target in split_top_level(&rhs, ',') {
                if let Some(ident) = last_path_ident(&target) {
                    targets.push(ident);
                }
            }
        }
    }
    Some((group?, targets))
}

fn parse_criterion_main(tokens: &TokenStream) -> Vec<String> {
    Punctuated::<SynPath, Token![,]>::parse_terminated
        .parse2(tokens.clone())
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.segments.last().map(|s| s.ident.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_metabench_main(
    tokens: &TokenStream,
    root_names: &mut BTreeSet<String>,
    metabench_ids: &mut Vec<String>,
) {
    for clause in split_top_level(tokens, ',') {
        let trees: Vec<TokenTree> = clause.into_iter().collect();
        let [TokenTree::Ident(key), TokenTree::Punct(eq), rest @ ..] = trees.as_slice() else {
            continue;
        };
        if eq.as_char() != '=' {
            continue;
        }
        let rhs: TokenStream = rest.iter().cloned().collect();
        if key == "criterion" {
            if let Some(name) = last_path_ident(&rhs) {
                root_names.insert(name);
            }
        } else if key == "benchmarks"
            && let Some(TokenTree::Group(group)) = rest.first()
            && group.delimiter() == Delimiter::Bracket
            && let Ok(ids) =
                Punctuated::<SynPath, Token![,]>::parse_terminated.parse2(group.stream())
        {
            for path in ids {
                if let Some(last) = path.segments.last() {
                    metabench_ids.push(last.ident.to_string());
                }
            }
        }
    }
}

fn parse_metabench_attr(tokens: &TokenStream, fn_name: &str) -> Option<(String, Vec<String>)> {
    let clauses = split_top_level(tokens, ',');
    let bench_id = clauses.first().and_then(last_path_ident)?;
    let mut targets = vec![fn_name.to_owned()];
    for clause in clauses.iter().skip(1) {
        let trees: Vec<TokenTree> = clause.clone().into_iter().collect();
        let [TokenTree::Ident(_key), TokenTree::Punct(eq), rest @ ..] = trees.as_slice() else {
            continue;
        };
        if eq.as_char() != '=' {
            continue;
        }
        let rhs: TokenStream = rest.iter().cloned().collect();
        if let Some(name) = last_path_ident(&rhs) {
            targets.push(name);
        }
    }
    Some((bench_id, targets))
}

fn check_bench_coverage(
    workspace_root: &Path,
    cfg: &DspKernelRoutesThreshold,
    table_rel: &str,
    routes: &BTreeSet<String>,
    violations: &mut Vec<Violation>,
) -> Result<()> {
    let bench_root = workspace_root.join(&cfg.bench_dir);
    let mut benched = BTreeSet::new();
    for entry in bench_target_roots(&bench_root)? {
        let files = collect_bench_target_files(&entry, &bench_root)?;
        let mut registry = BenchRegistry::default();
        for file in &files {
            let file_cfgs = extract_cfg_predicates(&file.attrs);
            if cfg_is_satisfiable(&file_cfgs, None) {
                registry.register_items(&file.items, &file_cfgs);
            }
        }
        let roots = registry.resolve_roots();
        benched.extend(registry.graph.reachable_routes(&roots));
    }

    for route in routes {
        if !benched.contains(route) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{table_rel}:{route}"),
                format!("routed kernel `{route}` has no benchmark row calling `{route}::routes()`"),
            ));
        }
    }
    Ok(())
}

fn is_test_file(rel: &str) -> bool {
    rel.ends_with("/tests.rs") || rel.contains("/tests/") || rel.starts_with("tests/")
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use anyhow::Result;
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use tempfile::tempdir;

    use super::DspKernelRoutes;
    use crate::{
        checks::{Check, Context},
        config::{ArchConfig, DspKernelRoutesThreshold},
    };

    fn fixture_config() -> ArchConfig {
        let mut config = ArchConfig::default();
        config.thresholds.dsp_kernel_routes = DspKernelRoutesThreshold {
            enabled: true,
            crate_src_dir: "crates/dsp/src/".to_owned(),
            route_dir: "crates/dsp/src/route/".to_owned(),
            route_table: "crates/dsp/src/route/table.rs".to_owned(),
            bench_dir: "crates/dsp/benches/".to_owned(),
            selection_patterns: vec![
                "Level::new".to_owned(),
                "Level::fallback".to_owned(),
                "dispatch!".to_owned(),
                "platform::".to_owned(),
                "as platform".to_owned(),
            ],
        };
        config
    }

    const TABLE_RS: &str = r#"
macro_rules! vector_routes {
    ($($mode:tt)*) => {
        crate::route::routes! { $($mode)*
            ramp(out: &mut [f32]) -> usize {
                simd: crate::ramp_kernel;
                entry: crate::ramp;
                targets: [Simd, Simd, Simd];
            }
        }
    };
}

macro_rules! dispatch_routes {
    ($($mode:tt)*) => {
        crate::route::dispatch_routes! { $($mode)*
            first_quiet[P: AsRef<[f32]>](planes: &[P]) -> usize
            => (planes: &[&[f32]]) -> usize {
                simd: crate::quiet_kernel;
                entry: crate::first_quiet::<&[f32]>;
                targets: [Simd, Simd, Simd];
            }
        }
    };
}

mod spectrum_items {
    macro_rules! spectrum_stateful {
        ($($mode:tt)*) => {
            crate::route::type_routes! { $($mode)*
                fft_dft {
                    runner: crate::FftRunner;
                    kernel: fn(&mut crate::FftRunner) -> ();
                    entry: crate::FftRunner::run_entry;
                    targets: [Platform, Simd, Simd];
                }
            }
        };
    }
}
"#;

    fn write_workspace(
        root: &std::path::Path,
        extra_prod: &str,
        test_body: &str,
        bench_body: &str,
    ) -> Result<()> {
        for dir in ["crates/dsp/src/route", "crates/dsp/benches"] {
            fs::create_dir_all(root.join(dir))?;
        }
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/dsp\"]\nresolver=\"2\"\n",
        )?;
        fs::write(
            root.join("crates/dsp/Cargo.toml"),
            "[package]\nname=\"dsp\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
        )?;
        fs::write(root.join("crates/dsp/src/route/table.rs"), TABLE_RS)?;
        fs::write(
            root.join("crates/dsp/src/lib.rs"),
            format!(
                "pub mod route;\n{extra_prod}\n#[cfg(test)]\nmod tests {{\n    fn allow_fallback() {{ let _ = Level::fallback(); }}\n    {test_body}\n}}\n"
            ),
        )?;
        fs::write(
            root.join("crates/dsp/benches/kernels.rs"),
            format!("{bench_body}\n"),
        )?;
        Ok(())
    }

    fn run_check(root: &std::path::Path) -> Result<Vec<String>> {
        run_check_with_scope(root, &Scope::default())
    }

    fn run_check_with_scope(root: &std::path::Path, scope: &Scope) -> Result<Vec<String>> {
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .exec()?;
        let config = fixture_config();
        let ctx = Context::new(&config, &metadata, root, scope);
        Ok(DspKernelRoutes
            .run(&ctx)?
            .into_iter()
            .map(|v| format!("{} :: {}", v.key, v.message))
            .collect())
    }

    #[test]
    fn clean_fixture_passes_all_subchecks() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn ok() {}",
            r#"
            fn quiet_rows() { let _ = table::first_quiet::routes(); }
            #[kithara::test]
            #[case::routed(quiet_rows)]
            fn parity(#[case] rows: fn()) {
                rows();
                let _ = (table::ramp::routes(), table::fft_dft::routes());
            }
            "#,
            r#"
            fn bench_rows(c: &mut Criterion) {
                let _ = (
                    dsp::routes::ramp::routes(),
                    dsp::routes::first_quiet::routes(),
                    dsp::routes::fft_dft::routes(),
                );
            }
            criterion_group!(benches, bench_rows);
            criterion_main!(benches);
            "#,
        )?;
        assert!(run_check(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn metabench_and_sibling_includes_satisfy_bench_coverage() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn ok() {}",
            r#"
            #[test]
            fn parity() {
                let _ = (
                    table::ramp::routes(),
                    table::first_quiet::routes(),
                    table::fft_dft::routes(),
                );
            }
            "#,
            r#"
            include!("suite.rs");
            fn prepare_fft() { let _ = dsp::routes::fft_dft::routes(); }
            #[metabench::benchmark(BENCH_FFT, "fft", "case", gungraun_setup = prepare_fft)]
            #[bench::n256(256)]
            fn run_fft() {}
            metabench::main!(criterion = criterion_benches, benchmarks = [BENCH_FFT]);
            "#,
        )?;
        fs::write(
            dir.path().join("crates/dsp/benches/suite.rs"),
            r#"
            fn criterion_benches(c: &mut Criterion) {
                let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes());
            }
            "#,
        )?;
        let report = run_check(dir.path())?;
        assert!(report.is_empty(), "{report:?}");
        Ok(())
    }

    #[test]
    fn catches_out_of_table_selection_and_missing_parity_and_bench_and_src_includes() -> Result<()>
    {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn bad() { let _ = Level::new(); }",
            "#[test]\nfn parity() { let _ = table::ramp::routes(); }",
            "include!(\"../src/internal.rs\");\nfn bench_rows() { let _ = dsp::routes::ramp::routes(); }\ncriterion_group!(benches, bench_rows);\ncriterion_main!(benches);",
        )?;
        let report = run_check(dir.path())?.join("\n");
        assert!(report.contains("crates/dsp/src/lib.rs:2"), "{report}");
        assert!(
            report.contains("first_quiet` has no parity test"),
            "{report}"
        );
        assert!(report.contains("fft_dft` has no parity test"), "{report}");
        assert!(
            report.contains("first_quiet` has no benchmark row"),
            "{report}"
        );
        assert!(report.contains("fft_dft` has no benchmark row"), "{report}");
        assert!(
            report.contains("crates/dsp/benches/kernels.rs:1"),
            "{report}"
        );
        Ok(())
    }

    #[test]
    fn missing_route_table_emits_violation_instead_of_failing_open() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(dir.path(), "pub fn ok() {}", "", "")?;
        fs::remove_file(dir.path().join("crates/dsp/src/route/table.rs"))?;

        let full_report = run_check(dir.path())?.join("\n");
        assert!(
            full_report.contains("missing DSP route table"),
            "expected missing table violation under full scope: {full_report}"
        );

        let crate_scope = Scope::new(vec!["dsp".to_owned()], Vec::new());
        let scoped_report = run_check_with_scope(dir.path(), &crate_scope)?.join("\n");
        assert!(
            scoped_report.contains("missing DSP route table"),
            "expected missing table violation under crate scope: {scoped_report}"
        );

        let unrelated_scope = Scope::new(vec!["other".to_owned()], Vec::new());
        let unrelated_report = run_check_with_scope(dir.path(), &unrelated_scope)?;
        assert!(
            unrelated_report.is_empty(),
            "unrelated scope should stay empty: {unrelated_report:?}"
        );
        Ok(())
    }

    #[test]
    fn benches_only_scope_catches_src_includes_and_missing_benches_even_without_table() -> Result<()>
    {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn ok() {}",
            "#[test]\nfn only_ramp() { let _ = table::ramp::routes(); }",
            "include!(\"../src/internal.rs\");\nfn bench_rows() { let _ = dsp::routes::ramp::routes(); }\ncriterion_group!(benches, bench_rows);\ncriterion_main!(benches);",
        )?;

        let benches_scope = Scope::new(Vec::new(), vec![PathBuf::from("crates/dsp/benches")]);
        let with_table = run_check_with_scope(dir.path(), &benches_scope)?.join("\n");
        assert!(
            with_table.contains("crates/dsp/benches/kernels.rs:1"),
            "{with_table}"
        );
        assert!(
            with_table.contains("first_quiet` has no benchmark row"),
            "{with_table}"
        );
        assert!(!with_table.contains("has no parity test"), "{with_table}");

        fs::remove_file(dir.path().join("crates/dsp/src/route/table.rs"))?;
        let without_table = run_check_with_scope(dir.path(), &benches_scope)?.join("\n");
        assert!(
            without_table.contains("crates/dsp/benches/kernels.rs:1"),
            "benches scope must catch src include even without table: {without_table}"
        );
        assert!(
            without_table.contains("missing DSP route table"),
            "benches scope must report missing table: {without_table}"
        );
        Ok(())
    }

    #[test]
    fn cfg_not_test_and_any_test_production_selection_are_flagged() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            concat!(
                "#[cfg(not(test))]\n",
                "fn kernel() { let _ = Level::new(); }\n",
                "#[cfg(any(test, feature = \"routes\"))]\n",
                "fn gated() { let _ = Level::fallback(); }\n",
            ),
            "#[test]\nfn parity() { let _ = (table::ramp::routes(), table::first_quiet::routes(), table::fft_dft::routes()); }",
            "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);",
        )?;
        let report = run_check(dir.path())?.join("\n");
        assert!(report.contains("crates/dsp/src/lib.rs:3"), "{report}");
        assert!(report.contains("crates/dsp/src/lib.rs:5"), "{report}");
        assert!(!report.contains("allow_fallback"), "{report}");
        Ok(())
    }

    #[test]
    fn string_literals_and_uncalled_helpers_do_not_satisfy_coverage() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn ok() {}",
            r#"
            fn dead_helper() { let _ = table::first_quiet::routes(); }
            #[test]
            fn fake_parity() {
                fn nested_dead() { let _ = table::fft_dft::routes(); }
                let _ = "table::ramp::routes()";
                let _ = "table::first_quiet::routes()";
                let _ = "table::fft_dft::routes()";
            }
            "#,
            r#"
            fn dead_bench() { let _ = dsp::routes::ramp::routes(); }
            fn unlinked_group() { let _ = dsp::routes::first_quiet::routes(); }
            criterion_group!(orphan, unlinked_group);
            fn registered() {
                fn nested_dead() { let _ = dsp::routes::fft_dft::routes(); }
                let _ = "dsp::routes::ramp::routes()";
            }
            criterion_group!(benches, registered);
            criterion_main!(benches);
            "#,
        )?;
        let report = run_check(dir.path())?.join("\n");
        for route in ["ramp", "first_quiet", "fft_dft"] {
            assert!(
                report.contains(&format!("`{route}` has no parity test")),
                "expected missing parity for {route}: {report}"
            );
            assert!(
                report.contains(&format!("`{route}` has no benchmark row")),
                "expected missing bench for {route}: {report}"
            );
        }
        Ok(())
    }

    #[test]
    fn multiline_src_includes_and_path_attrs_are_caught() -> Result<()> {
        let dir = tempdir()?;
        write_workspace(
            dir.path(),
            "pub fn ok() {}",
            "#[test]\nfn parity() { let _ = (table::ramp::routes(), table::first_quiet::routes(), table::fft_dft::routes()); }",
            concat!(
                "include!(concat!(\n",
                "    env!(\"CARGO_MANIFEST_DIR\"),\n",
                "    \"/src/backend/portable.rs\"\n",
                "));\n",
                "#[path =\n",
                "    \"../src/internal.rs\"]\n",
                "mod internal;\n",
                "#[cfg_attr(\n",
                "    all(),\n",
                "    path = \"../src/other.rs\"\n",
                ")]\n",
                "mod other;\n",
                "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\n",
                "criterion_group!(benches, b);\n",
                "criterion_main!(benches);\n",
            ),
        )?;
        let report = run_check(dir.path())?.join("\n");
        assert!(
            report.contains("crates/dsp/benches/kernels.rs:1"),
            "{report}"
        );
        assert!(
            report.contains("crates/dsp/benches/kernels.rs:5"),
            "{report}"
        );
        assert!(
            report.contains("crates/dsp/benches/kernels.rs:10"),
            "{report}"
        );
        Ok(())
    }

    #[test]
    fn disabled_test_cfgs_do_not_satisfy_parity_coverage() -> Result<()> {
        let dir = tempdir()?;
        let bench_all = "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
        write_workspace(
            dir.path(),
            "#[cfg(not(test))]\n#[test]\nfn top() { let _ = table::ramp::routes(); }",
            concat!(
                "#[cfg(not(test))] #[test] fn f1() { let _ = table::ramp::routes(); }\n",
                "#[cfg(all(feature = \"routes\", not(test)))] #[test] fn f2() { let _ = table::ramp::routes(); }\n",
                "#[cfg(not(any(test, feature = \"routes\")))] #[test] fn f3() { let _ = table::first_quiet::routes(); }\n",
                "#[cfg(any())] #[test] fn f4() { let _ = table::first_quiet::routes(); }\n",
                "#[cfg(false)] #[test] fn f5() { let _ = table::first_quiet::routes(); }\n",
                "#[cfg_attr(test, cfg(not(test)))] #[test] fn f6() { let _ = table::fft_dft::routes(); }\n",
                "#[cfg(feature = \"a\")] mod c { #[cfg(not(feature = \"a\"))] #[test] fn f7() { let _ = table::fft_dft::routes(); } }\n",
                "#[cfg(not(test))] mod m { #[test] fn f8() { let _ = table::ramp::routes(); } }\n",
                "#[test] fn inner() { #[cfg(not(test))] { let _ = table::fft_dft::routes(); } }\n",
            ),
            bench_all,
        )?;
        fs::create_dir_all(dir.path().join("crates/dsp/tests"))?;
        fs::write(
            dir.path().join("crates/dsp/tests/disabled.rs"),
            "#![cfg(not(test))]\n#[test] fn ext() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\n",
        )?;
        let report = run_check(dir.path())?.join("\n");
        for route in ["ramp", "first_quiet", "fft_dft"] {
            assert!(
                report.contains(&format!("`{route}` has no parity test")),
                "{route}: {report}"
            );
        }

        let live = tempdir()?;
        write_workspace(
            live.path(),
            "pub fn ok() {}",
            concat!(
                "#[cfg(any(not(test), feature = \"routes\"))] #[test] fn p1() { let _ = table::ramp::routes(); }\n",
                "#[cfg(all(test, feature = \"routes\"))] #[test] fn p2() { let _ = table::first_quiet::routes(); }\n",
                "#[cfg(not(all(not(test), feature = \"routes\")))] #[test] fn p3() { let _ = table::fft_dft::routes(); }\n",
            ),
            bench_all,
        )?;
        assert!(run_check(live.path())?.is_empty());
        Ok(())
    }
}
