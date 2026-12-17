use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use kithara_devtools_ratchet::{
    exclude::{attrs_are_test_only, attrs_have_test_marker, item_attrs, item_is_test_only},
    violation::Violation,
    walker::relative_to,
};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{
    Arm, Attribute, Error, Expr, ExprCall, ExprMethodCall, ExprPath, Ident, ImplItem, Item, Lit,
    LitBool, LitStr, Meta, Path as SynPath, PathArguments, Stmt, Token, parenthesized,
    parse::{Parse, ParseStream, Parser as _, discouraged::Speculative},
    parse_file, parse2,
    punctuated::Punctuated,
    spanned::Spanned,
    token::Paren,
    visit::{self, Visit},
};

use super::{Check, Context, forbidden_sites::scan_source};

type Cfgs = Vec<Cfg>;
type TaggedName = (String, Cfgs);
type Env = BTreeMap<String, bool>;
type StrSet = BTreeSet<String>;
type PathBranch = (Option<String>, Cfgs);
type Violations = Vec<Violation>;

pub(crate) mod consts {
    pub(crate) const ID: &str = "dsp_kernel_routes";

    pub(super) const SELECTION_EXPLANATION: &str = concat!(
        "DSP backend selection (`Level::new()`, `Level::fallback()`, `dispatch!`, `platform::`, ",
        "`as platform`) belongs solely in the central route table and its helpers so every routed ",
        "kernel has one source of truth, parity test, and benchmark.",
    );
}

pub(crate) struct DspKernelRoutes;

impl Check<crate::config::ArchConfig> for DspKernelRoutes {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Violations> {
        let cfg = &ctx.config.thresholds.dsp_kernel_routes;
        super::runner::gated(cfg.enabled, || {
            let scoped = ctx.scan.rs_files(ctx.scope)?;
            let mut violations = check_out_of_table_selection(ctx, &scoped)?;
            let src = normalize_scope_path(&cfg.crate_src_dir);
            let bench = normalize_scope_path(&cfg.bench_dir);
            let table = normalize_scope_path(&cfg.route_table);
            let tests = Path::new(&src)
                .parent()
                .map(|p| normalize_scope_path(&p.join("tests").to_string_lossy()));
            let touches = |t: &str| scope_touches_path(ctx, t, &scoped);
            let (src_in, bench_in, tests_in, table_in) = (
                touches(&src),
                touches(&bench),
                tests.as_deref().is_some_and(touches),
                touches(&table),
            );
            if bench_in || table_in {
                check_bench_src_includes(ctx, &mut violations)?;
            }
            if !(table_in || src_in || tests_in || bench_in) {
                return Ok(violations);
            }
            let Some(routes) = parse_table_routes(ctx, &table, &mut violations) else {
                return Ok(violations);
            };
            if table_in || src_in || tests_in {
                check_parity_coverage(ctx, &table, &routes, &mut violations)?;
            }
            if table_in || bench_in {
                check_bench_coverage(ctx, &table, &routes, &mut violations)?;
            }
            Ok(violations)
        })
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

fn scope_touches_path(ctx: &Context<'_>, target: &str, scoped: &[PathBuf]) -> bool {
    let target = normalize_scope_path(target);
    if target.is_empty() {
        return false;
    }
    ctx.scope.key_in_scope(&target)
        || ctx.scope.key_in_scope(&format!("{target}/_"))
        || ctx
            .scope
            .roots(ctx.workspace_root)
            .iter()
            .chain(scoped)
            .any(|p| {
                let rel = relative_to(ctx.workspace_root, p);
                !rel.as_os_str().is_empty()
                    && (rel.starts_with(&target) || Path::new(&target).starts_with(rel))
            })
}

fn check_out_of_table_selection(ctx: &Context<'_>, scoped: &[PathBuf]) -> Result<Violations> {
    let cfg = &ctx.config.thresholds.dsp_kernel_routes;
    let (src_dir, route_dir) = (
        normalize_rel(&cfg.crate_src_dir),
        normalize_rel(&cfg.route_dir),
    );
    let mut violations = Vec::new();
    for path in scoped {
        let rel = normalize_rel(&relative_to(ctx.workspace_root, path).to_string_lossy());
        if !rel.starts_with(&src_dir)
            || rel.starts_with(&route_dir)
            || rel.ends_with("/tests.rs")
            || rel.contains("/tests/")
            || rel.contains("/benches/")
        {
            continue;
        }
        for (line, pat) in scan_source(&fs::read_to_string(path)?, &cfg.selection_patterns) {
            violations.push(
                Violation::deny(
                    consts::ID,
                    format!("{rel}:{line}"),
                    format!("backend selection `{pat}` outside `{route_dir}` in production code"),
                )
                .with_explanation(consts::SELECTION_EXPLANATION.into()),
            );
        }
    }
    Ok(violations)
}

fn parse_table_routes(ctx: &Context<'_>, rel: &str, out: &mut Violations) -> Option<StrSet> {
    let mut deny = |msg: String| {
        out.push(Violation::deny(consts::ID, rel.to_owned(), msg));
        None
    };
    let Ok(content) = fs::read_to_string(ctx.workspace_root.join(rel)) else {
        return deny(format!("missing DSP route table `{rel}`"));
    };
    let Ok(file) = parse_file(&content) else {
        return deny(format!("failed to parse DSP route table `{rel}`"));
    };
    let mut routes = BTreeSet::new();
    collect_routes_from_items(&file.items, &mut routes);
    if routes.is_empty() {
        return deny(format!("no routed kernels declared in `{rel}`"));
    }
    Some(routes)
}

fn path_is(path: &SynPath, name: &str) -> bool {
    path.segments.last().is_some_and(|s| s.ident == name)
}

fn is_route_macro(name: &str) -> bool {
    matches!(name, "routes" | "dispatch_routes" | "type_routes")
}

fn collect_routes_from_items(items: &[Item], out: &mut StrSet) {
    for item in items {
        match item {
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_routes_from_items(inner, out);
                }
            }
            Item::Macro(m) => {
                if m.mac
                    .path
                    .segments
                    .last()
                    .is_some_and(|s| is_route_macro(&s.ident.to_string()))
                {
                    extract_table_entries(m.mac.tokens.clone(), out);
                } else {
                    collect_routes_from_stream(m.mac.tokens.clone(), out);
                }
            }
            _ => {}
        }
    }
}

fn collect_routes_from_stream(stream: TokenStream, out: &mut StrSet) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while let Some(tree) = trees.get(i) {
        if let TokenTree::Ident(ident) = tree
            && is_route_macro(&ident.to_string())
            && matches!(trees.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            && let Some(TokenTree::Group(group)) = trees.get(i + 2)
        {
            extract_table_entries(group.stream(), out);
            i += 3;
            continue;
        }
        if let TokenTree::Group(group) = tree {
            collect_routes_from_stream(group.stream(), out);
        }
        i += 1;
    }
}

fn extract_table_entries(stream: TokenStream, out: &mut StrSet) {
    let trees: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while let Some(tree) = trees.get(i) {
        match tree {
            TokenTree::Punct(p) if p.as_char() == '@' => i += 2,
            TokenTree::Punct(p) if p.as_char() == '$' => i = skip_macro_var(&trees, i),
            TokenTree::Ident(ident) if matches!(trees.get(i + 1), Some(TokenTree::Group(_))) => {
                out.insert(ident.to_string());
                i = skip_to_body_end(&trees, i + 1);
            }
            _ => i += 1,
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

fn skip_to_body_end(trees: &[TokenTree], mut i: usize) -> usize {
    while let Some(tree) = trees.get(i) {
        if let TokenTree::Group(g) = tree
            && g.delimiter() == Delimiter::Brace
        {
            return i + 1;
        }
        i += 1;
    }
    i
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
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
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        check_meta_for_src_path(&attr.meta, &mut self.lines);
        visit::visit_attribute(self, attr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if path_is(&mac.path, "include") && stream_points_to_src(&mac.tokens) {
            self.lines.insert(mac.path.span().start().line);
        }
        scan_macro_stream_for_src_includes(&mac.tokens, &mut self.lines);
        visit::visit_macro(self, mac);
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
        && let Ok((_, nested)) = parse_cfg_attr(list.tokens.clone())
    {
        for inner in &nested {
            check_meta_for_src_path(inner, lines);
        }
    }
}

fn scan_macro_stream_for_src_includes(stream: &TokenStream, lines: &mut BTreeSet<usize>) {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let mut i = 0;
    while let Some(tree) = trees.get(i) {
        if let TokenTree::Ident(ident) = tree
            && ident == "include"
            && matches!(trees.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            && let Some(TokenTree::Group(group)) = trees.get(i + 2)
        {
            if stream_points_to_src(&group.stream()) {
                lines.insert(ident.span().start().line);
            }
            scan_macro_stream_for_src_includes(&group.stream(), lines);
            i += 3;
            continue;
        }
        if let TokenTree::Group(group) = tree {
            scan_macro_stream_for_src_includes(&group.stream(), lines);
        }
        i += 1;
    }
}

fn stream_points_to_src(stream: &TokenStream) -> bool {
    let mut literals = Vec::new();
    collect_lit_strs(stream, &mut literals);
    literals
        .iter()
        .any(|l| path_points_to_src(&normalize_rel(l)))
        || path_points_to_src(&normalize_rel(&literals.concat()))
}

fn collect_lit_strs(stream: &TokenStream, out: &mut Vec<String>) {
    for tree in stream.clone() {
        match tree {
            TokenTree::Literal(lit) => {
                if let Ok(parsed) = parse2::<LitStr>(TokenTree::Literal(lit).into()) {
                    out.push(parsed.value());
                }
            }
            TokenTree::Group(group) => collect_lit_strs(&group.stream(), out),
            _ => {}
        }
    }
}

fn path_points_to_src(norm: &str) -> bool {
    Path::new(norm.trim())
        .components()
        .any(|p| p.as_os_str() == "src")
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

fn check_bench_src_includes(ctx: &Context<'_>, out: &mut Violations) -> Result<()> {
    let mut files = Vec::new();
    collect_rs_files(
        &ctx.workspace_root
            .join(&ctx.config.thresholds.dsp_kernel_routes.bench_dir),
        &mut files,
    )?;
    files.sort();
    for path in files {
        let rel = normalize_rel(&relative_to(ctx.workspace_root, &path).to_string_lossy());
        for line in collect_file_src_includes(&fs::read_to_string(&path)?) {
            out.push(Violation::deny(
                consts::ID,
                format!("{rel}:{line}"),
                "benchmark includes `src/` directly instead of measuring `kithara_dsp::routes`",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
enum Cfg {
    Bool(bool),
    Atom(String),
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
}

impl Parse for Cfg {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(LitBool) {
            return Ok(Self::Bool(input.parse::<LitBool>()?.value));
        }
        let key: Ident = input.parse()?;
        if input.peek(Paren) {
            let content;
            parenthesized!(content in input);
            let args: Cfgs = Punctuated::<Self, Token![,]>::parse_terminated(&content)?
                .into_iter()
                .collect();
            return match key.to_string().as_str() {
                "all" => Ok(Self::All(args)),
                "any" => Ok(Self::Any(args)),
                "not" => match <[Self; 1]>::try_from(args) {
                    Ok([inner]) => Ok(Self::Not(Box::new(inner))),
                    Err(_) => Err(Error::new(key.span(), "expected one arg in `not`")),
                },
                _ => Err(Error::new(key.span(), "unsupported cfg predicate")),
            };
        }
        if input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            let value: LitStr = input.parse()?;
            return Ok(Self::Atom(format!("{key}={}", value.value())));
        }
        let atom = match key.to_string().as_str() {
            "unix" => "target_family=unix".to_owned(),
            "windows" => "target_family=windows".to_owned(),
            other => other.to_owned(),
        };
        Ok(Self::Atom(atom))
    }
}

fn merge_cfgs(a: &[Cfg], b: &[Cfg]) -> Cfgs {
    let mut out = a.to_vec();
    out.extend_from_slice(b);
    out.sort();
    out.dedup();
    out
}

fn is_unix_os(atom: &str) -> bool {
    atom.strip_prefix("target_os=").is_some_and(|os| {
        "linux macos ios android freebsd netbsd openbsd dragonfly solaris illumos"
            .split_whitespace()
            .any(|u| u == os)
    })
}

fn is_unix_atom(atom: &str) -> bool {
    atom == "target_family=unix" || is_unix_os(atom)
}

fn is_windows_atom(atom: &str) -> bool {
    matches!(atom, "target_family=windows" | "target_os=windows")
}

fn single_valued_key(atom: &str) -> Option<&str> {
    atom.split_once('=').and_then(|(k, _)| {
        "target_arch target_os target_env target_abi target_endian target_pointer_width target_vendor"
            .split_whitespace()
            .any(|v| v == k)
            .then_some(k)
    })
}

fn can_assign(atom: &str, val: bool, env: &Env) -> bool {
    if !val {
        return match atom {
            "target_family=unix" => !env.iter().any(|(o, &v)| v && is_unix_os(o)),
            "target_family=windows" => env.get("target_os=windows") != Some(&true),
            _ => true,
        };
    }
    let req_fam = if is_unix_os(atom) {
        Some("target_family=unix")
    } else {
        (atom == "target_os=windows").then_some("target_family=windows")
    };
    if req_fam.is_some_and(|f| env.get(f) == Some(&false)) {
        return false;
    }
    let key = single_valued_key(atom);
    !env.iter().any(|(o, &v)| {
        v && (key.is_some_and(|k| o != atom && single_valued_key(o) == Some(k))
            || (is_unix_atom(atom) && is_windows_atom(o))
            || (is_windows_atom(atom) && is_unix_atom(o)))
    })
}

impl Cfg {
    fn eval_env(&self, env: &Env) -> Option<bool> {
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

    fn first_unassigned(&self, env: &Env) -> Option<String> {
        if self.eval_env(env).is_some() {
            return None;
        }
        match self {
            Self::Bool(_) => None,
            Self::Atom(a) => (!env.contains_key(a)).then(|| a.clone()),
            Self::Not(inner) => inner.first_unassigned(env),
            Self::All(items) | Self::Any(items) => {
                items.iter().find_map(|i| i.first_unassigned(env))
            }
        }
    }
}

fn force_truth(pred: &Cfg, want: bool, env: &mut Env, forced: &mut Vec<String>) -> bool {
    match pred {
        Cfg::Bool(v) => *v == want,
        Cfg::Atom(a) => {
            if let Some(&v) = env.get(a) {
                return v == want;
            }
            if !can_assign(a, want, env) {
                return false;
            }
            env.insert(a.clone(), want);
            forced.push(a.clone());
            true
        }
        Cfg::Not(inner) => force_truth(inner, !want, env, forced),
        Cfg::All(items) if want => items.iter().all(|i| force_truth(i, true, env, forced)),
        Cfg::Any(items) if !want => items.iter().all(|i| force_truth(i, false, env, forced)),
        Cfg::All(items) | Cfg::Any(items) => match items.as_slice() {
            [] => false,
            [only] => force_truth(only, want, env, forced),
            _ => pred.eval_env(env) != Some(!want),
        },
    }
}

fn sat_search(pred: &Cfg, env: &mut Env, budget: &mut usize) -> Option<bool> {
    *budget = budget.checked_sub(1)?;
    let mut forced = Vec::new();
    let res = if !force_truth(pred, true, env, &mut forced) {
        Some(false)
    } else if let Some(v) = pred.eval_env(env) {
        Some(v)
    } else if let Some(atom) = pred.first_unassigned(env) {
        let (mut unknown, mut sat) = (false, false);
        for val in [true, false] {
            if can_assign(&atom, val, env) {
                env.insert(atom.clone(), val);
                let child = sat_search(pred, env, budget);
                env.remove(&atom);
                match child {
                    Some(true) => {
                        sat = true;
                        break;
                    }
                    Some(false) => {}
                    None => unknown = true,
                }
            }
        }
        sat.then_some(true).or_else(|| (!unknown).then_some(false))
    } else {
        Some(false)
    };
    for key in forced {
        env.remove(&key);
    }
    res
}

fn parse_cfg_attr(tokens: TokenStream) -> syn::Result<(Cfg, Vec<Meta>)> {
    (|input: ParseStream<'_>| {
        let cond: Cfg = input.parse()?;
        let _: Token![,] = input.parse()?;
        let attrs = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        Ok((cond, attrs.into_iter().collect()))
    })
    .parse2(tokens)
}

fn meta_to_cfg_predicate(meta: &Meta) -> Option<Cfg> {
    let Meta::List(list) = meta else {
        return None;
    };
    if list.path.is_ident("cfg") {
        return Some(parse2(list.tokens.clone()).unwrap_or(Cfg::Bool(false)));
    }
    if !list.path.is_ident("cfg_attr") {
        return None;
    }
    let Ok((cond, attrs)) = parse_cfg_attr(list.tokens.clone()) else {
        return Some(Cfg::Bool(false));
    };
    let nested: Cfgs = attrs.iter().filter_map(meta_to_cfg_predicate).collect();
    (!nested.is_empty()).then(|| Cfg::Any(vec![Cfg::Not(Box::new(cond)), Cfg::All(nested)]))
}

fn extract_cfg_predicates(attrs: &[Attribute]) -> Cfgs {
    attrs
        .iter()
        .filter_map(|a| meta_to_cfg_predicate(&a.meta))
        .collect()
}

fn combined_cfgs(inherited: &[Cfg], attrs: &[Attribute]) -> Cfgs {
    merge_cfgs(inherited, &extract_cfg_predicates(attrs))
}

fn cfg_sat(predicates: &[Cfg], test_build: Option<bool>) -> Option<bool> {
    if predicates.is_empty() {
        return Some(true);
    }
    let mut env = Env::new();
    if let Some(b) = test_build {
        env.insert("test".to_owned(), b);
    }
    sat_search(&Cfg::All(predicates.to_vec()), &mut env, &mut 4096)
}

fn cfg_is_satisfiable(predicates: &[Cfg], test_build: Option<bool>) -> bool {
    cfg_sat(predicates, test_build) == Some(true)
}

fn stmt_attrs(stmt: &Stmt) -> &[Attribute] {
    match stmt {
        Stmt::Local(l) => &l.attrs,
        Stmt::Item(i) => item_attrs(i),
        Stmt::Macro(m) => &m.attrs,
        Stmt::Expr(_, _) => &[],
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    macro_rules! a {
        ($e:expr; $($v:ident),+) => {
            match $e {
                $(Expr::$v(x) => &x.attrs,)+
                _ => &[],
            }
        };
    }
    a!(expr; Block, Call, MethodCall, Macro, If, Match, ForLoop, While, Loop, Closure, Tuple, Array, Path, Assign, Return, Unsafe, Async, Let, Paren, Group)
}

#[derive(Default)]
struct SymbolNode {
    cfgs: Cfgs,
    scope: String,
    owner: Option<String>,
    parent: Option<usize>,
    route_calls: BTreeSet<TaggedName>,
    refs: BTreeSet<TaggedName>,
    local_children: BTreeMap<String, Vec<usize>>,
}

#[derive(Default)]
struct CallGraph {
    nodes: Vec<SymbolNode>,
    by_name: BTreeMap<String, Vec<usize>>,
}

fn simplify_not(pred: Cfg) -> Cfg {
    match pred {
        Cfg::Bool(v) => Cfg::Bool(!v),
        Cfg::Not(inner) => *inner,
        other => Cfg::Not(Box::new(other)),
    }
}

fn simplify_nary(is_or: bool, mut stack: Cfgs) -> Cfg {
    let mut flat = Cfgs::new();
    stack.reverse();
    while let Some(cur) = stack.pop() {
        match cur {
            Cfg::Bool(v) if v == is_or => return Cfg::Bool(is_or),
            Cfg::Bool(_) => {}
            Cfg::Any(inner) if is_or => stack.extend(inner.into_iter().rev()),
            Cfg::All(inner) if !is_or => stack.extend(inner.into_iter().rev()),
            other => flat.push(other),
        }
    }
    flat.sort();
    flat.dedup();
    if flat
        .iter()
        .any(|p| flat.binary_search(&simplify_not(p.clone())).is_ok())
    {
        return Cfg::Bool(is_or);
    }
    if flat.len() <= 1 {
        return flat.pop().unwrap_or(Cfg::Bool(!is_or));
    }
    if is_or {
        Cfg::Any(flat)
    } else {
        Cfg::All(flat)
    }
}

fn to_pred(cfgs: &[Cfg]) -> Cfg {
    simplify_nary(false, cfgs.to_vec())
}

struct ReachWorklist {
    reach: Vec<Option<Cfg>>,
    in_queue: Vec<bool>,
    queue: VecDeque<usize>,
    test_build: Option<bool>,
}

impl ReachWorklist {
    fn push(&mut self, id: usize, cand: Cfg) {
        if matches!(self.reach[id], Some(Cfg::Bool(true)))
            || !cfg_is_satisfiable(std::slice::from_ref(&cand), self.test_build)
        {
            return;
        }
        let mut next = match &self.reach[id] {
            Some(existing)
                if cfg_sat(
                    &[cand.clone(), simplify_not(existing.clone())],
                    self.test_build,
                ) != Some(true) =>
            {
                return;
            }
            Some(existing) => simplify_nary(true, vec![existing.clone(), cand]),
            None => cand,
        };
        if !matches!(next, Cfg::Bool(true))
            && cfg_sat(&[simplify_not(next.clone())], self.test_build) == Some(false)
        {
            next = Cfg::Bool(true);
        }
        self.reach[id] = Some(next);
        if !self.in_queue[id] {
            self.in_queue[id] = true;
            self.queue.push_back(id);
        }
    }
}

impl CallGraph {
    fn new_node(&mut self, ctx: FileCtx<'_>, cfgs: &[Cfg], parent: Option<usize>) -> usize {
        let id = self.nodes.len();
        self.nodes.push(SymbolNode {
            cfgs: merge_cfgs(cfgs, &[]),
            scope: ctx.scope.into(),
            owner: ctx.owner.map(str::to_owned),
            parent,
            ..SymbolNode::default()
        });
        id
    }

    fn reachable_routes(&self, roots: &[(usize, Cfgs)], test_build: Option<bool>) -> StrSet {
        let mut wl = ReachWorklist {
            reach: vec![None; self.nodes.len()],
            in_queue: vec![false; self.nodes.len()],
            queue: VecDeque::new(),
            test_build,
        };
        for (id, root_cfgs) in roots {
            if let Some(node) = self.nodes.get(*id) {
                wl.push(
                    *id,
                    simplify_nary(false, vec![to_pred(root_cfgs), to_pred(&node.cfgs)]),
                );
            }
        }
        while let Some(u) = wl.queue.pop_front() {
            wl.in_queue[u] = false;
            let Some(path_pred) = wl.reach[u].clone() else {
                continue;
            };
            let node = &self.nodes[u];
            let mut edges: BTreeMap<usize, Cfgs> = BTreeMap::new();
            for (name, site_cfgs) in &node.refs {
                let site_pred = to_pred(site_cfgs);
                for &target_id in self.resolve(u, name) {
                    edges.entry(target_id).or_default().push(site_pred.clone());
                }
            }
            for (target_id, sites) in edges {
                let target = &self.nodes[target_id];
                let cand = simplify_nary(
                    false,
                    vec![
                        path_pred.clone(),
                        simplify_nary(true, sites),
                        to_pred(&target.cfgs),
                    ],
                );
                wl.push(target_id, cand);
            }
        }
        let mut out = StrSet::new();
        for (node, path_opt) in self.nodes.iter().zip(&wl.reach) {
            if let Some(path_pred) = path_opt {
                for (route, site_cfgs) in &node.route_calls {
                    if cfg_is_satisfiable(&[path_pred.clone(), to_pred(site_cfgs)], test_build) {
                        out.insert(route.clone());
                    }
                }
            }
        }
        out
    }

    fn register_named_node(&mut self, name: &str, ctx: FileCtx<'_>, cfgs: &[Cfg]) -> usize {
        let id = self.new_node(ctx, cfgs, None);
        self.by_name
            .entry(qualified(ctx.owner.unwrap_or(ctx.scope), name))
            .or_default()
            .push(id);
        id
    }

    fn resolve(&self, from: usize, name: &str) -> &[usize] {
        let node = &self.nodes[from];
        if !name.contains("::") {
            let mut at = Some(from);
            while let Some(id) = at {
                if let Some(local) = self.nodes[id].local_children.get(name) {
                    return local;
                }
                at = self.nodes[id].parent;
            }
        }
        let key = if let Some(method) = name.strip_prefix("Self::") {
            let Some(owner) = &node.owner else {
                return &[];
            };
            format!("{owner}::{method}")
        } else {
            qualified(&node.scope, name)
        };
        self.by_name
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

struct BodyVisitor<'a> {
    graph: &'a mut CallGraph,
    active_files: &'a mut Vec<PathBuf>,
    ctx_path: PathBuf,
    base: FileCtx<'a>,
    current: usize,
    cfgs: Cfgs,
    test_build: Option<bool>,
}

impl<'ast> Visit<'ast> for BodyVisitor<'_> {
    fn visit_arm(&mut self, arm: &'ast Arm) {
        self.with_attrs(&arm.attrs, |this| visit::visit_arm(this, arm));
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        self.with_attrs(expr_attrs(expr), |this| visit::visit_expr(this, expr));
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

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        if matches!(&*call.receiver, Expr::Path(p) if p.path.is_ident("self")) {
            self.add_ref(&format!("Self::{}", call.method));
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_path(&mut self, expr_path: &'ast ExprPath) {
        let name = if expr_path.qself.is_some() {
            compact_tokens(expr_path)
        } else {
            path_name(&expr_path.path)
        };
        self.add_ref(&name);
        visit::visit_expr_path(self, expr_path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if let Some(resolved) = resolve_include(
            FileCtx {
                path: &self.ctx_path,
                ..self.base
            },
            mac,
        ) {
            if !self.active_files.contains(&resolved)
                && let Ok(content) = fs::read_to_string(&resolved)
            {
                let prev = (
                    std::mem::replace(&mut self.ctx_path, resolved.clone()),
                    std::mem::replace(&mut self.base.is_root, false),
                );
                self.active_files.push(resolved);
                if let Ok(expr) = syn::parse_str::<Expr>(&content) {
                    self.visit_expr(&expr);
                } else if let Ok(block) = syn::parse_str::<syn::Block>(&format!("{{{content}}}")) {
                    self.visit_block(&block);
                } else if let Ok(file) = parse_file(&content) {
                    self.with_attrs(&file.attrs, |this| {
                        for item in &file.items {
                            this.with_attrs(item_attrs(item), |t| t.visit_local_item(item));
                        }
                    });
                }
                self.active_files.pop();
                (self.ctx_path, self.base.is_root) = prev;
            }
            return;
        }
        if let Ok(args) = Punctuated::<Expr, Token![,]>::parse_terminated.parse2(mac.tokens.clone())
        {
            for arg in &args {
                self.visit_expr(arg);
            }
            return;
        }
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

    fn visit_local_item(&mut self, item: &Item) {
        match item {
            Item::Fn(f) => self.with_local_child(&f.sig.ident, |t| t.visit_block(&f.block)),
            Item::Const(c) => self.with_local_child(&c.ident, |t| t.visit_expr(&c.expr)),
            Item::Static(s) => self.with_local_child(&s.ident, |t| t.visit_expr(&s.expr)),
            Item::Macro(m) => self.visit_macro(&m.mac),
            _ => {}
        }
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
        let child_id = self.graph.new_node(
            FileCtx {
                owner: None,
                ..self.base
            },
            &self.cfgs,
            Some(self.current),
        );
        self.graph.nodes[self.current]
            .local_children
            .entry(ident.to_string())
            .or_default()
            .push(child_id);
        let prev = std::mem::replace(&mut self.current, child_id);
        f(self);
        self.current = prev;
    }
}

fn route_name_from_path(path: &SynPath) -> Option<String> {
    let mut segments = path.segments.iter().rev();
    let (last, route) = (segments.next()?, segments.next()?);
    (last.ident == "routes").then(|| route.ident.to_string())
}

fn scan_token_stream_calls(stream: &TokenStream, cfgs: &[Cfg], node: &mut SymbolNode) {
    for (path, called) in macro_paths(stream) {
        if called && let Some(route) = route_name_from_path(&path) {
            node.route_calls.insert((route, cfgs.to_vec()));
        }
        node.refs.insert((path_name(&path), cfgs.to_vec()));
    }
}

fn is_test_entrypoint(attrs: &[Attribute]) -> bool {
    attrs_have_test_marker(attrs)
        || attrs
            .iter()
            .any(|a| path_is(a.path(), "rstest") || path_is(a.path(), "wasm_bindgen_test"))
}

fn record_test_attr_refs(attrs: &[Attribute], cfgs: &[Cfg], node: &mut SymbolNode) {
    let site = merge_cfgs(cfgs, &[]);
    for attr in attrs {
        let skip = attr.path().segments.last().is_some_and(|s| {
            "cfg cfg_attr doc allow expect warn deny forbid ignore should_panic inline must_use"
                .split_whitespace()
                .any(|k| s.ident == k)
        });
        if !skip && let Meta::List(list) = &attr.meta {
            scan_token_stream_calls(&list.tokens, &site, node);
        }
    }
}

fn macro_paths(stream: &TokenStream) -> Vec<(SynPath, bool)> {
    let mut out = Vec::new();
    let parser = |input: ParseStream<'_>| -> syn::Result<()> {
        while !input.is_empty() {
            let fork = input.fork();
            if let Ok(path) = fork.parse::<SynPath>() {
                let called = matches!(fork.fork().parse::<TokenTree>(), Ok(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis && g.stream().is_empty());
                input.advance_to(&fork);
                out.push((path, called));
            } else if let TokenTree::Group(group) = input.parse::<TokenTree>()? {
                out.extend(macro_paths(&group.stream()));
            }
        }
        Ok(())
    };
    let _ = parser.parse2(stream.clone());
    out
}

fn compact_tokens(value: &impl ToTokens) -> String {
    value
        .to_token_stream()
        .to_string()
        .replace(' ', "")
        .replace("::<", "<")
}

fn path_name(path: &SynPath) -> String {
    let mut path = path.clone();
    if let Some(last) = path.segments.last_mut() {
        last.arguments = PathArguments::None;
    }
    compact_tokens(&path)
}

fn qualified(scope: &str, name: &str) -> String {
    if let Some(name) = name.strip_prefix("crate::") {
        return name.into();
    }
    if name.starts_with("::") {
        return name.into();
    }
    let (mut scope, mut name) = (scope, name.strip_prefix("self::").unwrap_or(name));
    while let Some(rest) = name.strip_prefix("super::") {
        scope = scope.rsplit_once("::").map_or("", |(parent, _)| parent);
        name = rest;
    }
    if scope.is_empty() {
        name.into()
    } else {
        format!("{scope}::{name}")
    }
}

fn scoped_names(scope: &str, names: Vec<String>, cfgs: &[Cfg]) -> Vec<TaggedName> {
    names
        .into_iter()
        .map(|name| (qualified(scope, &name), cfgs.to_vec()))
        .collect()
}

fn target_roots(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    collect_rs_files(dir, &mut all)?;
    all.retain(|p| {
        p.parent() == Some(dir)
            || (p.file_name() == Some(OsStr::new("main.rs"))
                && p.parent().and_then(Path::parent) == Some(dir))
    });
    all.sort();
    Ok(all)
}

fn inside_root(candidate: &Path, root: &Path) -> Option<PathBuf> {
    if !candidate.is_file() {
        return None;
    }
    let canon = candidate.canonicalize().ok()?;
    canon
        .starts_with(&root.canonicalize().ok()?)
        .then_some(canon)
}

fn collect_meta_paths(meta: &Meta, prefix: &mut Cfgs, out: &mut Vec<(Cfgs, String)>) {
    if meta.path().is_ident("path")
        && let Meta::NameValue(nv) = meta
        && let Expr::Lit(expr_lit) = &nv.value
        && let Lit::Str(lit) = &expr_lit.lit
    {
        out.push((prefix.clone(), lit.value()));
        return;
    }
    if let Meta::List(list) = meta
        && list.path.is_ident("cfg_attr")
        && let Ok((cond, attrs)) = parse_cfg_attr(list.tokens.clone())
    {
        prefix.push(cond);
        for inner in &attrs {
            collect_meta_paths(inner, prefix, out);
        }
        prefix.pop();
    }
}

fn mod_path_branches(attrs: &[Attribute], cfgs: &[Cfg], tb: Option<bool>) -> Vec<PathBranch> {
    let (mut specs, mut prefix) = (Vec::new(), Vec::new());
    for attr in attrs {
        collect_meta_paths(&attr.meta, &mut prefix, &mut specs);
    }
    let (mut branches, mut default_cfgs, mut has_uncond) = (Vec::new(), cfgs.to_vec(), false);
    for (conds, rel) in specs {
        if conds.is_empty() {
            has_uncond = true;
        } else {
            default_cfgs.push(Cfg::Not(Box::new(Cfg::All(conds.clone()))));
        }
        let branch_cfgs = merge_cfgs(cfgs, &conds);
        if cfg_is_satisfiable(&branch_cfgs, tb) {
            branches.push((Some(rel), branch_cfgs));
        }
    }
    if !has_uncond {
        let default_cfgs = merge_cfgs(&default_cfgs, &[]);
        if cfg_is_satisfiable(&default_cfgs, tb) {
            branches.push((None, default_cfgs));
        }
    }
    branches
}

#[derive(Clone, Copy)]
struct FileCtx<'a> {
    path: &'a Path,
    mod_dir: &'a Path,
    root_dir: &'a Path,
    is_root: bool,
    in_test: bool,
    scope: &'a str,
    owner: Option<&'a str>,
}

fn resolve_explicit_mod_path(ctx: FileCtx<'_>, rel: &str) -> Option<(PathBuf, PathBuf)> {
    let resolved = inside_root(&ctx.mod_dir.join(rel), ctx.root_dir).or_else(|| {
        ctx.path
            .parent()
            .and_then(|p| inside_root(&p.join(rel), ctx.root_dir))
    })?;
    Some((resolved.clone(), resolved.parent()?.to_path_buf()))
}

fn resolve_default_mod_path(ctx: FileCtx<'_>, ident: &Ident) -> Option<(PathBuf, PathBuf)> {
    let name = ident.to_string();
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
        .find_map(|c| inside_root(&c, ctx.root_dir))?;
    let dir = if resolved.file_name() == Some(OsStr::new("mod.rs")) {
        resolved.parent()?.to_path_buf()
    } else {
        resolved.with_extension("")
    };
    Some((resolved, dir))
}

fn resolve_include(ctx: FileCtx<'_>, mac: &syn::Macro) -> Option<PathBuf> {
    if !path_is(&mac.path, "include") {
        return None;
    }
    let lit = parse2::<LitStr>(mac.tokens.clone()).ok()?;
    inside_root(&ctx.path.parent()?.join(lit.value()), ctx.root_dir)
}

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
    fn body_visitor<'a>(
        &'a mut self,
        base: FileCtx<'a>,
        current: usize,
        cfgs: &[Cfg],
    ) -> BodyVisitor<'a> {
        let test_build = self.test_build();
        BodyVisitor {
            graph: &mut self.graph,
            active_files: &mut self.active_files,
            ctx_path: base.path.to_path_buf(),
            base,
            current,
            cfgs: cfgs.to_vec(),
            test_build,
        }
    }

    fn is_parity(&self) -> bool {
        self.parity_scope.is_some()
    }

    fn register_expr_node(&mut self, ctx: FileCtx<'_>, ident: &Ident, expr: &Expr, cfgs: &[Cfg]) {
        let current = self
            .graph
            .register_named_node(&ident.to_string(), ctx, cfgs);
        self.body_visitor(ctx, current, cfgs).visit_expr(expr);
    }

    fn register_fn_node(
        &mut self,
        ctx: FileCtx<'_>,
        fn_parts: (&Ident, &[Attribute], &syn::Block),
        cfgs: &[Cfg],
        top_level: bool,
    ) {
        let (ident, attrs, block) = fn_parts;
        let name = ident.to_string();
        let node_id = self.graph.register_named_node(&name, ctx, cfgs);
        self.body_visitor(ctx, node_id, cfgs).visit_block(block);
        let site = merge_cfgs(cfgs, &[]);
        if self.is_parity() {
            if is_test_entrypoint(attrs) {
                record_test_attr_refs(attrs, cfgs, &mut self.graph.nodes[node_id]);
                self.roots.push((node_id, site));
            }
        } else if top_level {
            if (name == "main" && ctx.scope.is_empty())
                || attrs.iter().any(|a| a.path().is_ident("bench"))
            {
                self.roots.push((node_id, site.clone()));
            }
            for attr in attrs {
                if path_is(attr.path(), "benchmark")
                    && let Meta::List(list) = &attr.meta
                    && let Some((bench_id, targets)) = parse_metabench_attr(&list.tokens, &name)
                {
                    self.metabench_defs
                        .entry(qualified(ctx.scope, &bench_id))
                        .or_default()
                        .extend(scoped_names(ctx.scope, targets, &site));
                }
            }
        }
    }

    fn register_impl(
        &mut self,
        ctx: FileCtx<'_>,
        item_impl: &syn::ItemImpl,
        inherited_cfgs: &[Cfg],
    ) {
        let mut owner = compact_tokens(&item_impl.self_ty);
        if let Some((path, _)) = &item_impl.trait_ {
            owner = format!("<{owner}as{}>", compact_tokens(path));
        }
        let owner = qualified(ctx.scope, &owner);
        let ctx = FileCtx {
            owner: Some(&owner),
            ..ctx
        };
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
            let allow = !self.is_parity() || ctx.in_test || attrs_are_test_only(attrs);
            match member {
                ImplItem::Fn(m) if allow || attrs_have_test_marker(attrs) => {
                    self.register_fn_node(ctx, (&m.sig.ident, attrs, &m.block), &cfgs, false);
                }
                ImplItem::Const(c) if allow => {
                    self.register_expr_node(ctx, &c.ident, &c.expr, &cfgs);
                }
                _ => {}
            }
        }
    }

    fn register_items(
        &mut self,
        items: &[Item],
        ctx: FileCtx<'_>,
        inherited_cfgs: &[Cfg],
    ) -> Result<()> {
        for item in items {
            let cfgs = combined_cfgs(inherited_cfgs, item_attrs(item));
            if !cfg_is_satisfiable(&cfgs, self.test_build()) {
                continue;
            }
            let in_test = ctx.in_test || (self.is_parity() && item_is_test_only(item));
            let sub = FileCtx { in_test, ..ctx };
            match item {
                Item::Mod(m) => self.register_mod(m, sub, &cfgs)?,
                Item::Macro(m) => {
                    if let Some(p) = resolve_include(sub, &m.mac) {
                        self.visit_file(FileCtx { path: &p, ..sub }, &cfgs)?;
                    } else if !self.is_parity() {
                        self.register_macro(sub, &m.mac, &cfgs);
                    }
                }
                Item::Fn(f) if in_test => {
                    self.register_fn_node(sub, (&f.sig.ident, &f.attrs, &f.block), &cfgs, true);
                }
                Item::Impl(i) => self.register_impl(sub, i, &cfgs),
                Item::Const(c) if in_test => {
                    self.register_expr_node(sub, &c.ident, &c.expr, &cfgs);
                }
                Item::Static(s) if in_test => {
                    self.register_expr_node(sub, &s.ident, &s.expr, &cfgs);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn register_macro(&mut self, ctx: FileCtx<'_>, mac: &syn::Macro, cfgs: &[Cfg]) {
        let Some(last) = mac.path.segments.last() else {
            return;
        };
        let site = merge_cfgs(cfgs, &[]);
        match last.ident.to_string().as_str() {
            "criterion_group" => {
                if let Some((group, targets)) = parse_criterion_group(&mac.tokens) {
                    self.criterion_groups
                        .entry(qualified(ctx.scope, &group))
                        .or_default()
                        .extend(scoped_names(ctx.scope, targets, &site));
                }
            }
            "criterion_main" => {
                self.criterion_mains.extend(scoped_names(
                    ctx.scope,
                    idents_csv(&mac.tokens),
                    &site,
                ));
            }
            "main" if mac.path.segments.iter().any(|s| s.ident == "metabench") => {
                self.register_metabench_main(ctx, &mac.tokens, &site);
            }
            _ => {}
        }
    }

    fn register_metabench_main(&mut self, ctx: FileCtx<'_>, tokens: &TokenStream, site: &[Cfg]) {
        for (key, rhs) in split_kv(tokens, ',') {
            if key == "criterion" {
                if let Some(name) = last_path_ident(&rhs) {
                    self.root_names
                        .push((qualified(ctx.scope, &name), site.to_vec()));
                }
            } else if key == "benchmarks"
                && let Some(TokenTree::Group(group)) = rhs.into_iter().next()
                && group.delimiter() == Delimiter::Bracket
            {
                self.metabench_ids.extend(scoped_names(
                    ctx.scope,
                    idents_csv(&group.stream()),
                    site,
                ));
            }
        }
    }

    fn register_mod(&mut self, m: &syn::ItemMod, ctx: FileCtx<'_>, cfgs: &[Cfg]) -> Result<()> {
        let scope = qualified(ctx.scope, &m.ident.to_string());
        let ctx = FileCtx {
            scope: &scope,
            owner: None,
            ..ctx
        };
        for (rel, b_cfgs) in mod_path_branches(&m.attrs, cfgs, self.test_build()) {
            if let Some((_, inner)) = &m.content {
                let d = ctx.mod_dir.join(rel.unwrap_or_else(|| m.ident.to_string()));
                let sub = FileCtx {
                    mod_dir: &d,
                    is_root: false,
                    ..ctx
                };
                self.register_items(inner, sub, &b_cfgs)?;
            } else if let Some((p, d)) = rel.map_or_else(
                || resolve_default_mod_path(ctx, &m.ident),
                |r| resolve_explicit_mod_path(ctx, &r),
            ) {
                let sub = FileCtx {
                    path: &p,
                    mod_dir: &d,
                    is_root: false,
                    ..ctx
                };
                self.visit_file(sub, &b_cfgs)?;
            }
        }
        Ok(())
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

    fn test_build(&self) -> Option<bool> {
        self.is_parity().then_some(true)
    }

    fn visit_file(&mut self, ctx: FileCtx<'_>, inherited_cfgs: &[Cfg]) -> Result<()> {
        let Ok(canon) = ctx.path.canonicalize() else {
            return Ok(());
        };
        if let Some((canon_ws, route_dir)) = &self.parity_scope {
            let rel = normalize_rel(&relative_to(canon_ws, &canon).to_string_lossy());
            if rel.starts_with(route_dir.as_str()) {
                return Ok(());
            }
        }
        if self.active_files.contains(&canon) {
            return Ok(());
        }
        let Ok(file) = parse_file(&fs::read_to_string(&canon)?) else {
            return Ok(());
        };
        let cfgs = combined_cfgs(inherited_cfgs, &file.attrs);
        if !cfg_is_satisfiable(&cfgs, self.test_build()) {
            return Ok(());
        }
        let in_test = ctx.in_test || (self.is_parity() && attrs_are_test_only(&file.attrs));
        self.active_files.push(canon.clone());
        let file_ctx = FileCtx {
            path: &canon,
            in_test,
            ..ctx
        };
        self.register_items(&file.items, file_ctx, &cfgs)?;
        self.active_files.pop();
        Ok(())
    }

    fn visit_root(
        &mut self,
        path: &Path,
        mod_dir: &Path,
        root_dir: &Path,
        in_test: bool,
    ) -> Result<()> {
        let ctx = FileCtx {
            path,
            mod_dir,
            root_dir,
            is_root: true,
            in_test,
            scope: "",
            owner: None,
        };
        self.visit_file(ctx, &[])
    }
}

fn emit_missing(routes: &StrSet, covered: &StrSet, rel: &str, what: &str, out: &mut Violations) {
    for route in routes {
        if !covered.contains(route) {
            out.push(Violation::deny(
                consts::ID,
                format!("{rel}:{route}"),
                format!("routed kernel `{route}` has no {what} calling `{route}::routes()`"),
            ));
        }
    }
}

fn check_parity_coverage(
    ctx: &Context<'_>,
    rel: &str,
    routes: &StrSet,
    out: &mut Violations,
) -> Result<()> {
    let cfg = &ctx.config.thresholds.dsp_kernel_routes;
    let ws = ctx.workspace_root;
    let canon_ws = ws.canonicalize().unwrap_or_else(|_| ws.to_path_buf());
    let src_dir = ws.join(&cfg.crate_src_dir);
    let mut tested = StrSet::new();
    let mut visit = |p: &Path, dir: &Path, root: &Path, in_test| -> Result<()> {
        let mut c = CoverageCollector {
            parity_scope: Some((canon_ws.clone(), normalize_rel(&cfg.route_dir))),
            ..Default::default()
        };
        c.visit_root(p, dir, root, in_test)?;
        tested.extend(c.graph.reachable_routes(&c.roots, Some(true)));
        Ok(())
    };
    for name in ["lib.rs", "main.rs"] {
        let p = src_dir.join(name);
        if p.is_file() {
            visit(&p, &src_dir, &src_dir, false)?;
        }
    }
    let bin_dir = src_dir.join("bin");
    for e in target_roots(&bin_dir)? {
        visit(&e, e.parent().unwrap_or(&bin_dir), &src_dir, false)?;
    }
    if let Some(tests_dir) = src_dir.parent().map(|r| r.join("tests")) {
        for e in target_roots(&tests_dir)? {
            visit(&e, e.parent().unwrap_or(&tests_dir), &tests_dir, true)?;
        }
    }
    emit_missing(routes, &tested, rel, "parity test", out);
    Ok(())
}

fn split_top_level(stream: &TokenStream, separator: char) -> Vec<TokenStream> {
    let (mut parts, mut current) = (Vec::new(), TokenStream::new());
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
        .map(|p| path_name(&p))
}

fn idents_csv(tokens: &TokenStream) -> Vec<String> {
    split_top_level(tokens, ',')
        .into_iter()
        .filter_map(|t| last_path_ident(&t))
        .collect()
}

fn parse_criterion_group(tokens: &TokenStream) -> Option<(String, Vec<String>)> {
    if !tokens
        .clone()
        .into_iter()
        .any(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == '='))
    {
        let mut iter = idents_csv(tokens).into_iter();
        return Some((iter.next()?, iter.collect()));
    }
    let (mut group, mut targets) = (None, Vec::new());
    for (key, rhs) in split_kv(tokens, ';') {
        if key == "name" {
            group = last_path_ident(&rhs);
        } else if key == "targets" {
            targets.extend(idents_csv(&rhs));
        }
    }
    Some((group?, targets))
}

fn parse_metabench_attr(tokens: &TokenStream, fn_name: &str) -> Option<(String, Vec<String>)> {
    let parts = split_top_level(tokens, ',');
    let bench_id = parts.first().and_then(last_path_ident)?;
    let mut targets = vec![fn_name.to_owned()];
    targets.extend(
        split_kv(tokens, ',')
            .into_iter()
            .filter_map(|(_, rhs)| last_path_ident(&rhs)),
    );
    Some((bench_id, targets))
}

fn check_bench_coverage(
    ctx: &Context<'_>,
    rel: &str,
    routes: &StrSet,
    out: &mut Violations,
) -> Result<()> {
    let root = ctx
        .workspace_root
        .join(&ctx.config.thresholds.dsp_kernel_routes.bench_dir);
    let mut benched = StrSet::new();
    for entry in target_roots(&root)? {
        let mut c = CoverageCollector::default();
        c.visit_root(&entry, entry.parent().unwrap_or(&root), &root, true)?;
        let roots = c.resolve_bench_roots();
        benched.extend(c.graph.reachable_routes(&roots, None));
    }
    emit_missing(routes, &benched, rel, "benchmark row", out);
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

    const P_ALL: &str = "#[test]\nfn parity() { let _ = (table::ramp::routes(), table::first_quiet::routes(), table::fft_dft::routes()); }";
    const B_ALL: &str = "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
    const B_SRC_INC: &str = "include!(\"../src/internal.rs\");\nfn bench_rows() { let _ = dsp::routes::ramp::routes(); }\ncriterion_group!(benches, bench_rows);\ncriterion_main!(benches);";

    fn ws(prod: &str, t: &str, b: &str, extra: &[(&str, &str)]) -> Result<TempDir> {
        const TABLE_RS: &str = concat!(
            "macro_rules! v { ($($m:tt)*) => { crate::route::routes! { $($m)* ramp(o: &mut [f32]) -> usize { simd: crate::r; entry: crate::r; targets: [Simd, Simd, Simd]; } } }; }\n",
            "macro_rules! d { ($($m:tt)*) => { crate::route::dispatch_routes! { $($m)* first_quiet[P](p: &[P]) -> usize => (p: &[&[f32]]) -> usize { simd: crate::q; entry: crate::q; targets: [Simd, Simd, Simd]; } } }; }\n",
            "mod s { macro_rules! t { ($($m:tt)*) => { crate::route::type_routes! { $($m)* fft_dft { runner: crate::R; kernel: fn(&mut crate::R); entry: crate::R::e; targets: [Platform, Simd, Simd]; } } }; } }\n",
        );

        let dir = tempdir()?;
        let root = dir.path();
        let ws_toml = "[workspace]\nmembers=[\"crates/dsp\"]\nresolver=\"2\"\n";
        fs::write(root.join("Cargo.toml"), ws_toml)?;
        let lib = format!(
            "pub mod route;\n{prod}\n#[cfg(test)]\nmod tests {{\n    fn allow_fallback() {{ let _ = Level::fallback(); }}\n    {t}\n}}\n"
        );
        let bench = format!("{b}\n");
        let pkg = "[package]\nname=\"dsp\"\nversion=\"0.1.0\"\nedition=\"2024\"\n";
        for &(rel, body) in [
            ("Cargo.toml", pkg),
            ("src/route/table.rs", TABLE_RS),
            ("src/lib.rs", &lib),
            ("benches/kernels.rs", &bench),
        ]
        .iter()
        .chain(extra.iter())
        {
            let p = root.join("crates/dsp").join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(p, body)?;
        }
        Ok(dir)
    }

    fn ws0(prod: &str, t: &str, b: &str) -> Result<TempDir> {
        ws(prod, t, b, &[])
    }

    fn ok_ws(t: &str, b: &str) -> Result<TempDir> {
        ws("pub fn ok() {}", t, b, &[])
    }

    fn check(root: &Path, crates: &[&str], paths: &[&str]) -> Result<Vec<String>> {
        let md = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .exec()?;
        let mut cfg = ArchConfig::default();
        let pats = "Level::new,Level::fallback,dispatch!,platform::,as platform";
        cfg.thresholds.dsp_kernel_routes = DspKernelRoutesThreshold {
            enabled: true,
            crate_src_dir: "crates/dsp/src/".into(),
            route_dir: "crates/dsp/src/route/".into(),
            route_table: "crates/dsp/src/route/table.rs".into(),
            bench_dir: "crates/dsp/benches/".into(),
            selection_patterns: pats.split(',').map(Into::into).collect(),
        };
        let cv = crates.iter().map(|s| (*s).into()).collect();
        let pv = paths.iter().map(PathBuf::from).collect();
        let res = DspKernelRoutes.run(&Context::new(
            &cfg,
            &md,
            root,
            &Scope::new(cv, pv),
            &kithara_devtools_ratchet::scan::Scan::new(root),
            &kithara_devtools_ratchet::SharedIndexes::default(),
        ))?;
        Ok(res
            .into_iter()
            .map(|v| format!("{} :: {}", v.key, v.message))
            .collect())
    }

    fn rep(d: &TempDir) -> Result<String> {
        Ok(check(d.path(), &[], &[])?.join("\n"))
    }

    fn has(out: &str, needles: &str) {
        for n in needles.split('|') {
            assert!(out.contains(n), "missing `{n}` in:\n{out}");
        }
    }

    fn missing_all(out: &str, kind: &str) {
        for r in ["ramp", "first_quiet", "fft_dft"] {
            let msg = format!("`{r}` has no {kind}");
            assert!(out.contains(&msg), "missing `{r}` ({kind}) in:\n{out}");
        }
    }

    fn missing_both(d: &TempDir) -> Result<()> {
        let r = rep(d)?;
        missing_all(&r, "parity test");
        missing_all(&r, "benchmark row");
        Ok(())
    }

    fn ok(d: &TempDir) -> Result<()> {
        let out = check(d.path(), &[], &[])?;
        assert!(out.is_empty(), "{out:?}");
        Ok(())
    }

    #[test]
    fn clean_fixture_passes_all_subchecks() -> Result<()> {
        let t = "fn quiet_rows() { let _ = table::first_quiet::routes(); }\n#[kithara::test]\n#[case::routed(quiet_rows)]\nfn parity(#[case] rows: fn()) { rows(); let _ = (table::ramp::routes(), table::fft_dft::routes()); }";
        ok(&ok_ws(t, B_ALL)?)
    }

    #[test]
    fn metabench_and_sibling_includes_satisfy_bench_coverage() -> Result<()> {
        let b = "include!(\"suite.rs\");\nfn prepare_fft() { let _ = dsp::routes::fft_dft::routes(); }\n#[metabench::benchmark(BENCH_FFT, \"fft\", \"case\", gungraun_setup = prepare_fft)]\n#[bench::n256(256)]\nfn run_fft() {}\nmetabench::main!(criterion = criterion_benches, benchmarks = [BENCH_FFT]);";
        let s = "fn criterion_benches(c: &mut Criterion) { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes()); }";
        ok(&ws("pub fn ok() {}", P_ALL, b, &[("benches/suite.rs", s)])?)
    }

    #[test]
    fn catches_out_of_table_selection_and_missing_parity_and_bench_and_src_includes() -> Result<()>
    {
        let prod = "pub fn bad() { let _ = Level::new(); }";
        let par = "#[test]\nfn parity() { let _ = table::ramp::routes(); }";
        let d = ws0(prod, par, B_SRC_INC)?;
        let n = "crates/dsp/src/lib.rs:2|first_quiet` has no parity test|fft_dft` has no parity test|first_quiet` has no benchmark row|fft_dft` has no benchmark row|crates/dsp/benches/kernels.rs:1";
        has(&rep(&d)?, n);
        Ok(())
    }

    #[test]
    fn missing_route_table_emits_violation_instead_of_failing_open() -> Result<()> {
        let d = ok_ws("", "")?;
        fs::remove_file(d.path().join("crates/dsp/src/route/table.rs"))?;
        assert!(rep(&d)?.contains("missing DSP route table"));
        let out = check(d.path(), &["dsp"], &[])?.join("\n");
        assert!(out.contains("missing DSP route table"));
        assert!(check(d.path(), &["other"], &[])?.is_empty());
        Ok(())
    }

    #[test]
    fn benches_only_scope_catches_src_includes_and_missing_benches_even_without_table() -> Result<()>
    {
        let t = "#[test]\nfn only_ramp() { let _ = table::ramp::routes(); }";
        let d = ok_ws(t, B_SRC_INC)?;
        let p = "crates/dsp/benches";
        let w = check(d.path(), &[], &[p])?.join("\n");
        has(
            &w,
            "crates/dsp/benches/kernels.rs:1|first_quiet` has no benchmark row",
        );
        assert!(!w.contains("has no parity test"), "{w}");
        fs::remove_file(d.path().join("crates/dsp/src/route/table.rs"))?;
        let w2 = check(d.path(), &[], &[p])?.join("\n");
        has(
            &w2,
            "crates/dsp/benches/kernels.rs:1|missing DSP route table",
        );
        Ok(())
    }

    #[test]
    fn cfg_not_test_and_any_test_production_selection_are_flagged() -> Result<()> {
        let p = "#[cfg(not(test))]\nfn kernel() { let _ = Level::new(); }\n#[cfg(any(test, feature = \"routes\"))]\nfn gated() { let _ = Level::fallback(); }";
        let r = rep(&ws0(p, P_ALL, B_ALL)?)?;
        has(&r, "crates/dsp/src/lib.rs:3|crates/dsp/src/lib.rs:5");
        assert!(!r.contains("allow_fallback"), "{r}");
        Ok(())
    }

    #[test]
    fn string_literals_and_uncalled_helpers_do_not_satisfy_coverage() -> Result<()> {
        let t = "fn dead_helper() { let _ = table::first_quiet::routes(); }\n#[test]\nfn fake_parity() {\n    fn nested_dead() { let _ = table::fft_dft::routes(); }\n    let _ = (\"table::ramp::routes()\", \"table::first_quiet::routes()\", \"table::fft_dft::routes()\");\n}";
        let b = "fn dead_bench() { let _ = dsp::routes::ramp::routes(); }\nfn unlinked_group() { let _ = dsp::routes::first_quiet::routes(); }\ncriterion_group!(orphan, unlinked_group);\nfn registered() { fn nested_dead() { let _ = dsp::routes::fft_dft::routes(); } let _ = \"dsp::routes::ramp::routes()\"; }\ncriterion_group!(benches, registered);\ncriterion_main!(benches);";
        missing_both(&ok_ws(t, b)?)
    }

    #[test]
    fn multiline_src_includes_and_path_attrs_are_caught() -> Result<()> {
        let b = "include!(concat!(\n    env!(\"CARGO_MANIFEST_DIR\"),\n    \"/src/backend/portable.rs\"\n));\n#[path =\n    \"../src/internal.rs\"]\nmod internal;\n#[cfg_attr(\n    all(),\n    path = \"../src/other.rs\"\n)]\nmod other;\nfn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
        let n = "crates/dsp/benches/kernels.rs:1|crates/dsp/benches/kernels.rs:5|crates/dsp/benches/kernels.rs:10";
        has(&rep(&ok_ws(P_ALL, b)?)?, n);
        Ok(())
    }

    #[test]
    fn disabled_test_cfgs_do_not_satisfy_parity_coverage() -> Result<()> {
        let dis = format!("#![cfg(not(test))]\n{P_ALL}\n");
        let dead = "#[cfg(not(test))] #[test] fn f1() { let _ = table::ramp::routes(); }\n#[cfg(all(feature = \"routes\", not(test)))] #[test] fn f2() { let _ = table::ramp::routes(); }\n#[cfg(not(any(test, feature = \"routes\")))] #[test] fn f3() { let _ = table::first_quiet::routes(); }\n#[cfg(any())] #[test] fn f4() { let _ = table::first_quiet::routes(); }\n#[cfg(false)] #[test] fn f5() { let _ = table::first_quiet::routes(); }\n#[cfg_attr(test, cfg(not(test)))] #[test] fn f6() { let _ = table::fft_dft::routes(); }\n#[cfg(feature = \"a\")] mod c { #[cfg(not(feature = \"a\"))] #[test] fn f7() { let _ = table::fft_dft::routes(); } }\n#[cfg(not(test))] mod m { #[test] fn f8() { let _ = table::ramp::routes(); } }\n#[test] fn inner() { #[cfg(not(test))] { let _ = table::fft_dft::routes(); } }\n";
        let top = "#[cfg(not(test))]\n#[test]\nfn top() { let _ = table::ramp::routes(); }";
        let d = ws(top, dead, B_ALL, &[("tests/disabled.rs", &dis)])?;
        missing_all(&rep(&d)?, "parity test");
        let live = "#[cfg(any(not(test), feature = \"routes\"))] #[test] fn p1() { let _ = table::ramp::routes(); }\n#[cfg(all(test, feature = \"routes\"))] #[test] fn p2() { let _ = table::first_quiet::routes(); }\n#[cfg(not(all(not(test), feature = \"routes\")))] #[test] fn p3() { let _ = table::fft_dft::routes(); }";
        ok(&ok_ws(live, B_ALL)?)
    }

    #[test]
    fn disabled_external_mods_and_includes_do_not_satisfy_coverage() -> Result<()> {
        let dx = [
            ("src/dead_mod.rs", P_ALL),
            ("src/dead_inc.rs", P_ALL),
            ("src/orphan_tests.rs", P_ALL),
            ("benches/kernels/dead_bench.rs", B_ALL),
            ("benches/sub/dead_suite.rs", B_ALL),
            ("benches/sub/orphan_bench.rs", B_ALL),
        ];
        let dp = "#[cfg(any())] mod dead_mod;\n#[cfg(any())] include!(\"dead_inc.rs\");";
        let db = "#[cfg(any())] mod dead_bench;\n#[cfg(any())] include!(\"sub/dead_suite.rs\");\nfn empty() {}\ncriterion_group!(benches, empty);\ncriterion_main!(benches);";
        missing_both(&ws(dp, "", db, &dx)?)?;
        let lm = "pub fn b_mod() { let _ = dsp::routes::ramp::routes(); }";
        let ls = "fn b() { live_mod::b_mod(); let _ = (dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);";
        let lx = [
            ("src/live_tests.rs", P_ALL),
            ("benches/kernels/live_mod.rs", lm),
            ("benches/sub/live_suite.rs", ls),
        ];
        let lb = "mod live_mod;\ninclude!(\"sub/live_suite.rs\");\ncriterion_main!(benches);";
        ok(&ws(
            "pub fn ok() {}\n#[cfg(test)] mod live_tests;",
            "",
            lb,
            &lx,
        )?)
    }

    #[test]
    fn mutually_exclusive_cfg_call_paths_do_not_satisfy_coverage() -> Result<()> {
        let p = "#[cfg(target_os = \"windows\")] mod win_mod;\n#[cfg(target_os = \"linux\")] #[cfg(test)] fn lin_fn() { let _ = table::ramp::routes(); }";
        let t = "#[cfg(target_os = \"windows\")] fn win_only() { let _ = table::ramp::routes(); }\n#[cfg(target_os = \"linux\")] #[test] fn t_os() { win_only(); }\n#[cfg(windows)] fn win_fam() { let _ = table::first_quiet::routes(); }\nfn mid() { win_fam(); }\n#[cfg(unix)] #[test] fn t_fam() { mid(); }\nfn no_feat() { #[cfg(not(feature = \"a\"))] { let _ = table::fft_dft::routes(); } }\n#[cfg(feature = \"a\")] #[test] fn t_feat() { no_feat(); }\n";
        let b = "#[cfg(target_os = \"windows\")] fn b_win() { let _ = dsp::routes::ramp::routes(); }\n#[cfg(target_os = \"linux\")] fn b_lin() { b_win(); }\ncriterion_group!(g_lin, b_lin);\ncriterion_main!(g_lin);\n#[cfg(target_os = \"windows\")] include!(\"sub/win_group.rs\");\n#[cfg(target_os = \"linux\")] criterion_main!(g_win);\n";
        let wg = "fn b_wg() { let _ = (dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(g_win, b_wg);";
        let mx = [
            ("src/win_mod.rs", "#[test] fn t_ext() { crate::lin_fn(); }"),
            ("benches/sub/win_group.rs", wg),
        ];
        missing_both(&ws(p, t, b, &mx)?)
    }

    #[test]
    fn many_atom_impossible_cfg_fails_closed_for_parity_and_benches() -> Result<()> {
        let fs: String = (1..=12).map(|i| format!("feature = \"f{i}\", ")).collect();
        let bad = format!("#[cfg(all({fs}unix, not(unix)))]");
        let (bp, bb) = (
            format!("{bad}\n{P_ALL}"),
            format!("{bad}\n{B_ALL}\n#[cfg(any())] fn b() {{}}"),
        );
        missing_both(&ok_ws(&bp, &bb)?)?;
        let good = format!("#[cfg(all({fs}feature = \"routes\"))]");
        let (gp, gb) = (format!("{good}\n{P_ALL}"), format!("{good}\n{B_ALL}"));
        ok(&ok_ws(&gp, &gb)?)
    }

    #[test]
    fn cfg_attr_path_mods_respect_conditions_and_override_defaults() -> Result<()> {
        let pm =
            "#[test] fn p1() { let _ = (table::ramp::routes(), table::first_quiet::routes()); }";
        let ps = "#[test]\nfn p2() { let _ = table::fft_dft::routes(); }";
        let bs = "fn b() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes()); }\ncriterion_group!(benches, b);";
        let gx = [
            ("src/actual.rs", pm),
            ("src/dummy.rs", ""),
            ("src/inline_dir/sub.rs", ps),
            ("benches/sub/live.rs", bs),
        ];
        let gp = "#[cfg(test)] #[cfg_attr(test, path = \"actual.rs\")] mod dummy;\n#[cfg_attr(test, path = \"inline_dir\")] mod m { #[cfg(test)] mod sub; }";
        let gb = "#[cfg_attr(all(), path = \"sub/live.rs\")] mod bench_dummy;\ncriterion_main!(bench_dummy::benches);";
        ok(&ws(gp, "", gb, &gx)?)?;
        let conditional_helper = "#[cfg(not(feature = \"a\"))] fn f() { let _ = table::ramp::routes(); }\n#[test] fn p() { f(); }";
        let bx = [
            ("src/dummy.rs", P_ALL),
            ("src/empty.rs", ""),
            ("src/empty_mod.rs", ""),
            ("src/dead.rs", P_ALL),
            ("src/fallback.rs", ""),
            ("src/a.rs", conditional_helper),
        ];
        let bp = "#[cfg(test)] #[cfg_attr(test, path = \"empty.rs\")] mod dummy;\n#[cfg_attr(any(), path = \"dead.rs\")] mod empty_mod;\n#[cfg(test)] #[cfg_attr(feature = \"a\", path = \"a.rs\")] mod fallback;";
        let bb = "fn b() {}\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
        missing_all(&rep(&ws(bp, "", bb, &bx)?)?, "parity test");
        Ok(())
    }

    #[test]
    fn function_body_includes_respect_cfgs_and_satisfy_coverage() -> Result<()> {
        let st = "let _ = table::first_quiet::routes();\nfn inner() { let _ = table::fft_dft::routes(); }\ninner();";
        let bb = "let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes(), dsp::routes::fft_dft::routes());";
        let gx = [
            ("src/expr.rs", "table::ramp::routes()"),
            ("src/stmts.rs", st),
            ("benches/sub/b_body.rs", bb),
        ];
        let gt = "#[test]\nfn p() { let _ = include!(\"expr.rs\"); include!(\"stmts.rs\"); }";
        let gb = "fn b() { include!(\"sub/b_body.rs\"); }\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
        ok(&ws("pub fn ok() {}", gt, gb, &gx)?)?;
        let br = "let _ = dsp::routes::ramp::routes();";
        let cyc = "include!(\"cyc.rs\");";
        let bx = [
            ("src/expr.rs", "table::ramp::routes()"),
            ("src/cyc.rs", cyc),
            ("benches/sub/b_body.rs", br),
        ];
        let bt = "#[test]\nfn p() { #[cfg(not(test))] { let _ = include!(\"expr.rs\"); } #[cfg(test)] { include!(\"cyc.rs\"); } }";
        let b2 = "#[cfg(target_os = \"linux\")] fn b() { #[cfg(target_os = \"windows\")] { include!(\"sub/b_body.rs\"); } }\ncriterion_group!(benches, b);\ncriterion_main!(benches);";
        missing_both(&ws("pub fn ok() {}", bt, b2, &bx)?)
    }

    #[test]
    fn target_aliases_and_os_family_implications_are_enforced() -> Result<()> {
        let bt = "#[cfg(all(unix, not(target_family = \"unix\")))] #[test] fn t1() { let _ = table::ramp::routes(); }\n#[cfg(all(target_os = \"linux\", not(unix)))] #[test] fn t2() { let _ = table::first_quiet::routes(); }\n#[cfg(all(not(unix), target_os = \"macos\"))] #[test] fn t3() { let _ = table::fft_dft::routes(); }\n#[cfg(all(windows, not(target_family = \"windows\")))] #[test] fn t4() { let _ = table::ramp::routes(); }\n#[cfg(all(target_os = \"windows\", not(windows)))] #[test] fn t5() { let _ = table::first_quiet::routes(); }\n#[cfg(target_os = \"linux\")] fn lin() { let _ = table::fft_dft::routes(); }\n#[cfg(not(unix))] #[test] fn t6() { lin(); }\n";
        let bb = "#[cfg(all(unix, not(target_family = \"unix\")))] fn b1() { let _ = dsp::routes::ramp::routes(); }\n#[cfg(all(target_os = \"linux\", not(unix)))] fn b2() { let _ = dsp::routes::first_quiet::routes(); }\n#[cfg(all(windows, not(windows)))] fn b3() { let _ = dsp::routes::fft_dft::routes(); }\n#[cfg(target_os = \"windows\")] fn w() { let _ = dsp::routes::ramp::routes(); }\n#[cfg(not(windows))] fn b4() { w(); }\ncriterion_group!(benches, b1, b2, b3, b4);\ncriterion_main!(benches);";
        missing_both(&ok_ws(bt, bb)?)?;
        let ot = "#[cfg(all(target_os = \"linux\", unix))] #[test] fn p1() { let _ = (table::ramp::routes(), table::first_quiet::routes()); }\n#[cfg(all(not(unix), target_os = \"windows\"))] #[test] fn p2() { let _ = table::fft_dft::routes(); }";
        let ob = "#[cfg(all(target_os = \"linux\", unix))] fn b1() { let _ = (dsp::routes::ramp::routes(), dsp::routes::first_quiet::routes()); }\n#[cfg(all(not(unix), target_os = \"windows\"))] fn b2() { let _ = dsp::routes::fft_dft::routes(); }\ncriterion_group!(benches, b1, b2);\ncriterion_main!(benches);";
        ok(&ok_ws(ot, ob)?)
    }

    #[test]
    fn deep_cfg_diamonds_and_cycles_do_not_drop_coverage() -> Result<()> {
        let mk = |call: &str, last: &str, root: &str, attr: &str| {
            let mut s = String::new();
            for i in 0..12 {
                s.push_str(&format!("fn h{i}() {{ a{i}(); b{i}(); }}\n#[cfg(feature = \"d{i}\")] fn a{i}() {{ h{}(); }}\n#[cfg(not(feature = \"d{i}\"))] fn b{i}() {{ h{}(); }}\n", i + 1, i + 1));
            }
            format!(
                "{s}{last} fn h12() {{ let _ = {call}; }}\n{root} {attr} fn entry() {{ h0(); }}"
            )
        };
        let ct = "fn c1() { c2(); let _ = table::first_quiet::routes(); }\nfn c2() { c1(); let _ = table::fft_dft::routes(); }\n#[test] fn pt() { c1(); }";
        let cb = "fn bc1() { bc2(); let _ = dsp::routes::first_quiet::routes(); }\nfn bc2() { bc1(); let _ = dsp::routes::fft_dft::routes(); }\ncriterion_group!(benches, entry, bc1);\ncriterion_main!(benches);";
        let (r, br) = ("table::ramp::routes()", "dsp::routes::ramp::routes()");
        let lt = format!("{}\n{ct}", mk(r, "", "", "#[test]"));
        let lb = format!("{}\n{cb}", mk(br, "", "", ""));
        ok(&ok_ws(&lt, &lb)?)?;
        let c0 = "#[cfg(not(feature = \"d12\"))]";
        let c1 = "#[cfg(feature = \"d12\")]";
        let dt = format!("{}\n{ct}", mk(r, c0, c1, "#[test]"));
        let db = format!("{}\n{cb}", mk(br, c0, c1, ""));
        has(
            &rep(&ok_ws(&dt, &db)?)?,
            "ramp` has no parity test|ramp` has no benchmark row",
        );
        Ok(())
    }

    #[test]
    fn helper_identity_keeps_modules_impls_and_targets_separate() -> Result<()> {
        let calls = "let _ = (table::ramp::routes(), table::first_quiet::routes(), table::fft_dft::routes());";
        for (decls, empty, live) in [
            (
                "mod a { pub fn helper() {} } mod b { pub fn helper() { ROWS } }",
                "a",
                "b",
            ),
            (
                "struct A; struct B; impl A { pub fn helper() {} } impl B { pub fn helper() { Self::leaf(); } fn leaf() { ROWS } }",
                "A",
                "B",
            ),
        ] {
            let decls = decls.replace("ROWS", calls);
            let parity = |owner| format!("{decls} #[test] fn p() {{ {owner}::helper(); }}");
            let bench = |owner| {
                format!(
                    "{} criterion_group!(g, {owner}::helper); criterion_main!(g);",
                    decls.replace("table::", "dsp::routes::")
                )
            };
            missing_both(&ok_ws(&parity(empty), &bench(empty))?)?;
            ok(&ok_ws(&parity(live), &bench(live))?)?;
        }
        let extra = [
            ("tests/a.rs", "fn helper() {} #[test] fn p() { helper(); }"),
            (
                "tests/b.rs",
                "fn helper() { let _ = table::ramp::routes(); }",
            ),
        ];
        missing_both(&ws("pub fn ok() {}", "", "fn main() {}", &extra)?)
    }
}
