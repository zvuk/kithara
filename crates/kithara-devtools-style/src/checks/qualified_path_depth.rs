use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ops::Range,
    path::Path as FsPath,
};

use anyhow::{Context as _, Result};
use kithara_devtools_ratchet::{
    exclude::item_attrs,
    fix::{FixOutcome, SourceRewriter},
    parse::{path_segment_names, starts_uppercase},
    violation::Violation,
    walker::{compile_globs, matches_any},
};
use proc_macro2::{Spacing, TokenStream, TokenTree};
use quote::ToTokens;
use syn::{
    Arm, Expr, Field, ImplItem, Item, ItemMod, ItemUse, Macro, Path, Stmt, TraitItem, UseTree,
    Variant,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::{Check, Context, Fixer, runner};
use crate::config::QualifiedPathDepthConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "qualified_path_depth";
}

pub(crate) struct QualifiedPathDepth;

impl QualifiedPathDepth {
    fn apply_fix(ctx: &Context<'_>, _apply: bool) -> Result<FixOutcome> {
        let cfg = &ctx.config.thresholds.qualified_path_depth;
        let mut outcome = FixOutcome::default();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = relative(ctx.workspace_root, path);
            if !cfg.covers(&rel) {
                continue;
            }
            let Some(src) = ctx.scan.source(path) else {
                continue;
            };
            let rewrite = rewrite(cfg, &src)
                .with_context(|| format!("{ID} fix failed for {rel}", ID = consts::ID))?;
            for reason in rewrite.skipped {
                outcome.skipped.push(format!("{rel}: {reason}"));
            }
            let Some(rewritten) = rewrite.source else {
                continue;
            };
            ctx.scan.write(path, rewritten)?;
            outcome.writes += 1;
            outcome.changes.push(rel);
        }
        Ok(outcome)
    }
}

impl Check<crate::config::StyleConfig> for QualifiedPathDepth {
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
        let cfg = &ctx.config.thresholds.qualified_path_depth;
        runner::run_rs_files(ctx, |_path, rel, file, out| {
            if !cfg.covers(rel) {
                return;
            }
            let mut visitor = PathVisitor::default();
            visitor.visit_file(file);
            for found in visitor.found {
                if found.gated || !is_deep(cfg, found.path) {
                    continue;
                }
                let printed = print_path(found.path);
                let line = found.path.segments[0].ident.span().start().line;
                out.push(Violation::warn(
                    consts::ID,
                    format!("{rel}:{line}::{printed}"),
                    format!(
                        "qualified path `{printed}` is {} segments deep; \
                         `use` the item and name it directly",
                        found.path.segments.len()
                    ),
                ));
            }
        })
    }
}

fn relative(root: &FsPath, path: &FsPath) -> String {
    runner::relative_path(root, path)
}

#[derive(Default)]
struct Rewrite {
    source: Option<String>,
    skipped: Vec<String>,
}

fn rewrite(cfg: &QualifiedPathDepthConfig, src: &str) -> Result<Rewrite> {
    let Ok(file) = syn::parse_file(src) else {
        return Ok(Rewrite::default());
    };
    let plan = plan_file(cfg, &file);
    if plan.cuts.is_empty() {
        return Ok(Rewrite {
            source: None,
            skipped: plan.skipped,
        });
    }
    let mut rw = SourceRewriter::new(src);
    for cut in &plan.cuts {
        rw.replace(cut.clone(), "");
    }
    for (leaf, text) in plan.leaves {
        rw.replace(leaf, text);
    }
    if !plan.fresh.is_empty() {
        let (at, text) = if let Some(end) = last_use_end(&file) {
            (
                end,
                plan.fresh
                    .iter()
                    .map(|import| format!("\nuse {import};"))
                    .collect(),
            )
        } else {
            let start = first_item_start(&file)
                .context("no `use` and no item to hang the new import on")?;
            let mut text: String = plan
                .fresh
                .iter()
                .map(|import| format!("use {import};\n"))
                .collect();
            text.push('\n');
            (start, text)
        };
        rw.replace(at..at, text);
    }
    Ok(Rewrite {
        source: Some(rw.finish()?),
        skipped: plan.skipped,
    })
}

struct Import {
    binds: String,
    full: String,
}

#[derive(Default)]
struct FilePlan {
    fresh: BTreeSet<String>,
    cuts: Vec<Range<usize>>,
    leaves: Vec<(Range<usize>, String)>,
    skipped: Vec<String>,
}

/// Plans file-wide import shortenings; conflicting names cancel each other.
fn plan_file(cfg: &QualifiedPathDepthConfig, file: &syn::File) -> FilePlan {
    let mut plan = FilePlan::default();
    let scope = Scope::of_items(&file.items, "self");
    let mut visitor = PathVisitor::default();
    visitor.visit_file(file);
    if scope.glob.foreign || scope.glob.inherited {
        plan.skipped
            .push("a glob import leaves the file's names unknowable".to_owned());
        return plan;
    }
    if visitor.local_use {
        plan.skipped
            .push("a `use` inside a body renames what a path means".to_owned());
        return plan;
    }

    let mut proposed: Vec<Import> = Vec::new();
    for found in &visitor.found {
        if found.gated || !is_deep(cfg, found.path) {
            continue;
        }
        match propose(&scope, found.path) {
            Ok(import) => proposed.push(import),
            Err(reason) => plan
                .skipped
                .push(format!("{}: {reason}", print_path(found.path))),
        }
    }
    let mut imports = settle(proposed, &mut plan.skipped);
    for _ in 0..imports.len().min(4) {
        let pass = walk(&imports, &file.items, &scope);
        if pass.suspect.is_empty() {
            return finished(plan, pass, &imports, &scope);
        }
        for binds in &pass.suspect {
            plan.skipped.push(format!(
                "`{binds}` is spelled another way where this import would reach"
            ));
        }
        imports.retain(|_, import| !pass.suspect.contains(&import.binds));
        if imports.is_empty() {
            return plan;
        }
    }
    plan
}

fn walk<'a>(imports: &'a BTreeMap<String, Import>, items: &[Item], scope: &Scope) -> Pass<'a> {
    let mut pass = Pass {
        imports,
        by_name: imports
            .values()
            .map(|import| (import.binds.as_str(), import.full.as_str()))
            .collect(),
        cuts: Vec::new(),
        leaves: Vec::new(),
        carried: HashSet::new(),
        suspect: HashSet::new(),
    };
    let mut stack = vec![Level::new(scope.clone(), false)];
    pass.items(items, &mut stack, true);
    if let Some(top) = stack.pop() {
        pass.settle_level(&top, true);
    }
    pass
}

fn finished(
    mut plan: FilePlan,
    pass: Pass<'_>,
    imports: &BTreeMap<String, Import>,
    scope: &Scope,
) -> FilePlan {
    let mut cuts = pass.cuts;
    cuts.sort_by_key(|cut| cut.start);
    cuts.dedup_by(|later, earlier| earlier.end > later.start);
    plan.cuts = cuts;
    plan.leaves = pass.leaves;
    for (full, import) in imports {
        let spelled = scope
            .bindings
            .get(&import.binds)
            .is_some_and(|binding| &binding.full == full);
        if !pass.carried.contains(full) && !spelled {
            plan.fresh.insert(full.clone());
        }
    }
    plan
}

fn settle(proposed: Vec<Import>, skipped: &mut Vec<String>) -> BTreeMap<String, Import> {
    let mut bound: HashMap<&str, &str> = HashMap::new();
    let mut conflicted: HashSet<String> = HashSet::new();
    for import in &proposed {
        match bound.get(import.binds.as_str()) {
            Some(full) if *full != import.full => {
                conflicted.insert(import.binds.clone());
            }
            Some(_) => {}
            None => {
                bound.insert(&import.binds, &import.full);
            }
        }
    }
    let mut kept: BTreeMap<String, Import> = BTreeMap::new();
    for import in proposed {
        if conflicted.contains(&import.binds) {
            skipped.push(format!(
                "`{}` would name two different items in one file",
                import.binds
            ));
            continue;
        }
        kept.entry(import.full.clone()).or_insert(import);
    }
    kept
}

fn propose(scope: &Scope, path: &Path) -> Result<Import, String> {
    let names = path_segment_names(path);
    let head = &names[0];
    let full_head = scope
        .resolve_head(head)
        .ok_or_else(|| format!("`{head}` is bound by no `use`, module, or crate root here"))?;

    let keep = keep_from(&names);
    if keep == 0 {
        return Err("nothing would be left to name the item by".to_owned());
    }
    if carries_arguments(path, keep) {
        return Err("a qualifying segment carries generic arguments".to_owned());
    }
    let binds = names[keep].clone();
    if scope.declared.contains(&binds) {
        return Err(format!("`{binds}` is already declared in this file"));
    }
    let full = join(&full_head, &names[1..=keep].join("::"));
    if let Some(binding) = scope.bindings.get(&binds)
        && binding.full != full
    {
        return Err(format!("`{binds}` already names `{}` here", binding.full));
    }
    if let Some((name, _)) = scope
        .bindings
        .iter()
        .find(|(name, binding)| binding.full == full && *name != &binds)
    {
        return Err(format!("this file already reads that item as `{name}`"));
    }
    Ok(Import { binds, full })
}

/// First segment kept: types stop at item; functions keep one module segment.
fn keep_from(names: &[String]) -> usize {
    names
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, name)| starts_uppercase(name))
        .map_or(names.len() - 2, |(idx, _)| idx)
}

struct Level {
    orphans: BTreeMap<String, BTreeSet<String>>,
    live: HashSet<String>,
    scope: Scope,
    inherits: bool,
}

impl Level {
    fn new(scope: Scope, inherits: bool) -> Self {
        Self {
            scope,
            inherits,
            live: HashSet::new(),
            orphans: BTreeMap::new(),
        }
    }
}

struct Pass<'a> {
    imports: &'a BTreeMap<String, Import>,
    by_name: HashMap<&'a str, &'a str>,
    carried: HashSet<String>,
    /// Names an import cannot safely bind due to alternate spelling.
    suspect: HashSet<String>,
    cuts: Vec<Range<usize>>,
    leaves: Vec<(Range<usize>, String)>,
}

impl Pass<'_> {
    fn consider(
        &mut self,
        names: &[String],
        starts: &[usize],
        path: Option<&Path>,
        stack: &mut [Level],
        cutting: bool,
    ) {
        let Some((level, full_head)) = resolve(stack, &names[0]) else {
            return;
        };
        if cutting && let Some((cut, import)) = self.cut(names, starts, path, stack, &full_head) {
            self.cuts.push(cut);
            if let Some(suffix) = import.strip_prefix(&format!("{full_head}::")) {
                stack[level]
                    .orphans
                    .entry(names[0].clone())
                    .or_default()
                    .insert(suffix.to_owned());
            }
            return;
        }
        if names.len() >= 2 {
            stack[level].live.insert(names[0].clone());
            self.suspect(names, &full_head);
        }
    }

    fn cut(
        &self,
        names: &[String],
        starts: &[usize],
        path: Option<&Path>,
        stack: &[Level],
        full_head: &str,
    ) -> Option<(Range<usize>, String)> {
        let head_len = full_head.split("::").count();
        let mut full: Vec<&str> = full_head.split("::").collect();
        full.extend(names[1..].iter().map(String::as_str));

        for keep in (1..names.len()).rev() {
            let spelled = full[..head_len + keep].join("::");
            let Some(import) = self.imports.get(&spelled) else {
                continue;
            };
            if shadows(stack, &import.binds, &import.full) {
                return None;
            }
            if path.is_some_and(|path| carries_arguments(path, keep)) {
                return None;
            }
            if starts[0] >= starts[keep] {
                return None;
            }
            return Some((starts[0]..starts[keep], spelled));
        }
        None
    }

    fn items(&mut self, items: &[Item], stack: &mut Vec<Level>, cutting: bool) {
        let mut visitor = PathVisitor::default();
        for item in items {
            visitor.visit_item(item);
        }
        let here = stack.len() - 1;
        stack[here].live.extend(visitor.attr_names);
        for found in &visitor.found {
            let names = path_segment_names(found.path);
            let starts = path_starts(found.path);
            self.consider(&names, &starts, Some(found.path), stack, cutting);
        }
        for mac in &visitor.macros {
            let mut chains = Vec::new();
            token_paths(mac.tokens.clone(), &mut chains);
            for chain in chains {
                self.consider(&chain.names, &chain.starts, None, stack, cutting);
            }
        }
        for module in visitor.modules {
            self.module(module, stack);
        }
    }

    fn module(&mut self, item: &ItemMod, stack: &mut Vec<Level>) {
        let Some((_, items)) = &item.content else {
            return;
        };
        let here = stack.len() - 1;
        let prefix = join(&stack[here].scope.prefix, &item.ident.to_string());
        let scope = Scope::of_items(items, &prefix);
        let inherits = scope.glob.inherited;
        let mut names = PathVisitor::default();
        for item in items {
            names.visit_item(item);
        }
        stack[here].live.extend(names.inherited_use);
        if !inherits {
            return;
        }
        let cutting = !scope.glob.foreign;
        stack.push(Level::new(scope, true));
        self.items(items, stack, cutting);
        let level = stack
            .pop()
            .unwrap_or_else(|| unreachable!("the level just pushed"));
        self.settle_level(&level, false);
    }

    fn settle_level(&mut self, level: &Level, top: bool) {
        for (head, suffixes) in &level.orphans {
            if level.live.contains(head) {
                continue;
            }
            let Some(binding) = level.scope.bindings.get(head) else {
                continue;
            };
            let text = match &binding.leaf {
                Leaf::Name(range) => {
                    self.leaves
                        .push((range.clone(), render_name(head, suffixes)));
                    true
                }
                Leaf::Own(range) => {
                    self.leaves.push((range.clone(), render_own(suffixes)));
                    true
                }
                Leaf::None => false,
            };
            if text && top {
                for suffix in suffixes {
                    self.carried.insert(join(&binding.full, suffix));
                }
            }
        }
    }

    /// Drops imports that share a tail name with an unshortened path.
    fn suspect(&mut self, names: &[String], full_head: &str) {
        let head_len = full_head.split("::").count();
        let mut full: Vec<&str> = full_head.split("::").collect();
        full.extend(names[1..].iter().map(String::as_str));
        for (idx, name) in names.iter().enumerate().skip(1) {
            let Some(import) = self.by_name.get(name.as_str()) else {
                continue;
            };
            let at = head_len + idx - 1;
            let mine = &full[at - 1..=at];
            let theirs: Vec<&str> = import.rsplit("::").take(2).collect();
            if theirs.len() == 2 && mine[0] == theirs[1] && mine[1] == theirs[0] {
                self.suspect.insert(name.clone());
            }
        }
    }
}

/// Local `use`/module bindings beat bare crate roots at any depth.
fn resolve(stack: &[Level], head: &str) -> Option<(usize, String)> {
    let mut root = None;
    for idx in (0..stack.len()).rev() {
        let level = &stack[idx];
        if let Some(binding) = level.scope.bindings.get(head) {
            return Some((idx, binding.full.clone()));
        }
        if level.scope.modules.contains(head) {
            return Some((idx, join(&level.scope.prefix, head)));
        }
        if root.is_none() && level.scope.roots.contains(head) {
            root = Some((idx, head.to_owned()));
        }
        if !level.inherits {
            break;
        }
    }
    root.or_else(|| is_crate_name(head).then(|| (0, head.to_owned())))
}

/// True if an unbound head is an edition-2018 crate name.
fn is_crate_name(head: &str) -> bool {
    let mut chars = head.strip_prefix("r#").unwrap_or(head).chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
}

fn shadows(stack: &[Level], binds: &str, full: &str) -> bool {
    for level in stack.iter().rev() {
        if level.scope.declared.contains(binds) {
            return true;
        }
        if let Some(binding) = level.scope.bindings.get(binds) {
            return binding.full != full;
        }
        if !level.inherits {
            return false;
        }
    }
    false
}

fn render_name(head: &str, suffixes: &BTreeSet<String>) -> String {
    format!("{head}::{}", render_own(suffixes))
}

fn render_own(suffixes: &BTreeSet<String>) -> String {
    let mut names = suffixes.iter();
    match (names.next(), names.len()) {
        (Some(only), 0) => only.clone(),
        _ => format!(
            "{{{}}}",
            suffixes.iter().cloned().collect::<Vec<_>>().join(", ")
        ),
    }
}

#[derive(Clone)]
struct Scope {
    glob: Glob,
    bindings: HashMap<String, Binding>,
    declared: HashSet<String>,
    modules: HashSet<String>,
    roots: HashSet<String>,
    prefix: String,
}

/// Glob from `self`/`super` inherits enclosing names; others are opaque.
#[derive(Default, Clone, Copy)]
struct Glob {
    foreign: bool,
    inherited: bool,
}

#[derive(Clone)]
struct Binding {
    leaf: Leaf,
    full: String,
}

#[derive(Clone)]
enum Leaf {
    Name(Range<usize>),
    Own(Range<usize>),
    None,
}

impl Scope {
    fn absorb_own(&mut self, prefix: &str, range: Range<usize>, rewritable: bool) {
        let Some(name) = prefix.rsplit("::").next() else {
            return;
        };
        if name.is_empty() {
            return;
        }
        let leaf = if rewritable {
            Leaf::Own(range)
        } else {
            Leaf::None
        };
        self.bindings.insert(
            name.to_owned(),
            Binding {
                leaf,
                full: prefix.to_owned(),
            },
        );
    }

    fn absorb_use(&mut self, prefix: &str, tree: &UseTree, rewritable: bool) {
        match tree {
            UseTree::Path(value) => {
                let name = value.ident.to_string();
                if prefix.is_empty() {
                    self.roots.insert(name.clone());
                }
                let next = join(prefix, &name);
                self.absorb_use(&next, &value.tree, rewritable);
            }
            UseTree::Name(value) => {
                let name = value.ident.to_string();
                let range = value.ident.span().byte_range();
                if name == "self" {
                    self.absorb_own(prefix, range, rewritable);
                    return;
                }
                if prefix.is_empty() {
                    self.roots.insert(name.clone());
                }
                let leaf = if rewritable {
                    Leaf::Name(range)
                } else {
                    Leaf::None
                };
                self.bindings.insert(
                    name.clone(),
                    Binding {
                        leaf,
                        full: join(prefix, &name),
                    },
                );
            }
            UseTree::Rename(value) => {
                let name = value.ident.to_string();
                if prefix.is_empty() {
                    self.roots.insert(name.clone());
                }
                let full = if name == "self" {
                    prefix.to_owned()
                } else {
                    join(prefix, &name)
                };
                self.bindings.insert(
                    value.rename.to_string(),
                    Binding {
                        full,
                        leaf: Leaf::None,
                    },
                );
            }
            UseTree::Glob(_) => {
                let root = prefix.split("::").next().unwrap_or_default();
                if matches!(root, "self" | "super") {
                    self.glob.inherited = true;
                } else {
                    self.glob.foreign = true;
                }
            }
            UseTree::Group(value) => {
                for item in &value.items {
                    self.absorb_use(prefix, item, rewritable);
                }
            }
        }
    }

    fn of_items(items: &[Item], prefix: &str) -> Self {
        let mut scope = Self {
            bindings: HashMap::new(),
            roots: HashSet::new(),
            modules: HashSet::new(),
            declared: HashSet::new(),
            prefix: prefix.to_owned(),
            glob: Glob::default(),
        };
        for item in items {
            match item {
                Item::Use(value) => {
                    let rewritable = value.attrs.is_empty()
                        && matches!(value.vis, syn::Visibility::Inherited)
                        && value.leading_colon.is_none();
                    scope.absorb_use("", &value.tree, rewritable);
                }
                Item::Mod(value) => {
                    scope.modules.insert(value.ident.to_string());
                    scope.declared.insert(value.ident.to_string());
                }
                other => {
                    if let Some(name) = declared_name(other) {
                        scope.declared.insert(name);
                    }
                }
            }
        }
        scope
    }

    fn resolve_head(&self, head: &str) -> Option<String> {
        if let Some(binding) = self.bindings.get(head) {
            return Some(binding.full.clone());
        }
        if self.modules.contains(head) {
            return Some(join(&self.prefix, head));
        }
        if self.roots.contains(head) || is_crate_name(head) {
            return Some(head.to_owned());
        }
        None
    }
}

fn declared_name(item: &Item) -> Option<String> {
    match item {
        Item::Const(value) => Some(value.ident.to_string()),
        Item::Enum(value) => Some(value.ident.to_string()),
        Item::Fn(value) => Some(value.sig.ident.to_string()),
        Item::Static(value) => Some(value.ident.to_string()),
        Item::Struct(value) => Some(value.ident.to_string()),
        Item::Trait(value) => Some(value.ident.to_string()),
        Item::TraitAlias(value) => Some(value.ident.to_string()),
        Item::Type(value) => Some(value.ident.to_string()),
        Item::Union(value) => Some(value.ident.to_string()),
        _ => None,
    }
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}::{name}")
    }
}

/// Qualified path chain inside a macro body.
struct TokenPath {
    names: Vec<String>,
    starts: Vec<usize>,
}

fn token_paths(tokens: TokenStream, out: &mut Vec<TokenPath>) {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let mut idx = 0;
    let mut after_dot = false;
    while idx < trees.len() {
        match &trees[idx] {
            TokenTree::Group(group) => {
                token_paths(group.stream(), out);
                after_dot = false;
                idx += 1;
            }
            TokenTree::Punct(punct) => {
                after_dot = matches!(punct.as_char(), '.' | '$');
                idx += 1;
            }
            TokenTree::Ident(ident) if !after_dot => {
                let mut chain = TokenPath {
                    names: vec![ident.to_string()],
                    starts: vec![ident.span().byte_range().start],
                };
                idx = extend_chain(&trees, idx + 1, &mut chain);
                if chain.names.len() >= 2 && !breaks_chain(trees.get(idx)) {
                    out.push(chain);
                }
            }
            TokenTree::Ident(_) | TokenTree::Literal(_) => {
                after_dot = false;
                idx += 1;
            }
        }
    }
}

fn extend_chain(trees: &[TokenTree], mut idx: usize, chain: &mut TokenPath) -> usize {
    while idx + 2 < trees.len() {
        let joined = matches!(&trees[idx], TokenTree::Punct(p)
            if p.as_char() == ':' && p.spacing() == Spacing::Joint);
        let colon = matches!(&trees[idx + 1], TokenTree::Punct(p) if p.as_char() == ':');
        let TokenTree::Ident(next) = &trees[idx + 2] else {
            break;
        };
        if !joined || !colon {
            break;
        }
        chain.names.push(next.to_string());
        chain.starts.push(next.span().byte_range().start);
        idx += 3;
    }
    idx
}

fn breaks_chain(next: Option<&TokenTree>) -> bool {
    matches!(next, Some(TokenTree::Punct(p)) if matches!(p.as_char(), '!' | ':'))
}

fn carries_arguments(path: &Path, keep: usize) -> bool {
    path.segments
        .iter()
        .take(keep)
        .any(|segment| !segment.arguments.is_none())
}

fn path_starts(path: &Path) -> Vec<usize> {
    path.segments
        .iter()
        .map(|segment| segment.ident.span().byte_range().start)
        .collect()
}

fn print_path(path: &Path) -> String {
    path_segment_names(path).join("::")
}

fn last_use_end(file: &syn::File) -> Option<usize> {
    file.items
        .iter()
        .filter_map(|item| match item {
            Item::Use(value) => Some(value.span().byte_range().end),
            _ => None,
        })
        .max()
}

/// Byte offset before the first item's doc comment and attributes.
fn first_item_start(file: &syn::File) -> Option<usize> {
    file.items
        .first()
        .map(|item| item.span().byte_range().start)
}

struct Found<'ast> {
    path: &'ast Path,
    gated: bool,
}

#[derive(Default)]
struct PathVisitor<'ast> {
    attr_names: HashSet<String>,
    inherited_use: HashSet<String>,
    found: Vec<Found<'ast>>,
    macros: Vec<&'ast Macro>,
    modules: Vec<&'ast ItemMod>,
    local_use: bool,
    /// Enclosing `#[cfg]` depth; gated paths do not add top-level imports.
    gated: usize,
}

impl PathVisitor<'_> {
    fn absorb_inherited(&mut self, prefix: &str, tree: &UseTree) {
        match tree {
            UseTree::Path(value) => {
                let name = value.ident.to_string();
                if matches!(prefix, "self" | "super") {
                    self.inherited_use.insert(name.clone());
                }
                let next = if prefix.is_empty() {
                    name
                } else {
                    prefix.to_owned()
                };
                self.absorb_inherited(&next, &value.tree);
            }
            UseTree::Name(value) => {
                if matches!(prefix, "self" | "super") {
                    self.inherited_use.insert(value.ident.to_string());
                }
            }
            UseTree::Rename(value) => {
                if matches!(prefix, "self" | "super") {
                    self.inherited_use.insert(value.ident.to_string());
                }
            }
            UseTree::Glob(_) => {}
            UseTree::Group(value) => {
                for item in &value.items {
                    self.absorb_inherited(prefix, item);
                }
            }
        }
    }

    fn gate(&mut self, gated: bool, walk: impl FnOnce(&mut Self)) {
        self.gated += usize::from(gated);
        walk(self);
        self.gated -= usize::from(gated);
    }

    fn under_cfg(&mut self, attrs: &[syn::Attribute], walk: impl FnOnce(&mut Self)) {
        self.gate(gated_by(attrs), walk);
    }
}

impl<'ast> Visit<'ast> for PathVisitor<'ast> {
    fn visit_arm(&mut self, arm: &'ast Arm) {
        self.under_cfg(&arm.attrs, |this| visit::visit_arm(this, arm));
    }

    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        if attr.path().is_ident("doc") {
            return;
        }
        absorb_idents(attr.to_token_stream(), &mut self.attr_names);
    }

    fn visit_field(&mut self, field: &'ast Field) {
        self.under_cfg(&field.attrs, |this| visit::visit_field(this, field));
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        let attrs = impl_item_attrs(item);
        self.under_cfg(attrs, |this| visit::visit_impl_item(this, item));
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = item_attrs(item);
        self.under_cfg(attrs, |this| visit::visit_item(this, item));
    }

    /// Skip `macro_rules!` bodies because call sites lack this file's imports.
    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if item.ident.is_none() {
            visit::visit_item_macro(self, item);
        }
    }

    fn visit_item_mod(&mut self, item: &'ast ItemMod) {
        if item.content.is_some() {
            self.modules.push(item);
            return;
        }
        visit::visit_item_mod(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        self.absorb_inherited("", &item.tree);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        self.macros.push(mac);
        visit::visit_macro(self, mac);
    }

    fn visit_path(&mut self, path: &'ast Path) {
        if path.leading_colon.is_none() {
            self.found.push(Found {
                path,
                gated: self.gated > 0,
            });
        }
        visit::visit_path(self, path);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        let gated = match stmt {
            Stmt::Item(Item::Use(_)) => {
                self.local_use = true;
                false
            }
            Stmt::Item(_) => false,
            Stmt::Local(value) => gated_by(&value.attrs),
            Stmt::Macro(value) => gated_by(&value.attrs),
            Stmt::Expr(value, _) => gated_expr(value),
        };
        self.gate(gated, |this| visit::visit_stmt(this, stmt));
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        let attrs = trait_item_attrs(item);
        self.under_cfg(attrs, |this| visit::visit_trait_item(this, item));
    }

    fn visit_variant(&mut self, variant: &'ast Variant) {
        self.under_cfg(&variant.attrs, |this| visit::visit_variant(this, variant));
    }
}

fn gated_by(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|attr| attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr"))
}

/// Checks leading `#[cfg]` attributes on statement expression tokens.
fn gated_expr(expr: &Expr) -> bool {
    let mut tokens = expr.to_token_stream().into_iter().peekable();
    while matches!(tokens.peek(), Some(TokenTree::Punct(punct)) if punct.as_char() == '#') {
        tokens.next();
        let Some(TokenTree::Group(group)) = tokens.next() else {
            return false;
        };
        if matches!(
            group.stream().into_iter().next(),
            Some(TokenTree::Ident(name)) if name == "cfg" || name == "cfg_attr"
        ) {
            return true;
        }
    }
    false
}

fn absorb_idents(tokens: TokenStream, names: &mut HashSet<String>) {
    for tree in tokens {
        match tree {
            TokenTree::Ident(ident) => {
                names.insert(ident.to_string());
            }
            TokenTree::Group(group) => absorb_idents(group.stream(), names),
            TokenTree::Literal(literal) => {
                for word in literal
                    .to_string()
                    .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                {
                    if !word.is_empty() {
                        names.insert(word.to_owned());
                    }
                }
            }
            TokenTree::Punct(_) => {}
        }
    }
}

fn impl_item_attrs(item: &ImplItem) -> &[syn::Attribute] {
    match item {
        ImplItem::Const(value) => &value.attrs,
        ImplItem::Fn(value) => &value.attrs,
        ImplItem::Type(value) => &value.attrs,
        ImplItem::Macro(value) => &value.attrs,
        _ => &[],
    }
}

fn trait_item_attrs(item: &TraitItem) -> &[syn::Attribute] {
    match item {
        TraitItem::Const(value) => &value.attrs,
        TraitItem::Fn(value) => &value.attrs,
        TraitItem::Type(value) => &value.attrs,
        TraitItem::Macro(value) => &value.attrs,
        _ => &[],
    }
}

fn is_deep(cfg: &QualifiedPathDepthConfig, path: &Path) -> bool {
    if path.leading_colon.is_some() || path.segments.len() <= cfg.max_segments {
        return false;
    }
    let head = path.segments[0].ident.to_string();
    !cfg.exempt_roots.contains(&head) && !starts_uppercase(&head)
}

impl QualifiedPathDepthConfig {
    fn covers(&self, rel: &str) -> bool {
        let included = compile_globs(&self.include_paths);
        let excluded = compile_globs(&self.exclude_paths);
        let rel = FsPath::new(rel);
        matches_any(&included, rel) && !matches_any(&excluded, rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(src: &str) -> (String, Vec<String>) {
        let cfg = QualifiedPathDepthConfig::default();
        let rewrite = rewrite(&cfg, src).expect("the fix rewrites or refuses, never fails");
        (
            rewrite.source.unwrap_or_else(|| src.to_owned()),
            rewrite.skipped,
        )
    }

    fn deep(src: &str) -> Vec<String> {
        let cfg = QualifiedPathDepthConfig::default();
        let file = syn::parse_file(src).expect("parse");
        let mut visitor = PathVisitor::default();
        visitor.visit_file(&file);
        visitor
            .found
            .iter()
            .filter(|found| !found.gated && is_deep(&cfg, found.path))
            .map(|found| print_path(found.path))
            .collect()
    }

    fn rewrite_clean(src: &str) -> String {
        let (out, skipped) = fix(src);
        assert!(skipped.is_empty(), "skipped: {skipped:?}");
        out
    }

    fn assert_unchanged_skipping(src: &str, reason: &str) {
        let (out, skipped) = fix(src);
        assert_eq!(out, src);
        assert!(skipped.iter().any(|s| s.contains(reason)), "{skipped:?}");
    }

    #[test]
    fn a_path_through_a_bound_module_becomes_the_item_it_names() {
        let src = "use iced::mouse;\nfn f() -> u8 {\n    mouse::Event::ButtonPressed\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("use iced::mouse::Event;"), "{out}");
        assert!(out.contains("Event::ButtonPressed"), "{out}");
        assert!(!out.contains("mouse::Event::ButtonPressed"), "{out}");
    }

    #[test]
    fn the_use_a_shortened_path_stops_travelling_through_carries_the_import() {
        let src = "use iced::mouse;\nfn f() -> u8 {\n    mouse::Event::ButtonPressed\n}\n";

        let (out, _) = fix(src);

        assert_eq!(
            out.matches("use ").count(),
            1,
            "the orphaned `use` becomes the import rather than joining it: {out}"
        );
        assert!(!out.contains("use iced::mouse;"), "{out}");
    }

    #[test]
    fn a_use_still_read_elsewhere_keeps_its_name_and_gains_a_neighbour() {
        let src = "use iced::mouse;\nfn f(_: mouse::Cursor) -> u8 {\n    mouse::Event::ButtonPressed\n}\n";

        let (out, _) = fix(src);

        assert!(out.contains("use iced::mouse;"), "{out}");
        assert!(out.contains("use iced::mouse::Event;"), "{out}");
        assert!(out.contains("_: mouse::Cursor"), "{out}");
    }

    #[test]
    fn one_use_carries_every_import_it_was_the_road_to() {
        let src = "use iced::mouse;\nfn f() -> u8 {\n    mouse::Event::ButtonPressed;\n    mouse::click::Kind::Single\n}\n";

        let out = rewrite_clean(src);
        assert!(
            out.contains("use iced::mouse::{Event, click::Kind};"),
            "{out}"
        );
    }

    #[test]
    fn a_shallow_path_to_an_imported_item_reads_short_too() {
        let src =
            "use iced::widget::canvas;\nfn f() -> canvas::Cache {\n    canvas::Cache::new()\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("use iced::widget::canvas::Cache;"), "{out}");
        assert!(
            !out.contains("-> canvas::Cache"),
            "an import that leaves `canvas::Cache` standing is an unnecessary qualification: {out}"
        );
        assert!(out.contains("-> Cache"), "{out}");
    }

    #[test]
    fn a_path_through_a_crate_the_file_already_names_resolves_to_that_crate() {
        let src = "use iced::widget::Text;\nfn f() -> Text {\n    iced::mouse::Cursor::new()\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("use iced::mouse::Cursor;"), "{out}");
        assert!(out.contains("Cursor::new()"), "{out}");
    }

    #[test]
    fn a_path_through_a_module_the_file_declares_reads_through_self() {
        let src = "use crate::X;\nmod solve;\nfn f() -> X {\n    solve::Length::Fill\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("use self::solve::Length;"), "{out}");
        assert!(out.contains("Length::Fill"), "{out}");
    }

    #[test]
    fn an_all_lowercase_path_keeps_the_module_that_says_where_it_comes_from() {
        let src = "use iced::mouse;\nfn f() {\n    mouse::cursor::position();\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("use iced::mouse::cursor;"), "{out}");
        assert!(out.contains("cursor::position()"), "{out}");
    }

    #[test]
    fn a_name_the_file_already_spells_for_something_else_keeps_its_path() {
        let src = "use iced::mouse;\nuse other::Event;\nfn f() -> Event {\n    mouse::Event::ButtonPressed\n}\n";

        assert_unchanged_skipping(src, "already names");
    }

    #[test]
    fn two_paths_that_would_bind_one_name_to_two_items_both_stay() {
        let src = "use a::one;\nuse a::two;\nfn f() {\n    one::Event::X;\n    two::Event::Y;\n}\n";

        assert_unchanged_skipping(src, "two different items");
    }

    #[test]
    fn a_head_no_line_of_the_file_names_is_the_crate_it_names() {
        let src = "use std::fmt;\nfn f() {\n    unknown::Thing::make();\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("use unknown::Thing;"), "{out}");
        assert!(out.contains("Thing::make()"), "{out}");
        assert!(!out.contains("unknown::Thing::make"), "{out}");
    }

    #[test]
    fn a_file_with_no_use_takes_its_first_one_above_the_item() {
        let src = "/// Doc.\nfn f() {\n    unknown::Thing::make();\n}\n";

        let out = rewrite_clean(src);
        assert_eq!(
            out, "use unknown::Thing;\n\n/// Doc.\nfn f() {\n    Thing::make();\n}\n",
            "{out}"
        );
    }

    #[test]
    fn a_head_that_no_crate_could_be_called_keeps_its_path() {
        let src = "use std::fmt;\nfn f() {\n    _hidden::Thing::make();\n}\n";

        assert_unchanged_skipping(src, "bound by no `use`");
    }

    #[test]
    fn a_glob_import_stops_the_file_from_being_resolved() {
        let src = "use iced::mouse;\nuse prelude::*;\nfn f() {\n    mouse::Event::X;\n}\n";

        assert_unchanged_skipping(src, "glob");
    }

    #[test]
    fn a_use_inside_a_body_leaves_the_file_alone() {
        let src = "use iced::mouse;\nfn f() {\n    use other::mouse;\n    mouse::Event::X;\n}\n";

        assert_unchanged_skipping(src, "inside a body");
    }

    #[test]
    fn an_exported_use_is_not_rewritten_into_an_import() {
        let src = "pub use iced::mouse;\nfn f() {\n    mouse::Event::X;\n}\n";

        let (out, _) = fix(src);

        assert!(out.contains("pub use iced::mouse;"), "{out}");
        assert!(out.contains("use iced::mouse::Event;"), "{out}");
    }

    #[test]
    fn a_name_an_inline_module_still_reads_keeps_its_use() {
        let src = "use iced::mouse;\nfn f() {\n    mouse::Event::X;\n}\n#[cfg(test)]\nmod tests {\n    use super::mouse;\n    fn g() -> mouse::Cursor { todo!() }\n}\n";

        let (out, _) = fix(src);

        assert!(
            out.contains("use iced::mouse;"),
            "the module below still travels through it: {out}"
        );
        assert!(out.contains("use iced::mouse::Event;"), "{out}");
    }

    #[test]
    fn a_name_only_a_macro_reads_keeps_its_use() {
        let src = "use iced::mouse;\nfn f() {\n    mouse::Event::X;\n    println!(\"{:?}\", mouse::DEFAULT);\n}\n";

        let (out, _) = fix(src);

        assert!(out.contains("use iced::mouse;"), "{out}");
        assert!(out.contains("use iced::mouse::Event;"), "{out}");
    }

    #[test]
    fn a_declaration_the_file_owns_is_not_shadowed() {
        let src = "use iced::mouse;\nstruct Event;\nfn f() -> Event {\n    mouse::Event::X;\n    Event\n}\n";

        assert_unchanged_skipping(src, "already declared");
    }

    #[test]
    fn the_roots_a_path_carries_its_own_meaning_from_are_left_alone() {
        let src = "fn f() {\n    self::a::B;\n    super::a::B;\n    crate::a::B;\n    std::sync::Arc::new(1);\n    tokio::sync::mpsc::channel(1);\n}\n";

        assert!(deep(src).is_empty(), "{:?}", deep(src));
    }

    #[test]
    fn a_path_only_some_configurations_compile_keeps_its_qualification() {
        let src = "use iced::mouse;\n#[cfg(feature = \"x\")]\nfn f() {\n    mouse::Event::X;\n}\n";

        assert!(deep(src).is_empty(), "{:?}", deep(src));
    }

    #[test]
    fn a_two_segment_path_is_already_short() {
        assert!(deep("fn f() { mouse::Event; }").is_empty());
    }

    #[test]
    fn an_attribute_is_not_a_path_the_reader_follows() {
        assert!(deep("#[serde(with = \"a::b::c\")]\nstruct X;").is_empty());
    }

    #[test]
    fn an_inline_module_carries_its_own_imports() {
        let src = "use iced::mouse;\nmod inner {\n    pub fn f() { other::Event::X; }\n}\n";

        assert!(deep(src).is_empty(), "{:?}", deep(src));
    }

    #[test]
    fn shortening_a_path_leaves_nothing_left_to_shorten() {
        let src = "use iced::mouse;\nfn f() {\n    mouse::Event::ButtonPressed;\n}\n";

        let (once, _) = fix(src);
        let (twice, _) = fix(&once);

        assert_eq!(once, twice, "the fix reaches a fixed point");
    }

    #[test]
    fn a_gated_match_arm_does_not_earn_an_import() {
        let src = "use kithara_decode::Backend as B;\nfn f(b: B) -> u8 {\n    match b {\n        #[cfg(feature = \"apple\")]\n        kithara_decode::Backend::Apple => 1,\n        _ => 0,\n    }\n}\n";

        let (out, _) = fix(src);

        assert_eq!(out, src, "an import the other builds call unused: {out}");
    }

    #[test]
    fn a_gated_block_in_a_body_does_not_earn_an_import() {
        let src = "fn f() {\n    #[cfg(feature = \"render\")]\n    {\n        naga::valid::Validator::new();\n    }\n}\n";

        let (out, _) = fix(src);

        assert_eq!(out, src, "an import the other builds call unused: {out}");
    }

    #[test]
    fn a_gated_call_in_a_body_does_not_earn_an_import() {
        let src = "fn f() {\n    #[cfg(unix)]\n    naga::valid::Validator::new();\n}\n";

        let (out, _) = fix(src);

        assert_eq!(out, src, "an import the other builds call unused: {out}");
    }

    #[test]
    fn an_ungated_call_in_a_body_earns_the_import_a_gated_one_refuses() {
        let src = "fn f() {\n    naga::valid::Validator::new();\n}\n";

        let (out, _) = fix(src);

        assert!(out.contains("use naga::valid::Validator;"), "{out}");
    }

    #[test]
    fn an_item_the_file_already_renames_keeps_its_path() {
        let src = "use kithara_decode::Backend as B;\nfn f() -> B {\n    kithara_decode::Backend::Apple\n}\n";

        let (out, skipped) = fix(src);

        assert_eq!(out, src);
        assert!(
            skipped
                .iter()
                .any(|s| s.contains("already reads that item")),
            "{skipped:?}"
        );
    }

    #[test]
    fn a_module_that_spells_the_same_item_another_way_cancels_the_import() {
        let src = "use iced::advanced::mouse;\nfn f() -> u8 {\n    mouse::Interaction::None\n}\n#[cfg(test)]\nmod tests {\n    use iced::mouse;\n\n    use super::*;\n\n    fn g() -> u8 { mouse::Interaction::Pointer }\n}\n";

        let (out, skipped) = fix(src);

        assert_eq!(
            out, src,
            "an import the module's own spelling would over-qualify: {out}"
        );
        assert!(
            skipped.iter().any(|s| s.contains("another way")),
            "{skipped:?}"
        );
    }

    #[test]
    fn a_module_that_reads_the_file_shortens_with_it() {
        let src = "use iced::advanced::mouse;\nfn f() -> u8 {\n    mouse::Interaction::None\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn g() -> u8 { mouse::Interaction::Pointer }\n}\n";

        let out = rewrite_clean(src);
        assert!(out.contains("Interaction::Pointer"), "{out}");
        assert!(
            !out.contains("{ mouse::Interaction"),
            "the module reads what the file imported: {out}"
        );
    }

    #[test]
    fn a_qualification_inside_a_macro_body_is_shortened_too() {
        let src = "use iced::window;\nfn f() {\n    let _ = window::RedrawRequest::Wait;\n    assert_eq!(one(), window::RedrawRequest::Wait);\n}\nfn one() -> u8 { 0 }\n";

        let out = rewrite_clean(src);
        assert_eq!(
            out.matches("window::RedrawRequest::Wait").count(),
            0,
            "the compiler reads a macro body like any other code: {out}"
        );
        assert_eq!(out.matches("RedrawRequest::Wait").count(), 2, "{out}");
    }

    #[test]
    fn a_self_leaf_carries_the_import_from_inside_its_own_group() {
        let src = "use iced::advanced::mouse::{self, Cursor};\nfn f(_: Cursor) -> u8 {\n    mouse::Interaction::None\n}\n";

        let out = rewrite_clean(src);
        assert!(
            out.contains("use iced::advanced::mouse::{Interaction, Cursor};"),
            "{out}"
        );
        assert!(out.contains("Interaction::None"), "{out}");
    }
}
