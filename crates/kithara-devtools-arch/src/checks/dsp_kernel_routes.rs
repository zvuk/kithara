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

    pub(super) const SELECTION_EXPLANATION: &str = concat!(
        "DSP backend selection (`Level::new()`, `Level::fallback()`, `dispatch!`, `platform::`, ",
        "`as platform`) belongs solely in the central route table and its helpers so every routed ",
        "kernel has one source of truth, parity test, and benchmark.",
    );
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

        let touches =
            |target: &str| scope_touches_path(ctx.workspace_root, ctx.scope, target, &scoped_files);
        let src_in_scope = touches(&src_dir);
        let bench_in_scope = touches(&bench_dir);
        let tests_in_scope = tests_dir.as_deref().is_some_and(touches);
        let table_in_scope = touches(&table_rel);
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
    normalize_rel(raw)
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
    let mut deny = |msg: String| {
        violations.push(Violation::deny(consts::ID, table_rel.to_owned(), msg));
        None
    };
    let Ok(content) = fs::read_to_string(workspace_root.join(table_rel)) else {
        return deny(format!("missing DSP route table `{table_rel}`"));
    };
    let Ok(file) = parse_file(&content) else {
        return deny(format!("failed to parse DSP route table `{table_rel}`"));
    };
    let mut routes = BTreeSet::new();
    collect_routes_from_items(&file.items, &mut routes);
    if routes.is_empty() {
        return deny(format!("no routed kernels declared in `{table_rel}`"));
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
            TokenTree::Ident(ident)
                if matches!(trees.get(index + 1), Some(TokenTree::Group(_))) =>
            {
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
            .is_some_and(|s| s.ident == "include")
            && stream_points_to_src(&mac.tokens)
        {
            self.lines.insert(mac.path.span().start().line);
        }
        scan_macro_stream_for_src_includes(&mac.tokens, &mut self.lines);
        visit::visit_macro(self, mac);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        check_meta_for_src_path(&attr.meta, &mut self.lines);
        visit::visit_attribute(self, attr);
    }
}

fn check_meta_for_src_path(meta: &Meta, lines: &mut BTreeSet<usize>) {
    if meta.path().is_ident("path") {
        if stream_points_to_src(&meta.to_token_stream()) {
            lines.insert(meta.path().span().start().line);
        }
        return;
    }
    if let Meta::List(list) = meta
        && list.path.is_ident("cfg_attr")
        && let Ok(nested) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
    {
        for inner in nested.iter().skip(1) {
            check_meta_for_src_path(inner, lines);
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

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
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

fn merge_cfgs(a: &[CfgPredicate], b: &[CfgPredicate]) -> Cfgs {
    let mut out = a.to_vec();
    out.extend_from_slice(b);
    out.sort();
    out.dedup();
    out
}

fn is_unix_atom(atom: &str) -> bool {
    const UNIX_ATOMS: &[&str] = &[
        "unix",
        "target_family=unix",
        "target_os=linux",
        "target_os=macos",
        "target_os=ios",
        "target_os=android",
        "target_os=freebsd",
        "target_os=netbsd",
        "target_os=openbsd",
        "target_os=dragonfly",
        "target_os=solaris",
        "target_os=illumos",
    ];
    UNIX_ATOMS.contains(&atom)
}

fn is_windows_atom(atom: &str) -> bool {
    ["windows", "target_family=windows", "target_os=windows"].contains(&atom)
}

fn single_valued_key(atom: &str) -> Option<&str> {
    const KEYS: &[&str] = &[
        "target_arch",
        "target_os",
        "target_env",
        "target_abi",
        "target_endian",
        "target_pointer_width",
        "target_vendor",
    ];
    atom.split_once('=')
        .and_then(|(k, _)| KEYS.contains(&k).then_some(k))
}

fn can_set_true(atom: &str, env: &BTreeMap<String, bool>) -> bool {
    if let Some(key) = single_valued_key(atom)
        && env
            .iter()
            .any(|(other, &v)| v && other != atom && single_valued_key(other) == Some(key))
    {
        return false;
    }
    !(is_unix_atom(atom) && env.iter().any(|(o, &v)| v && is_windows_atom(o))
        || is_windows_atom(atom) && env.iter().any(|(o, &v)| v && is_unix_atom(o)))
}

impl CfgPredicate {
    fn eval_env(&self, env: &BTreeMap<String, bool>) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            Self::Atom(a) => env.get(a).copied(),
            Self::Not(inner) => inner.eval_env(env).map(|v| !v),
            Self::All(items) | Self::Any(items) => {
                let short = matches!(self, Self::Any(_));
                let mut all_known = true;
                for item in items {
                    match item.eval_env(env) {
                        Some(b) if b == short => return Some(short),
                        Some(_) => {}
                        None => all_known = false,
                    }
                }
                all_known.then_some(!short)
            }
        }
    }

    fn first_unassigned(&self, env: &BTreeMap<String, bool>) -> Option<String> {
        if self.eval_env(env).is_some() {
            return None;
        }
        match self {
            Self::Bool(_) => None,
            Self::Atom(a) => (!env.contains_key(a)).then(|| a.clone()),
            Self::Not(inner) => inner.first_unassigned(env),
            Self::All(items) | Self::Any(items) => {
                items.iter().find_map(|item| item.first_unassigned(env))
            }
        }
    }
}

fn force_truth(
    pred: &CfgPredicate,
    want: bool,
    env: &mut BTreeMap<String, bool>,
    forced: &mut Vec<String>,
) -> bool {
    match pred {
        CfgPredicate::Bool(v) => *v == want,
        CfgPredicate::Atom(a) => env.get(a).copied().map_or_else(
            || {
                if want && !can_set_true(a, env) {
                    false
                } else {
                    env.insert(a.clone(), want);
                    forced.push(a.clone());
                    true
                }
            },
            |v| v == want,
        ),
        CfgPredicate::Not(inner) => force_truth(inner, !want, env, forced),
        CfgPredicate::All(items) if want => items.iter().all(|i| force_truth(i, true, env, forced)),
        CfgPredicate::Any(items) if !want => {
            items.iter().all(|i| force_truth(i, false, env, forced))
        }
        CfgPredicate::All(items) | CfgPredicate::Any(items) => match items.as_slice() {
            [] => false,
            [only] => force_truth(only, want, env, forced),
            _ => pred.eval_env(env) != Some(!want),
        },
    }
}

fn sat_search(pred: &CfgPredicate, env: &mut BTreeMap<String, bool>, budget: &mut usize) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    let mut forced = Vec::new();
    let ok = force_truth(pred, true, env, &mut forced)
        && pred.eval_env(env).unwrap_or_else(|| {
            pred.first_unassigned(env).is_some_and(|atom| {
                [true, false].into_iter().any(|val| {
                    if val && !can_set_true(&atom, env) {
                        return false;
                    }
                    env.insert(atom.clone(), val);
                    let res = sat_search(pred, env, budget);
                    env.remove(&atom);
                    res
                })
            })
        });
    for key in forced {
        env.remove(&key);
    }
    ok
}

fn meta_to_cfg_predicate(meta: &Meta) -> Option<CfgPredicate> {
    let Meta::List(list) = meta else {
        return None;
    };
    if list.path.is_ident("cfg") {
        return Some(parse2(list.tokens.clone()).unwrap_or(CfgPredicate::Bool(false)));
    }
    if !list.path.is_ident("cfg_attr") {
        return None;
    }
    let Ok((cond, attrs)) = (|input: ParseStream<'_>| {
        let cond: CfgPredicate = input.parse()?;
        let _: Token![,] = input.parse()?;
        let attrs = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        Ok((cond, attrs))
    })
    .parse2(list.tokens.clone()) else {
        return Some(CfgPredicate::Bool(false));
    };
    let nested: Vec<_> = attrs.iter().filter_map(meta_to_cfg_predicate).collect();
    (!nested.is_empty()).then(|| {
        CfgPredicate::Any(vec![
            CfgPredicate::Not(Box::new(cond)),
            CfgPredicate::All(nested),
        ])
    })
}

fn extract_cfg_predicates(attrs: &[Attribute]) -> Cfgs {
    attrs
        .iter()
        .filter_map(|attr| meta_to_cfg_predicate(&attr.meta))
        .collect()
}

fn combined_cfgs(inherited: &[CfgPredicate], attrs: &[Attribute]) -> Cfgs {
    let mut out = inherited.to_vec();
    out.extend(extract_cfg_predicates(attrs));
    out
}

fn cfg_is_satisfiable(predicates: &[CfgPredicate], test_build: Option<bool>) -> bool {
    if predicates.is_empty() {
        return true;
    }
    let mut env = BTreeMap::new();
    if let Some(b) = test_build {
        env.insert("test".to_owned(), b);
    }
    let mut budget = 4096;
    sat_search(
        &CfgPredicate::All(predicates.to_vec()),
        &mut env,
        &mut budget,
    )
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
    cfgs: Cfgs,
    route_calls: BTreeSet<TaggedName>,
    refs: BTreeSet<TaggedName>,
    local_children: BTreeMap<String, Vec<usize>>,
}

#[derive(Default)]
struct CallGraph {
    nodes: Vec<SymbolNode>,
    by_name: BTreeMap<String, Vec<usize>>,
}

impl CallGraph {
    fn new_node(&mut self, cfgs: &[CfgPredicate]) -> usize {
        let id = self.nodes.len();
        self.nodes.push(SymbolNode {
            cfgs: merge_cfgs(cfgs, &[]),
            ..SymbolNode::default()
        });
        id
    }

    fn register_named_node(&mut self, name: String, cfgs: &[CfgPredicate]) -> usize {
        let id = self.new_node(cfgs);
        self.by_name.entry(name).or_default().push(id);
        id
    }

    fn reachable_routes(
        &self,
        roots: &[(usize, Cfgs)],
        test_build: Option<bool>,
    ) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        for (id, root_cfgs) in roots {
            let Some(node) = self.nodes.get(*id) else {
                continue;
            };
            let merged = merge_cfgs(root_cfgs, &node.cfgs);
            if cfg_is_satisfiable(&merged, test_build) && seen.insert((*id, merged.clone())) {
                queue.push_back((*id, merged));
            }
        }
        while let Some((id, path_cfgs)) = queue.pop_front() {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            for (route, site_cfgs) in &node.route_calls {
                if cfg_is_satisfiable(&merge_cfgs(&path_cfgs, site_cfgs), test_build) {
                    out.insert(route.clone());
                }
            }
            for (name, site_cfgs) in &node.refs {
                let edge_cfgs = merge_cfgs(&path_cfgs, site_cfgs);
                if !cfg_is_satisfiable(&edge_cfgs, test_build) {
                    continue;
                }
                let local = node.local_children.get(name).into_iter().flatten().copied();
                let global = self.by_name.get(name).into_iter().flatten().copied();
                for target_id in local.chain(global) {
                    let Some(target) = self.nodes.get(target_id) else {
                        continue;
                    };
                    let next_cfgs = merge_cfgs(&edge_cfgs, &target.cfgs);
                    if seen.len() < 4096
                        && cfg_is_satisfiable(&next_cfgs, test_build)
                        && seen.insert((target_id, next_cfgs.clone()))
                    {
                        queue.push_back((target_id, next_cfgs));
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
    cfgs: Cfgs,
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
            let site = merge_cfgs(&self.cfgs, &[]);
            self.graph.nodes[self.current]
                .route_calls
                .insert((route, site));
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_path(&mut self, expr_path: &'ast ExprPath) {
        if let Some(last) = expr_path.path.segments.last() {
            self.add_ref(&last.ident.to_string());
        }
        visit::visit_expr_path(self, expr_path);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        self.add_ref(&call.method.to_string());
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let site = merge_cfgs(&self.cfgs, &[]);
        scan_token_stream_calls(&mac.tokens, &site, &mut self.graph.nodes[self.current]);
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
    fn add_ref(&mut self, name: &str) {
        let site = merge_cfgs(&self.cfgs, &[]);
        self.graph.nodes[self.current]
            .refs
            .insert((name.to_owned(), site));
    }

    fn with_attrs(&mut self, attrs: &[Attribute], f: impl FnOnce(&mut Self)) {
        let saved = self.cfgs.len();
        self.cfgs.extend(extract_cfg_predicates(attrs));
        if cfg_is_satisfiable(&self.cfgs, self.test_build) {
            f(self);
        }
        self.cfgs.truncate(saved);
    }

    fn with_local_child(&mut self, ident: &Ident, f: impl FnOnce(&mut Self)) {
        let child_id = self.graph.new_node(&self.cfgs);
        self.graph.nodes[self.current]
            .local_children
            .entry(ident.to_string())
            .or_default()
            .push(child_id);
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

fn scan_token_stream_calls(stream: &TokenStream, cfgs: &[CfgPredicate], node: &mut SymbolNode) {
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
            node.route_calls.insert((route.to_string(), cfgs.to_vec()));
        }
        match tree {
            TokenTree::Ident(ident) => {
                node.refs.insert((ident.to_string(), cfgs.to_vec()));
            }
            TokenTree::Group(group) => scan_token_stream_calls(&group.stream(), cfgs, node),
            _ => {}
        }
        index += 1;
    }
}

fn is_test_entrypoint(attrs: &[Attribute]) -> bool {
    attrs_have_test_marker(attrs)
        || attrs.iter().any(|attr| {
            attr.path().segments.last().is_some_and(|s| {
                matches!(s.ident.to_string().as_str(), "rstest" | "wasm_bindgen_test")
            })
        })
}

fn record_test_attr_refs(attrs: &[Attribute], cfgs: &[CfgPredicate], node: &mut SymbolNode) {
    const SKIP: &[&str] = &[
        "cfg",
        "cfg_attr",
        "doc",
        "allow",
        "expect",
        "warn",
        "deny",
        "forbid",
        "ignore",
        "should_panic",
        "inline",
        "must_use",
    ];
    let site = merge_cfgs(cfgs, &[]);
    for attr in attrs {
        let skip = attr
            .path()
            .segments
            .last()
            .is_some_and(|s| SKIP.contains(&s.ident.to_string().as_str()));
        if !skip && let Meta::List(list) = &attr.meta {
            collect_ident_tokens(&list.tokens, &site, &mut node.refs);
        }
    }
}

fn collect_ident_tokens(
    stream: &TokenStream,
    cfgs: &[CfgPredicate],
    out: &mut BTreeSet<TaggedName>,
) {
    for tree in stream.clone() {
        match tree {
            TokenTree::Ident(ident) => {
                out.insert((ident.to_string(), cfgs.to_vec()));
            }
            TokenTree::Group(group) => collect_ident_tokens(&group.stream(), cfgs, out),
            _ => {}
        }
    }
}

fn target_roots(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    collect_rs_files(dir, &mut all)?;
    all.sort();
    Ok(all
        .into_iter()
        .filter(|path| {
            path.parent() == Some(dir)
                || path.file_name() == Some(OsStr::new("main.rs"))
                    && path.parent().and_then(Path::parent) == Some(dir)
        })
        .collect())
}

fn inside_root(candidate: &Path, root: &Path) -> Option<PathBuf> {
    if !candidate.is_file() {
        return None;
    }
    let canon_root = root.canonicalize().ok()?;
    let canon_target = candidate.canonicalize().ok()?;
    canon_target
        .starts_with(&canon_root)
        .then_some(canon_target)
}

fn explicit_path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if attr.path().is_ident("path")
            && let Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(expr_lit) = &nv.value
            && let syn::Lit::Str(lit) = &expr_lit.lit
        {
            Some(lit.value())
        } else {
            None
        }
    })
}

#[derive(Clone, Copy)]
struct FileCtx<'a> {
    path: &'a Path,
    mod_dir: &'a Path,
    root_dir: &'a Path,
    is_root: bool,
}

fn resolve_external_mod(ctx: FileCtx<'_>, item_mod: &syn::ItemMod) -> Option<(PathBuf, PathBuf)> {
    if let Some(rel) = explicit_path_attr(&item_mod.attrs) {
        let resolved = inside_root(&ctx.mod_dir.join(&rel), ctx.root_dir).or_else(|| {
            ctx.path
                .parent()
                .and_then(|p| inside_root(&p.join(&rel), ctx.root_dir))
        })?;
        let child_dir = resolved.parent()?.to_path_buf();
        return Some((resolved, child_dir));
    }
    let name = item_mod.ident.to_string();
    let mut candidates = vec![
        ctx.mod_dir.join(format!("{name}.rs")),
        ctx.mod_dir.join(&name).join("mod.rs"),
    ];
    if ctx.is_root
        && let Some(stem) = ctx.path.file_stem().and_then(OsStr::to_str)
        && !matches!(stem, "lib" | "main" | "mod")
    {
        candidates.push(ctx.mod_dir.join(stem).join(format!("{name}.rs")));
        candidates.push(ctx.mod_dir.join(stem).join(&name).join("mod.rs"));
    }
    let resolved = candidates
        .into_iter()
        .find_map(|candidate| inside_root(&candidate, ctx.root_dir))?;
    let child_dir = if resolved.file_name() == Some(OsStr::new("mod.rs")) {
        resolved.parent()?.to_path_buf()
    } else {
        resolved.with_extension("")
    };
    Some((resolved, child_dir))
}

fn resolve_include(ctx: FileCtx<'_>, mac: &syn::Macro) -> Option<PathBuf> {
    if !mac
        .path
        .segments
        .last()
        .is_some_and(|s| s.ident == "include")
    {
        return None;
    }
    let lit = parse2::<LitStr>(mac.tokens.clone()).ok()?;
    inside_root(&ctx.path.parent()?.join(lit.value()), ctx.root_dir)
}

fn inline_child_dir(mod_dir: &Path, item_mod: &syn::ItemMod) -> PathBuf {
    explicit_path_attr(&item_mod.attrs).map_or_else(
        || mod_dir.join(item_mod.ident.to_string()),
        |p| mod_dir.join(p),
    )
}

type Cfgs = Vec<CfgPredicate>;
type TaggedName = (String, Cfgs);

#[derive(Default)]
struct CoverageCollector {
    parity_scope: Option<(PathBuf, String)>,
    graph: CallGraph,
    roots: Vec<(usize, Cfgs)>,
    root_names: Vec<TaggedName>,
    criterion_groups: BTreeMap<String, Vec<TaggedName>>,
    criterion_mains: Vec<TaggedName>,
    metabench_defs: BTreeMap<String, Vec<TaggedName>>,
    metabench_ids: Vec<TaggedName>,
    active_files: Vec<PathBuf>,
}

impl CoverageCollector {
    fn is_parity(&self) -> bool {
        self.parity_scope.is_some()
    }

    fn test_build(&self) -> Option<bool> {
        self.is_parity().then_some(true)
    }

    fn visit_file(
        &mut self,
        ctx: FileCtx<'_>,
        in_test_ctx: bool,
        inherited_cfgs: &[CfgPredicate],
    ) -> Result<()> {
        let Ok(canon) = ctx.path.canonicalize() else {
            return Ok(());
        };
        if let Some((canon_workspace, route_dir)) = &self.parity_scope {
            let rel = normalize_rel(&relative_to(canon_workspace, &canon).to_string_lossy());
            if rel.starts_with(route_dir.as_str()) {
                return Ok(());
            }
        }
        if self.active_files.contains(&canon) {
            return Ok(());
        }
        let content = fs::read_to_string(&canon)?;
        let Ok(file) = parse_file(&content) else {
            return Ok(());
        };
        let cfgs = combined_cfgs(inherited_cfgs, &file.attrs);
        if !cfg_is_satisfiable(&cfgs, self.test_build()) {
            return Ok(());
        }
        let next_ctx = in_test_ctx || (self.is_parity() && attrs_are_test_only(&file.attrs));
        self.active_files.push(canon.clone());
        self.register_items(
            &file.items,
            FileCtx {
                path: &canon,
                ..ctx
            },
            next_ctx,
            &cfgs,
        )?;
        self.active_files.pop();
        Ok(())
    }

    fn register_items(
        &mut self,
        items: &[Item],
        ctx: FileCtx<'_>,
        in_test_ctx: bool,
        inherited_cfgs: &[CfgPredicate],
    ) -> Result<()> {
        for item in items {
            let cfgs = combined_cfgs(inherited_cfgs, item_attrs(item));
            if !cfg_is_satisfiable(&cfgs, self.test_build()) {
                continue;
            }
            let child_ctx = in_test_ctx || (self.is_parity() && item_is_test_only(item));
            match item {
                Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content {
                        let d = inline_child_dir(ctx.mod_dir, m);
                        self.register_items(
                            inner,
                            FileCtx {
                                mod_dir: &d,
                                is_root: false,
                                ..ctx
                            },
                            child_ctx,
                            &cfgs,
                        )?;
                    } else if let Some((p, d)) = resolve_external_mod(ctx, m) {
                        self.visit_file(
                            FileCtx {
                                path: &p,
                                mod_dir: &d,
                                is_root: false,
                                ..ctx
                            },
                            child_ctx,
                            &cfgs,
                        )?;
                    }
                }
                Item::Macro(m) => {
                    if let Some(p) = resolve_include(ctx, &m.mac) {
                        self.visit_file(FileCtx { path: &p, ..ctx }, child_ctx, &cfgs)?;
                    } else if !self.is_parity() {
                        self.register_macro(&m.mac, &cfgs);
                    }
                }
                Item::Fn(f) if child_ctx => {
                    self.register_fn_node(&f.sig.ident, &f.attrs, &f.block, &cfgs, true);
                }
                Item::Impl(item_impl) => self.register_impl(item_impl, child_ctx, &cfgs),
                Item::Const(c) if child_ctx => self.register_expr_node(&c.ident, &c.expr, &cfgs),
                Item::Static(s) if child_ctx => self.register_expr_node(&s.ident, &s.expr, &cfgs),
                _ => {}
            }
        }
        Ok(())
    }

    fn register_expr_node(&mut self, ident: &Ident, expr: &Expr, cfgs: &[CfgPredicate]) {
        let current = self.graph.register_named_node(ident.to_string(), cfgs);
        let tb = self.test_build();
        BodyVisitor {
            graph: &mut self.graph,
            current,
            cfgs: cfgs.to_vec(),
            test_build: tb,
        }
        .visit_expr(expr);
    }

    fn register_fn_node(
        &mut self,
        ident: &Ident,
        attrs: &[Attribute],
        block: &syn::Block,
        cfgs: &[CfgPredicate],
        top_level: bool,
    ) {
        let name = ident.to_string();
        let node_id = self.graph.register_named_node(name.clone(), cfgs);
        let tb = self.test_build();
        BodyVisitor {
            graph: &mut self.graph,
            current: node_id,
            cfgs: cfgs.to_vec(),
            test_build: tb,
        }
        .visit_block(block);
        let site = merge_cfgs(cfgs, &[]);
        if self.is_parity() {
            if is_test_entrypoint(attrs) {
                record_test_attr_refs(attrs, cfgs, &mut self.graph.nodes[node_id]);
                self.roots.push((node_id, site));
            }
        } else if top_level {
            if name == "main" || attrs.iter().any(|attr| attr.path().is_ident("bench")) {
                self.roots.push((node_id, site.clone()));
            }
            for attr in attrs {
                if attr
                    .path()
                    .segments
                    .last()
                    .is_some_and(|s| s.ident == "benchmark")
                    && let Meta::List(list) = &attr.meta
                    && let Some((bench_id, targets)) = parse_metabench_attr(&list.tokens, &name)
                {
                    self.metabench_defs
                        .entry(bench_id)
                        .or_default()
                        .extend(targets.into_iter().map(|t| (t, site.clone())));
                }
            }
        }
    }

    fn register_impl(
        &mut self,
        item_impl: &syn::ItemImpl,
        in_test_ctx: bool,
        inherited_cfgs: &[CfgPredicate],
    ) {
        let tb = self.test_build();
        for member in &item_impl.items {
            let attrs = match member {
                ImplItem::Fn(m) => &m.attrs,
                ImplItem::Const(c) => &c.attrs,
                _ => continue,
            };
            let cfgs = combined_cfgs(inherited_cfgs, attrs);
            if !cfg_is_satisfiable(&cfgs, tb) {
                continue;
            }
            let allow_member = !self.is_parity() || in_test_ctx || attrs_are_test_only(attrs);
            match member {
                ImplItem::Fn(m) if allow_member || attrs_have_test_marker(attrs) => {
                    self.register_fn_node(&m.sig.ident, attrs, &m.block, &cfgs, false);
                }
                ImplItem::Const(c) if allow_member => {
                    self.register_expr_node(&c.ident, &c.expr, &cfgs);
                }
                _ => {}
            }
        }
    }

    fn register_macro(&mut self, mac: &syn::Macro, cfgs: &[CfgPredicate]) {
        let Some(last) = mac.path.segments.last() else {
            return;
        };
        let name = last.ident.to_string();
        let site = merge_cfgs(cfgs, &[]);
        if name == "criterion_group" {
            if let Some((group, targets)) = parse_criterion_group(&mac.tokens) {
                self.criterion_groups
                    .entry(group)
                    .or_default()
                    .extend(targets.into_iter().map(|t| (t, site.clone())));
            }
        } else if name == "criterion_main" {
            self.criterion_mains.extend(
                parse_criterion_main(&mac.tokens)
                    .into_iter()
                    .map(|g| (g, site.clone())),
            );
        } else if name == "main" && mac.path.segments.iter().any(|s| s.ident == "metabench") {
            parse_metabench_main(
                &mac.tokens,
                &site,
                &mut self.root_names,
                &mut self.metabench_ids,
            );
        }
    }

    fn resolve_bench_roots(&mut self) -> Vec<(usize, Cfgs)> {
        for (pairs, map) in [
            (&self.criterion_mains, &self.criterion_groups),
            (&self.metabench_ids, &self.metabench_defs),
        ] {
            for (id, main_cfgs) in pairs {
                for (target, sub_cfgs) in map.get(id).into_iter().flatten() {
                    let combined = merge_cfgs(main_cfgs, sub_cfgs);
                    if cfg_is_satisfiable(&combined, None) {
                        self.root_names.push((target.clone(), combined));
                    }
                }
            }
        }
        for (name, root_cfgs) in &self.root_names {
            for &id in self.graph.by_name.get(name).into_iter().flatten() {
                if let Some(node) = self.graph.nodes.get(id) {
                    let combined = merge_cfgs(root_cfgs, &node.cfgs);
                    if cfg_is_satisfiable(&combined, None) {
                        self.roots.push((id, combined));
                    }
                }
            }
        }
        self.roots.clone()
    }
}

fn emit_missing(
    routes: &BTreeSet<String>,
    covered: &BTreeSet<String>,
    table_rel: &str,
    what: &str,
    violations: &mut Vec<Violation>,
) {
    for route in routes {
        if !covered.contains(route) {
            violations.push(Violation::deny(
                consts::ID,
                format!("{table_rel}:{route}"),
                format!("routed kernel `{route}` has no {what} calling `{route}::routes()`"),
            ));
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
    let canon_workspace = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let src_dir = workspace_root.join(&cfg.crate_src_dir);
    let mut collector = CoverageCollector {
        parity_scope: Some((canon_workspace, normalize_rel(&cfg.route_dir))),
        ..Default::default()
    };
    let mut entry_roots = Vec::new();
    for path in [src_dir.join("lib.rs"), src_dir.join("main.rs")]
        .into_iter()
        .filter(|p| p.is_file())
    {
        entry_roots.push((path, src_dir.clone(), src_dir.clone(), false));
    }
    for (dir, root, is_test) in [
        (src_dir.join("bin"), src_dir.clone(), false),
        (
            src_dir.parent().unwrap_or(&src_dir).join("tests"),
            src_dir.parent().unwrap_or(&src_dir).join("tests"),
            true,
        ),
    ] {
        for entry in target_roots(&dir)? {
            entry_roots.push((
                entry.clone(),
                entry.parent().unwrap_or(&dir).to_path_buf(),
                root.clone(),
                is_test,
            ));
        }
    }
    for (path, mod_dir, root_dir, is_test) in &entry_roots {
        collector.visit_file(
            FileCtx {
                path,
                mod_dir,
                root_dir,
                is_root: true,
            },
            *is_test,
            &[],
        )?;
    }
    let tested = collector
        .graph
        .reachable_routes(&collector.roots, Some(true));
    emit_missing(routes, &tested, table_rel, "parity test", violations);
    Ok(())
}

fn split_top_level(stream: &TokenStream, separator: char) -> Vec<TokenStream> {
    let mut parts = Vec::new();
    let mut current = TokenStream::new();
    for tree in stream.clone() {
        if matches!(&tree, TokenTree::Punct(p) if p.as_char() == separator) {
            if !current.is_empty() {
                parts.push(std::mem::take(&mut current));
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

fn split_kv(tokens: &TokenStream, separator: char) -> Vec<(String, TokenStream)> {
    split_top_level(tokens, separator)
        .into_iter()
        .filter_map(|clause| {
            let trees: Vec<TokenTree> = clause.into_iter().collect();
            let [TokenTree::Ident(key), TokenTree::Punct(eq), rest @ ..] = trees.as_slice() else {
                return None;
            };
            (eq.as_char() == '=').then(|| (key.to_string(), rest.iter().cloned().collect()))
        })
        .collect()
}

fn last_path_ident(stream: &TokenStream) -> Option<String> {
    parse2::<SynPath>(stream.clone())
        .ok()
        .and_then(|path| path.segments.last().map(|s| s.ident.to_string()))
}

fn parse_criterion_group(tokens: &TokenStream) -> Option<(String, Vec<String>)> {
    if !tokens
        .clone()
        .into_iter()
        .any(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == '='))
    {
        let mut iter = split_top_level(tokens, ',')
            .into_iter()
            .filter_map(|t| last_path_ident(&t));
        return Some((iter.next()?, iter.collect()));
    }
    let (mut group, mut targets) = (None, Vec::new());
    for (key, rhs) in split_kv(tokens, ';') {
        if key == "name" {
            group = last_path_ident(&rhs);
        } else if key == "targets" {
            targets.extend(
                split_top_level(&rhs, ',')
                    .into_iter()
                    .filter_map(|t| last_path_ident(&t)),
            );
        }
    }
    Some((group?, targets))
}

fn parse_criterion_main(tokens: &TokenStream) -> Vec<String> {
    split_top_level(tokens, ',')
        .into_iter()
        .filter_map(|t| last_path_ident(&t))
        .collect()
}

fn parse_metabench_main(
    tokens: &TokenStream,
    cfgs: &[CfgPredicate],
    root_names: &mut Vec<TaggedName>,
    metabench_ids: &mut Vec<TaggedName>,
) {
    for (key, rhs) in split_kv(tokens, ',') {
        if key == "criterion" {
            if let Some(name) = last_path_ident(&rhs) {
                root_names.push((name, cfgs.to_vec()));
            }
        } else if key == "benchmarks"
            && let Some(TokenTree::Group(group)) = rhs.into_iter().next()
            && group.delimiter() == Delimiter::Bracket
        {
            for t in split_top_level(&group.stream(), ',') {
                if let Some(id) = last_path_ident(&t) {
                    metabench_ids.push((id, cfgs.to_vec()));
                }
            }
        }
    }
}

fn parse_metabench_attr(tokens: &TokenStream, fn_name: &str) -> Option<(String, Vec<String>)> {
    let bench_id = split_top_level(tokens, ',')
        .first()
        .and_then(last_path_ident)?;
    let mut targets = vec![fn_name.to_owned()];
    targets.extend(
        split_kv(tokens, ',')
            .into_iter()
            .filter_map(|(_, rhs)| last_path_ident(&rhs)),
    );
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
    for entry in target_roots(&bench_root)? {
        let mut collector = CoverageCollector::default();
        let mod_dir = entry.parent().unwrap_or(&bench_root);
        let ctx = FileCtx {
            path: &entry,
            mod_dir,
            root_dir: &bench_root,
            is_root: true,
        };
        collector.visit_file(ctx, true, &[])?;
        let roots = collector.resolve_bench_roots();
        benched.extend(collector.graph.reachable_routes(&roots, None));
    }
    emit_missing(routes, &benched, table_rel, "benchmark row", violations);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use anyhow::Result;
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use tempfile::{TempDir, tempdir};

    use super::DspKernelRoutes;
    use crate::{
        checks::{Check, Context},
        config::{ArchConfig, DspKernelRoutesThreshold},
    };

    const PARITY_ALL: &str = "#[test]\nfn parity() { let _ = (table::ramp::routes(), table::first_quiet::routes(), table::fft_dft::routes()); }";
    const BENCH_ALL: &str = "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
    const BENCH_SRC_INC: &str = "include!(\"../src/internal.rs\");\nfn bench_rows() { let _ = dsp::routes::ramp::routes(); }\ncriterion_group!(benches, bench_rows);\ncriterion_main!(benches);";
    const TABLE_RS: &str = concat!(
        "macro_rules! v { ($($m:tt)*) => { crate::route::routes! { $($m)* ramp(o: &mut [f32]) -> usize { simd: crate::r; entry: crate::r; targets: [Simd, Simd, Simd]; } } }; }\n",
        "macro_rules! d { ($($m:tt)*) => { crate::route::dispatch_routes! { $($m)* first_quiet[P](p: &[P]) -> usize => (p: &[&[f32]]) -> usize { simd: crate::q; entry: crate::q; targets: [Simd, Simd, Simd]; } } }; }\n",
        "mod s { macro_rules! t { ($($m:tt)*) => { crate::route::type_routes! { $($m)* fft_dft { runner: crate::R; kernel: fn(&mut crate::R); entry: crate::R::e; targets: [Platform, Simd, Simd]; } } }; } }\n",
    );

    fn ws(
        prod: &str,
        test_body: &str,
        bench_body: &str,
        extra: &[(&str, &str)],
    ) -> Result<TempDir> {
        let dir = tempdir()?;
        let root = dir.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=[\"crates/dsp\"]\nresolver=\"2\"\n",
        )?;
        let lib = format!(
            "pub mod route;\n{prod}\n#[cfg(test)]\nmod tests {{\n    fn allow_fallback() {{ let _ = Level::fallback(); }}\n    {test_body}\n}}\n"
        );
        let bench = format!("{bench_body}\n");
        let base = [
            (
                "Cargo.toml",
                "[package]\nname=\"dsp\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
            ),
            ("src/route/table.rs", TABLE_RS),
            ("src/lib.rs", lib.as_str()),
            ("benches/kernels.rs", bench.as_str()),
        ];
        for &(rel, body) in base.iter().chain(extra.iter()) {
            let p = root.join("crates/dsp").join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(p, body)?;
        }
        Ok(dir)
    }

    fn ok_ws(test_body: &str, bench_body: &str) -> Result<TempDir> {
        ws("pub fn ok() {}", test_body, bench_body, &[])
    }

    fn check(root: &Path, crates: &[&str], paths: &[&str]) -> Result<Vec<String>> {
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .exec()?;
        let mut config = ArchConfig::default();
        config.thresholds.dsp_kernel_routes = DspKernelRoutesThreshold {
            enabled: true,
            crate_src_dir: "crates/dsp/src/".to_owned(),
            route_dir: "crates/dsp/src/route/".to_owned(),
            route_table: "crates/dsp/src/route/table.rs".to_owned(),
            bench_dir: "crates/dsp/benches/".to_owned(),
            selection_patterns: "Level::new,Level::fallback,dispatch!,platform::,as platform"
                .split(',')
                .map(str::to_owned)
                .collect(),
        };
        let scope = Scope::new(
            crates.iter().map(|s| (*s).to_owned()).collect(),
            paths.iter().map(PathBuf::from).collect(),
        );
        let ctx = Context::new(&config, &metadata, root, &scope);
        Ok(DspKernelRoutes
            .run(&ctx)?
            .into_iter()
            .map(|v| format!("{} :: {}", v.key, v.message))
            .collect())
    }

    fn rep(dir: &TempDir) -> Result<String> {
        Ok(check(dir.path(), &[], &[])?.join("\n"))
    }

    fn has(out: &str, needles: &str) {
        for n in needles.split('|') {
            assert!(out.contains(n), "missing `{n}` in:\n{out}");
        }
    }

    fn missing_all(out: &str, kind: &str) {
        for r in ["ramp", "first_quiet", "fft_dft"] {
            assert!(
                out.contains(&format!("`{r}` has no {kind}")),
                "missing `{r}` ({kind}) in:\n{out}"
            );
        }
    }

    fn chk_empty(d: &TempDir) -> Result<()> {
        let out = check(d.path(), &[], &[])?;
        assert!(out.is_empty(), "{out:?}");
        Ok(())
    }

    #[test]
    fn clean_fixture_passes_all_subchecks() -> Result<()> {
        let d = ok_ws(
            "fn quiet_rows() { let _ = table::first_quiet::routes(); }\n#[kithara::test]\n#[case::routed(quiet_rows)]\nfn parity(#[case] rows: fn()) { rows(); let _ = (table::ramp::routes(), table::fft_dft::routes()); }",
            BENCH_ALL,
        )?;
        chk_empty(&d)
    }

    #[test]
    fn metabench_and_sibling_includes_satisfy_bench_coverage() -> Result<()> {
        let b = "include!(\"suite.rs\");\nfn prepare_fft() { let _ = dsp::routes::fft_dft::routes(); }\n#[metabench::benchmark(BENCH_FFT, \"fft\", \"case\", gungraun_setup = prepare_fft)]\n#[bench::n256(256)]\nfn run_fft() {}\nmetabench::main!(criterion = criterion_benches, benchmarks = [BENCH_FFT]);";
        let s = "fn criterion_benches(c: &mut Criterion) { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes()); }";
        chk_empty(&ws(
            "pub fn ok() {}",
            PARITY_ALL,
            b,
            &[("benches/suite.rs", s)],
        )?)
    }

    #[test]
    fn catches_out_of_table_selection_and_missing_parity_and_bench_and_src_includes() -> Result<()>
    {
        let d = ws(
            "pub fn bad() { let _ = Level::new(); }",
            "#[test]\nfn parity() { let _ = table::ramp::routes(); }",
            BENCH_SRC_INC,
            &[],
        )?;
        has(
            &rep(&d)?,
            "crates/dsp/src/lib.rs:2|first_quiet` has no parity test|fft_dft` has no parity test|first_quiet` has no benchmark row|fft_dft` has no benchmark row|crates/dsp/benches/kernels.rs:1",
        );
        Ok(())
    }

    #[test]
    fn missing_route_table_emits_violation_instead_of_failing_open() -> Result<()> {
        let d = ok_ws("", "")?;
        fs::remove_file(d.path().join("crates/dsp/src/route/table.rs"))?;
        assert!(rep(&d)?.contains("missing DSP route table"));
        assert!(
            check(d.path(), &["dsp"], &[])?
                .join("\n")
                .contains("missing DSP route table")
        );
        assert!(check(d.path(), &["other"], &[])?.is_empty());
        Ok(())
    }

    #[test]
    fn benches_only_scope_catches_src_includes_and_missing_benches_even_without_table() -> Result<()>
    {
        let d = ok_ws(
            "#[test]\nfn only_ramp() { let _ = table::ramp::routes(); }",
            BENCH_SRC_INC,
        )?;
        let scope_b = |dir: &TempDir| {
            Ok::<_, anyhow::Error>(check(dir.path(), &[], &["crates/dsp/benches"])?.join("\n"))
        };
        let with_tbl = scope_b(&d)?;
        has(
            &with_tbl,
            "crates/dsp/benches/kernels.rs:1|first_quiet` has no benchmark row",
        );
        assert!(!with_tbl.contains("has no parity test"), "{with_tbl}");
        fs::remove_file(d.path().join("crates/dsp/src/route/table.rs"))?;
        has(
            &scope_b(&d)?,
            "crates/dsp/benches/kernels.rs:1|missing DSP route table",
        );
        Ok(())
    }

    #[test]
    fn cfg_not_test_and_any_test_production_selection_are_flagged() -> Result<()> {
        let d = ws(
            "#[cfg(not(test))]\nfn kernel() { let _ = Level::new(); }\n#[cfg(any(test, feature = \"routes\"))]\nfn gated() { let _ = Level::fallback(); }",
            PARITY_ALL,
            BENCH_ALL,
            &[],
        )?;
        let r = rep(&d)?;
        has(&r, "crates/dsp/src/lib.rs:3|crates/dsp/src/lib.rs:5");
        assert!(!r.contains("allow_fallback"), "{r}");
        Ok(())
    }

    #[test]
    fn string_literals_and_uncalled_helpers_do_not_satisfy_coverage() -> Result<()> {
        let d = ok_ws(
            "fn dead_helper() { let _ = table::first_quiet::routes(); }\n#[test]\nfn fake_parity() {\n    fn nested_dead() { let _ = table::fft_dft::routes(); }\n    let _ = (\"table::ramp::routes()\", \"table::first_quiet::routes()\", \"table::fft_dft::routes()\");\n}",
            "fn dead_bench() { let _ = dsp::routes::ramp::routes(); }\nfn unlinked_group() { let _ = dsp::routes::first_quiet::routes(); }\ncriterion_group!(orphan, unlinked_group);\nfn registered() { fn nested_dead() { let _ = dsp::routes::fft_dft::routes(); } let _ = \"dsp::routes::ramp::routes()\"; }\ncriterion_group!(benches, registered);\ncriterion_main!(benches);",
        )?;
        let r = rep(&d)?;
        missing_all(&r, "parity test");
        missing_all(&r, "benchmark row");
        Ok(())
    }

    #[test]
    fn multiline_src_includes_and_path_attrs_are_caught() -> Result<()> {
        let d = ok_ws(
            PARITY_ALL,
            "include!(concat!(\n    env!(\"CARGO_MANIFEST_DIR\"),\n    \"/src/backend/portable.rs\"\n));\n#[path =\n    \"../src/internal.rs\"]\nmod internal;\n#[cfg_attr(\n    all(),\n    path = \"../src/other.rs\"\n)]\nmod other;\nfn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);",
        )?;
        has(
            &rep(&d)?,
            "crates/dsp/benches/kernels.rs:1|crates/dsp/benches/kernels.rs:5|crates/dsp/benches/kernels.rs:10",
        );
        Ok(())
    }

    #[test]
    fn disabled_test_cfgs_do_not_satisfy_parity_coverage() -> Result<()> {
        let disabled = format!("#![cfg(not(test))]\n{PARITY_ALL}\n");
        let dead = "#[cfg(not(test))] #[test] fn f1() { let _ = table::ramp::routes(); }\n#[cfg(all(feature = \"routes\", not(test)))] #[test] fn f2() { let _ = table::ramp::routes(); }\n#[cfg(not(any(test, feature = \"routes\")))] #[test] fn f3() { let _ = table::first_quiet::routes(); }\n#[cfg(any())] #[test] fn f4() { let _ = table::first_quiet::routes(); }\n#[cfg(false)] #[test] fn f5() { let _ = table::first_quiet::routes(); }\n#[cfg_attr(test, cfg(not(test)))] #[test] fn f6() { let _ = table::fft_dft::routes(); }\n#[cfg(feature = \"a\")] mod c { #[cfg(not(feature = \"a\"))] #[test] fn f7() { let _ = table::fft_dft::routes(); } }\n#[cfg(not(test))] mod m { #[test] fn f8() { let _ = table::ramp::routes(); } }\n#[test] fn inner() { #[cfg(not(test))] { let _ = table::fft_dft::routes(); } }\n";
        let d = ws(
            "#[cfg(not(test))]\n#[test]\nfn top() { let _ = table::ramp::routes(); }",
            dead,
            BENCH_ALL,
            &[("tests/disabled.rs", &disabled)],
        )?;
        missing_all(&rep(&d)?, "parity test");

        let live = ok_ws(
            "#[cfg(any(not(test), feature = \"routes\"))] #[test] fn p1() { let _ = table::ramp::routes(); }\n#[cfg(all(test, feature = \"routes\"))] #[test] fn p2() { let _ = table::first_quiet::routes(); }\n#[cfg(not(all(not(test), feature = \"routes\")))] #[test] fn p3() { let _ = table::fft_dft::routes(); }",
            BENCH_ALL,
        )?;
        chk_empty(&live)
    }

    #[test]
    fn disabled_external_mods_and_includes_do_not_satisfy_coverage() -> Result<()> {
        let (p, b) = (PARITY_ALL, BENCH_ALL);
        let d = ws(
            "#[cfg(any())] mod dead_mod;\n#[cfg(any())] include!(\"dead_inc.rs\");",
            "",
            "#[cfg(any())] mod dead_bench;\n#[cfg(any())] include!(\"sub/dead_suite.rs\");\nfn empty() {}\ncriterion_group!(benches, empty);\ncriterion_main!(benches);",
            &[
                ("src/dead_mod.rs", p),
                ("src/dead_inc.rs", p),
                ("src/orphan_tests.rs", p),
                ("benches/kernels/dead_bench.rs", b),
                ("benches/sub/dead_suite.rs", b),
                ("benches/sub/orphan_bench.rs", b),
            ],
        )?;
        let r = rep(&d)?;
        missing_all(&r, "parity test");
        missing_all(&r, "benchmark row");

        let lm = "pub fn b_mod() { let _ = dsp::routes::ramp::routes(); }";
        let ls = "fn b() { live_mod::b_mod(); let _ = (dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);";
        chk_empty(&ws(
            "pub fn ok() {}\n#[cfg(test)] mod live_tests;",
            "",
            "mod live_mod;\ninclude!(\"sub/live_suite.rs\");\ncriterion_main!(benches);",
            &[
                ("src/live_tests.rs", p),
                ("benches/kernels/live_mod.rs", lm),
                ("benches/sub/live_suite.rs", ls),
            ],
        )?)
    }

    #[test]
    fn mutually_exclusive_cfg_call_paths_do_not_satisfy_coverage() -> Result<()> {
        let prod = "#[cfg(target_os = \"windows\")] mod win_mod;\n#[cfg(target_os = \"linux\")] #[cfg(test)] fn lin_fn() { let _ = table::ramp::routes(); }";
        let tests = "#[cfg(target_os = \"windows\")] fn win_only() { let _ = table::ramp::routes(); }\n#[cfg(target_os = \"linux\")] #[test] fn t_os() { win_only(); }\n#[cfg(windows)] fn win_fam() { let _ = table::first_quiet::routes(); }\nfn mid() { win_fam(); }\n#[cfg(unix)] #[test] fn t_fam() { mid(); }\nfn no_feat() { #[cfg(not(feature = \"a\"))] { let _ = table::fft_dft::routes(); } }\n#[cfg(feature = \"a\")] #[test] fn t_feat() { no_feat(); }\n";
        let bench = "#[cfg(target_os = \"windows\")] fn b_win() { let _ = dsp::routes::ramp::routes(); }\n#[cfg(target_os = \"linux\")] fn b_lin() { b_win(); }\ncriterion_group!(g_lin, b_lin);\ncriterion_main!(g_lin);\n#[cfg(target_os = \"windows\")] include!(\"sub/win_group.rs\");\n#[cfg(target_os = \"linux\")] criterion_main!(g_win);\n";
        let wg = "fn b_wg() { let _ = (dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(g_win, b_wg);";
        let d = ws(
            prod,
            tests,
            bench,
            &[
                ("src/win_mod.rs", "#[test] fn t_ext() { crate::lin_fn(); }"),
                ("benches/sub/win_group.rs", wg),
            ],
        )?;
        let r = rep(&d)?;
        missing_all(&r, "parity test");
        missing_all(&r, "benchmark row");
        Ok(())
    }

    #[test]
    fn many_atom_impossible_cfg_fails_closed_for_parity_and_benches() -> Result<()> {
        let features: String = (1..=12).map(|i| format!("feature = \"f{i}\", ")).collect();
        let bad = format!("#[cfg(all({features}unix, not(unix)))]");
        let r = rep(&ok_ws(
            &format!("{bad}\n{PARITY_ALL}"),
            &format!("{bad}\n{BENCH_ALL}\n#[cfg(any())] fn b() {{}}"),
        )?)?;
        missing_all(&r, "parity test");
        missing_all(&r, "benchmark row");
        let good = format!("#[cfg(all({features}feature = \"routes\"))]");
        chk_empty(&ok_ws(
            &format!("{good}\n{PARITY_ALL}"),
            &format!("{good}\n{BENCH_ALL}"),
        )?)
    }
}
