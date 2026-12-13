use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use kithara_devtools_ratchet::{suppress::Suppressions, violation::Violation, walker::relative_to};
use syn::{
    BinOp, Block, Expr, ExprBinary, ExprField, ExprMethodCall, Fields, FnArg, ImplItem, Item,
    ItemImpl, Local, Pat, Signature, Stmt, Type, UseTree,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "pure_collect_loop";

    pub(super) const EXPLANATION: &str = "\
A `for` body that only pushes or extends one element into a path is \
`filter`/`map`/`collect` or `extend`. An `if` whose condition is a comparison \
or a predicate method on that element (`is_empty`, `is_some`, `is_none`, \
`is_ok`, `is_err`, `contains`, `starts_with`, `ends_with`), and whose body is \
only that push, is the filter. A function call in that condition is not a \
predicate. A counted repeat, an `if let`, a mutating or destination read, a \
call on the push receiver, in-place `*=`, and arithmetic `+=` are not this \
shape. A `push` whose inherent method body is proven to call a function, \
assign, or leave early, rather than only store into `self`, is a delivery. \
A trait implementation alone does not prove which method is called. \
The proof names the crate and the file's module, so the same short name in \
another crate or module is a different type. A module file belongs to the \
crate root that declares it, so a binary module does not share a library \
type. A file named by `#[path]`, including a nested one, stays unresolved. A \
`use` binds that name. A glob import does not, and a short name it could \
supply stays unresolved unless this module defines it. Inside a module, a \
relative `a::Batch` stays unresolved. A receiver bound by that same `for`, or a \
payload that reads the receiver, is not this shape. A `let`, `for`, closure, \
`if let` chain, or `match` binding, including a match guard, replaces an \
outer type of the same name, and an untyped one does not keep it. \
`extend`, `push_str`, and a `push` that only stores, including `Vec::push`, \
stay collects. `.find(..).is_some()` stays with Clippy `search_is_some`, which \
is already deny.";
}

pub(crate) struct PureCollectLoop;

impl Check<crate::config::IdiomsConfig> for PureCollectLoop {
    /// Delivery proof may live in another file of the same crate, so a
    /// per-file verdict would judge `slots.rs` without `batch.rs`. `just lint
    /// fast` and `just lint gate` do not run this check.
    fn caches_by_file(&self) -> bool {
        false
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let diagnostic = ctx.scan.rs_files(ctx.scope)?;
        let proof = proof_paths(&diagnostic, ctx.workspace_root);
        let mut indexes = HashMap::new();
        let mut delivering = HashSet::new();
        let mut stores = HashSet::new();
        let mut fields = HashMap::new();
        for path in &proof {
            let Some(source) = read_source(ctx, path) else {
                continue;
            };
            let Ok(file) = syn::parse_file(&source) else {
                continue;
            };
            let place = place_for(path, ctx.workspace_root, &mut indexes);
            index_file(&file, &place, &mut delivering, &mut stores, &mut fields);
        }
        let mut violations = Vec::new();
        for path in diagnostic.iter() {
            let Some(source) = read_source(ctx, path) else {
                continue;
            };
            let Ok(file) = syn::parse_file(&source) else {
                continue;
            };
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            let suppress = Suppressions::parse(&source);
            let mut visitor = CollectVisitor {
                rel: &rel,
                suppress: &suppress,
                delivering: &delivering,
                fields: &fields,
                place: place_for(path, ctx.workspace_root, &mut indexes),
                facts: Vec::new(),
                modules: Vec::new(),
                scopes: Vec::new(),
                out: &mut violations,
            };
            visitor.visit_file(&file);
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

struct CollectVisitor<'a> {
    suppress: &'a Suppressions,
    delivering: &'a HashSet<String>,
    fields: &'a HashMap<String, HashMap<String, String>>,
    place: FilePlace,
    /// Imports and local names of the file module, then of each inline `mod`.
    facts: Vec<ModuleFacts>,
    /// Inline `mod` stack above the file's module path.
    modules: Vec<String>,
    /// `None` is a binding whose type is not written down. It hides an outer
    /// binding of the same name instead of keeping that outer type.
    scopes: Vec<HashMap<String, Option<String>>>,
    out: &'a mut Vec<Violation>,
    rel: &'a str,
}

impl Visit<'_> for CollectVisitor<'_> {
    fn visit_file(&mut self, file: &syn::File) {
        self.facts
            .push(module_facts(&file.items, &self.place, &self.modules));
        visit::visit_file(self, file);
        self.facts.pop();
    }

    fn visit_item_fn(&mut self, item: &syn::ItemFn) {
        self.bind_signature(&item.sig);
        visit::visit_item_fn(self, item);
        self.scopes.pop();
    }

    fn visit_impl_item_fn(&mut self, item: &syn::ImplItemFn) {
        self.bind_signature(&item.sig);
        visit::visit_impl_item_fn(self, item);
        self.scopes.pop();
    }

    fn visit_trait_item_fn(&mut self, item: &syn::TraitItemFn) {
        self.bind_signature(&item.sig);
        visit::visit_trait_item_fn(self, item);
        self.scopes.pop();
    }

    fn visit_item_mod(&mut self, item: &syn::ItemMod) {
        self.modules.push(item.ident.to_string());
        let nested = match item.content.as_ref() {
            Some((_, items)) => items.as_slice(),
            None => &[],
        };
        self.facts
            .push(module_facts(nested, &self.place, &self.modules));
        visit::visit_item_mod(self, item);
        self.facts.pop();
        self.modules.pop();
    }

    fn visit_block(&mut self, block: &Block) {
        self.scopes.push(HashMap::new());
        visit::visit_block(self, block);
        self.scopes.pop();
    }

    fn visit_local(&mut self, local: &Local) {
        visit::visit_local(self, local);
        let mut bound = HashMap::new();
        record_bindings(&local.pat, &self.names(), &mut bound);
        if let Some(scope) = self.scopes.last_mut() {
            scope.extend(bound);
        }
    }

    fn visit_expr_closure(&mut self, expr: &syn::ExprClosure) {
        self.scopes.push(HashMap::new());
        self.bind_patterns(expr.inputs.iter());
        visit::visit_expr_closure(self, expr);
        self.scopes.pop();
    }

    fn visit_expr_for_loop(&mut self, expr: &syn::ExprForLoop) {
        self.visit_expr(&expr.expr);
        self.scopes.push(HashMap::new());
        self.bind_patterns(std::iter::once(expr.pat.as_ref()));
        if !effectful(&expr.expr)
            && let Some(message) = self.pure_collect_body(&expr.pat, &expr.body)
        {
            let line = expr.span().start().line;
            if !self.suppress.is_suppressed(line, consts::ID) {
                let key = format!("{}:{line}:pure_collect", self.rel);
                self.out.push(
                    Violation::deny(consts::ID, key, message)
                        .with_explanation(consts::EXPLANATION.into()),
                );
            }
        }
        self.visit_pat(&expr.pat);
        self.visit_block(&expr.body);
        self.scopes.pop();
    }

    fn visit_expr_if(&mut self, expr: &syn::ExprIf) {
        if is_let_chain(&expr.cond) {
            self.scopes.push(HashMap::new());
            self.visit_let_chain(&expr.cond);
            self.visit_block(&expr.then_branch);
            self.scopes.pop();
            if let Some((_, else_expr)) = &expr.else_branch {
                self.visit_expr(else_expr);
            }
            return;
        }
        visit::visit_expr_if(self, expr);
    }

    fn visit_expr_match(&mut self, expr: &syn::ExprMatch) {
        self.visit_expr(&expr.expr);
        for arm in &expr.arms {
            self.scopes.push(HashMap::new());
            self.bind_patterns(std::iter::once(&arm.pat));
            self.visit_pat_guards(&arm.pat);
            self.visit_expr(&arm.body);
            self.scopes.pop();
        }
    }

    fn visit_expr_while(&mut self, expr: &syn::ExprWhile) {
        if is_let_chain(&expr.cond) {
            self.scopes.push(HashMap::new());
            self.visit_let_chain(&expr.cond);
            self.visit_block(&expr.body);
            self.scopes.pop();
            return;
        }
        visit::visit_expr_while(self, expr);
    }
}

impl CollectVisitor<'_> {
    /// A let chain binds each pattern for the rest of the condition and the body.
    fn visit_let_chain(&mut self, expr: &Expr) {
        match expr {
            Expr::Group(group) => self.visit_let_chain(&group.expr),
            Expr::Paren(paren) => self.visit_let_chain(&paren.expr),
            Expr::Binary(binary) if matches!(binary.op, BinOp::And(_)) => {
                self.visit_let_chain(&binary.left);
                self.visit_let_chain(&binary.right);
            }
            Expr::Let(let_expr) => {
                self.visit_expr(&let_expr.expr);
                self.bind_patterns(std::iter::once(let_expr.pat.as_ref()));
            }
            other => self.visit_expr(other),
        }
    }

    fn visit_pat_guards(&mut self, pat: &Pat) {
        match pat {
            Pat::Guard(guard) => {
                self.visit_pat_guards(&guard.pat);
                self.visit_expr(&guard.guard);
            }
            Pat::Or(or) => {
                for case in &or.cases {
                    self.visit_pat_guards(case);
                }
            }
            Pat::Paren(inner) => self.visit_pat_guards(&inner.pat),
            Pat::Reference(inner) => self.visit_pat_guards(&inner.pat),
            Pat::Type(inner) => self.visit_pat_guards(&inner.pat),
            Pat::Ident(ident) => {
                if let Some((_, sub)) = &ident.subpat {
                    self.visit_pat_guards(sub);
                }
            }
            Pat::Tuple(tuple) => {
                for element in &tuple.elems {
                    self.visit_pat_guards(element);
                }
            }
            Pat::TupleStruct(tuple) => {
                for element in &tuple.elems {
                    self.visit_pat_guards(element);
                }
            }
            Pat::Slice(slice) => {
                for element in &slice.elems {
                    self.visit_pat_guards(element);
                }
            }
            Pat::Struct(fields) => {
                for field in &fields.fields {
                    self.visit_pat_guards(&field.pat);
                }
            }
            _ => {}
        }
    }

    fn bind_signature(&mut self, sig: &Signature) {
        let mut bound = HashMap::new();
        for input in &sig.inputs {
            let FnArg::Typed(pat_ty) = input else {
                continue;
            };
            let name = type_name(&pat_ty.ty, &self.names());
            record_typed(&pat_ty.pat, name, &self.names(), &mut bound);
        }
        self.scopes.push(bound);
    }

    fn bind_patterns<'p>(&mut self, pats: impl Iterator<Item = &'p Pat>) {
        let pats: Vec<&Pat> = pats.collect();
        let mut bound = HashMap::new();
        {
            let names = self.names();
            for pat in pats {
                record_bindings(pat, &names, &mut bound);
            }
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.extend(bound);
        }
    }

    fn names(&self) -> NameScope<'_> {
        let (imports, ambiguous, defined, has_glob) = self.facts.last().map_or_else(
            || (empty_map(), empty_set(), empty_set(), false),
            |facts| {
                (
                    &facts.imports,
                    &facts.ambiguous,
                    &facts.defined,
                    facts.has_glob,
                )
            },
        );
        NameScope {
            imports,
            ambiguous,
            defined,
            has_glob,
            place: &self.place,
            inline: &self.modules,
        }
    }

    fn pure_collect_body(&self, pat: &Pat, body: &Block) -> Option<&'static str> {
        let idents = pat_idents(pat);
        if idents.is_empty() {
            return None;
        }
        let [stmt] = body.stmts.as_slice() else {
            return None;
        };
        let Stmt::Expr(expr, _) = stmt else {
            return None;
        };
        match expr {
            Expr::MethodCall(call) => {
                let (receiver, payload) = collect_call(call)?;
                if skips_collect(self, &idents, &receiver, payload, call) {
                    return None;
                }
                Some(
                    "loop body only pushes or extends a collection; use `map`/`collect` or `extend`",
                )
            }
            Expr::If(expr_if) if expr_if.else_branch.is_none() => {
                let [Stmt::Expr(Expr::MethodCall(call), _)] = expr_if.then_branch.stmts.as_slice()
                else {
                    return None;
                };
                let (receiver, payload) = collect_call(call)?;
                if skips_collect(self, &idents, &receiver, payload, call)
                    || !pure_filter(&expr_if.cond, &idents, &receiver)
                {
                    return None;
                }
                Some("loop body only filters into a push; use `filter`/`map`/`collect`")
            }
            _ => None,
        }
    }

    /// `push` is a delivery only with an effectful inherent method on the
    /// receiver type. A trait implementation alone cannot identify the called
    /// method. `extend`, `push_str`, and unresolved receivers stay collects.
    fn proven_delivery(&self, call: &ExprMethodCall, receiver: &[String]) -> bool {
        call.method == "push"
            && self
                .receiver_type(receiver)
                .is_some_and(|name| self.delivering.contains(&name))
    }

    fn receiver_type(&self, receiver: &[String]) -> Option<String> {
        let (root, fields) = receiver.split_first()?;
        let mut current = self.lookup(root)?.to_string();
        for field in fields {
            current = self.fields.get(&current)?.get(field)?.clone();
        }
        Some(current)
    }

    fn lookup(&self, ident: &str) -> Option<&str> {
        for scope in self.scopes.iter().rev() {
            if let Some(binding) = scope.get(ident) {
                return binding.as_deref();
            }
        }
        None
    }
}

fn pure_filter(cond: &Expr, idents: &[String], receiver: &[String]) -> bool {
    expr_uses(cond, idents)
        && !effectful(cond)
        && !contains_let(cond)
        && !mutating_call(cond)
        && !mentions_receiver(cond, receiver)
        && only_predicates(cond)
}

fn collect_call(call: &ExprMethodCall) -> Option<(Vec<String>, &Expr)> {
    let name = call.method.to_string();
    if !matches!(name.as_str(), "push" | "extend" | "push_str") || call.args.len() != 1 {
        return None;
    }
    let receiver = access_chain(&call.receiver)?;
    if receiver.is_empty() || effectful(&call.args[0]) {
        return None;
    }
    Some((receiver, &call.args[0]))
}

fn access_chain(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Path(path) => Some(
            path.path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect(),
        ),
        Expr::Field(ExprField { base, member, .. }) => {
            let mut chain = access_chain(base)?;
            match member {
                syn::Member::Named(name) => chain.push(name.to_string()),
                syn::Member::Unnamed(index) => chain.push(index.index.to_string()),
            }
            Some(chain)
        }
        Expr::Reference(inner) => access_chain(&inner.expr),
        Expr::Paren(inner) => access_chain(&inner.expr),
        Expr::Unary(inner) => access_chain(&inner.expr),
        _ => None,
    }
}

fn pat_idents(pat: &Pat) -> Vec<String> {
    let mut idents = Vec::new();
    collect_pat_idents(pat, &mut idents);
    idents
}

fn collect_pat_idents(pat: &Pat, idents: &mut Vec<String>) {
    match pat {
        Pat::Ident(ident) if ident.ident != "_" => {
            idents.push(ident.ident.to_string());
            if let Some((_, sub)) = &ident.subpat {
                collect_pat_idents(sub, idents);
            }
        }
        Pat::Reference(inner) => collect_pat_idents(&inner.pat, idents),
        Pat::Tuple(tuple) => {
            for element in &tuple.elems {
                collect_pat_idents(element, idents);
            }
        }
        Pat::TupleStruct(tuple) => {
            for element in &tuple.elems {
                collect_pat_idents(element, idents);
            }
        }
        Pat::Slice(slice) => {
            for element in &slice.elems {
                collect_pat_idents(element, idents);
            }
        }
        Pat::Struct(fields) => {
            for field in &fields.fields {
                collect_pat_idents(&field.pat, idents);
            }
        }
        Pat::Type(typed) => collect_pat_idents(&typed.pat, idents),
        Pat::Or(or) => {
            for case in &or.cases {
                collect_pat_idents(case, idents);
            }
        }
        Pat::Paren(inner) => collect_pat_idents(&inner.pat, idents),
        _ => {}
    }
}

fn expr_uses(expr: &Expr, idents: &[String]) -> bool {
    struct Uses<'a> {
        idents: &'a [String],
        hit: bool,
    }

    impl Visit<'_> for Uses<'_> {
        fn visit_path(&mut self, path: &syn::Path) {
            if path.segments.first().is_some_and(|segment| {
                self.idents
                    .iter()
                    .any(|ident| ident == &segment.ident.to_string())
            }) {
                self.hit = true;
            }
            visit::visit_path(self, path);
        }
    }
    let mut uses = Uses { idents, hit: false };
    uses.visit_expr(expr);
    uses.hit
}

fn is_let_chain(expr: &Expr) -> bool {
    match expr {
        Expr::Group(group) => is_let_chain(&group.expr),
        Expr::Paren(paren) => is_let_chain(&paren.expr),
        Expr::Let(_) => true,
        Expr::Binary(binary) if matches!(binary.op, BinOp::And(_)) => {
            is_let_chain(&binary.left) || is_let_chain(&binary.right)
        }
        _ => false,
    }
}

fn contains_let(expr: &Expr) -> bool {
    struct Lets(bool);

    impl Visit<'_> for Lets {
        fn visit_expr_let(&mut self, _: &syn::ExprLet) {
            self.0 = true;
        }
    }
    let mut lets = Lets(false);
    lets.visit_expr(expr);
    lets.0
}

fn mutating_call(expr: &Expr) -> bool {
    struct Calls(bool);

    impl Visit<'_> for Calls {
        fn visit_expr_method_call(&mut self, call: &ExprMethodCall) {
            if matches!(
                call.method.to_string().as_str(),
                "append"
                    | "clear"
                    | "drain"
                    | "entry"
                    | "extend"
                    | "get_mut"
                    | "insert"
                    | "or_insert"
                    | "pop"
                    | "push"
                    | "push_str"
                    | "remove"
                    | "retain"
                    | "send"
                    | "swap_remove"
                    | "take"
                    | "truncate"
                    | "try_send"
                    | "write"
            ) {
                self.0 = true;
                return;
            }
            visit::visit_expr_method_call(self, call);
        }
    }
    let mut calls = Calls(false);
    calls.visit_expr(expr);
    calls.0
}

fn only_predicates(expr: &Expr) -> bool {
    struct Pred(bool);

    impl Visit<'_> for Pred {
        fn visit_expr_call(&mut self, _: &syn::ExprCall) {
            self.0 = true;
        }

        fn visit_expr_method_call(&mut self, call: &ExprMethodCall) {
            if !matches!(
                call.method.to_string().as_str(),
                "contains"
                    | "ends_with"
                    | "is_empty"
                    | "is_err"
                    | "is_none"
                    | "is_ok"
                    | "is_some"
                    | "starts_with"
            ) {
                self.0 = true;
                return;
            }
            visit::visit_expr_method_call(self, call);
        }
    }

    let mut pred = Pred(false);
    pred.visit_expr(expr);
    !pred.0
}

fn mentions_receiver(expr: &Expr, receiver: &[String]) -> bool {
    struct Mention<'a> {
        receiver: &'a [String],
        hit: bool,
    }

    impl Visit<'_> for Mention<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            if let Some(chain) = access_chain(expr)
                && chain.len() >= self.receiver.len()
                && chain.starts_with(self.receiver)
            {
                self.hit = true;
            }
            if !self.hit {
                visit::visit_expr(self, expr);
            }
        }
    }
    let mut mention = Mention {
        receiver,
        hit: false,
    };
    mention.visit_expr(expr);
    mention.hit
}

fn effectful(expr: &Expr) -> bool {
    struct Effects(bool);

    impl Visit<'_> for Effects {
        fn visit_expr_assign(&mut self, _: &syn::ExprAssign) {
            self.0 = true;
        }

        fn visit_expr_await(&mut self, _: &syn::ExprAwait) {
            self.0 = true;
        }

        fn visit_expr_binary(&mut self, expr: &ExprBinary) {
            if matches!(
                expr.op,
                BinOp::AddAssign(_)
                    | BinOp::SubAssign(_)
                    | BinOp::MulAssign(_)
                    | BinOp::DivAssign(_)
                    | BinOp::RemAssign(_)
                    | BinOp::BitOrAssign(_)
                    | BinOp::BitAndAssign(_)
                    | BinOp::BitXorAssign(_)
                    | BinOp::ShlAssign(_)
                    | BinOp::ShrAssign(_)
            ) {
                self.0 = true;
                return;
            }
            visit::visit_expr_binary(self, expr);
        }

        fn visit_expr_break(&mut self, _: &syn::ExprBreak) {
            self.0 = true;
        }

        fn visit_expr_continue(&mut self, _: &syn::ExprContinue) {
            self.0 = true;
        }

        fn visit_expr_return(&mut self, _: &syn::ExprReturn) {
            self.0 = true;
        }

        fn visit_expr_try(&mut self, _: &syn::ExprTry) {
            self.0 = true;
        }

        fn visit_expr_yield(&mut self, _: &syn::ExprYield) {
            self.0 = true;
        }

        fn visit_macro(&mut self, _: &syn::Macro) {
            self.0 = true;
        }
    }
    let mut effects = Effects(false);
    effects.visit_expr(expr);
    effects.0
}

fn skips_collect(
    visitor: &CollectVisitor<'_>,
    idents: &[String],
    receiver: &[String],
    payload: &Expr,
    call: &ExprMethodCall,
) -> bool {
    receiver
        .first()
        .is_some_and(|root| idents.iter().any(|ident| ident == root))
        || mentions_receiver(payload, receiver)
        || visitor.proven_delivery(call, receiver)
        || !expr_uses(payload, idents)
}

fn index_file(
    file: &syn::File,
    place: &FilePlace,
    delivering: &mut HashSet<String>,
    stores: &mut HashSet<String>,
    fields: &mut HashMap<String, HashMap<String, String>>,
) {
    let mut inline = Vec::new();
    index_items(&file.items, place, &mut inline, delivering, stores, fields);
}

fn index_items(
    items: &[Item],
    place: &FilePlace,
    inline: &mut Vec<String>,
    delivering: &mut HashSet<String>,
    stores: &mut HashSet<String>,
    fields: &mut HashMap<String, HashMap<String, String>>,
) {
    let facts = module_facts(items, place, inline);
    let mut nested = Vec::new();
    {
        let names = NameScope {
            place,
            inline,
            imports: &facts.imports,
            ambiguous: &facts.ambiguous,
            defined: &facts.defined,
            has_glob: facts.has_glob,
        };
        for item in items {
            match item {
                Item::Struct(item) => {
                    let key = names.local(&item.ident.to_string());
                    let map = field_types(&item.fields, &names);
                    fields.entry(key).or_insert(map);
                }
                Item::Impl(item) => note_push(item, &names, delivering, stores),
                Item::Mod(item) => {
                    if let Some((_, content)) = &item.content {
                        nested.push((item.ident.to_string(), content.as_slice()));
                    }
                }
                _ => {}
            }
        }
    }
    for (name, content) in nested {
        inline.push(name);
        index_items(content, place, inline, delivering, stores, fields);
        inline.pop();
    }
}

fn field_types(fields: &Fields, names: &NameScope<'_>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    match fields {
        Fields::Named(named) => {
            for field in &named.named {
                if let Some(ident) = &field.ident
                    && let Some(ty) = type_name(&field.ty, names)
                {
                    map.insert(ident.to_string(), ty);
                }
            }
        }
        Fields::Unnamed(unnamed) => {
            for (index, field) in unnamed.unnamed.iter().enumerate() {
                if let Some(ty) = type_name(&field.ty, names) {
                    map.insert(index.to_string(), ty);
                }
            }
        }
        Fields::Unit => {}
    }
    map
}

/// Trait implementations cannot grant delivery: inherent methods can win.
/// Their store-only bodies still veto delivery evidence for the same type.
fn note_push(
    item: &ItemImpl,
    names: &NameScope<'_>,
    delivering: &mut HashSet<String>,
    stores: &mut HashSet<String>,
) {
    let Some(name) = type_name(&item.self_ty, names) else {
        return;
    };
    let mut saw_push = false;
    let mut delivers = false;
    let mut stores_only = false;
    for member in &item.items {
        let ImplItem::Fn(fun) = member else {
            continue;
        };
        if fun.sig.ident != "push" || fun.sig.receiver().is_none() {
            continue;
        }
        saw_push = true;
        if delivers_block(&fun.block) {
            delivers = true;
        } else {
            stores_only = true;
        }
    }
    if !saw_push {
        return;
    }
    if stores_only {
        delivering.remove(&name);
        stores.insert(name);
        return;
    }
    if item.trait_.is_none() && delivers && !stores.contains(&name) {
        delivering.insert(name);
    }
}

fn record_bindings(pat: &Pat, names: &NameScope<'_>, scope: &mut HashMap<String, Option<String>>) {
    match pat {
        Pat::Type(typed) => {
            let named = type_name(&typed.ty, names);
            record_typed(&typed.pat, named, names, scope);
        }
        Pat::Ident(ident) => {
            if ident.ident != "_" {
                scope.insert(ident.ident.to_string(), None);
            }
            if let Some((_, sub)) = &ident.subpat {
                record_bindings(sub, names, scope);
            }
        }
        Pat::Reference(inner) => record_bindings(&inner.pat, names, scope),
        Pat::Paren(inner) => record_bindings(&inner.pat, names, scope),
        Pat::Tuple(tuple) => {
            for element in &tuple.elems {
                record_bindings(element, names, scope);
            }
        }
        Pat::TupleStruct(tuple) => {
            for element in &tuple.elems {
                record_bindings(element, names, scope);
            }
        }
        Pat::Slice(slice) => {
            for element in &slice.elems {
                record_bindings(element, names, scope);
            }
        }
        Pat::Struct(fields) => {
            for field in &fields.fields {
                record_bindings(&field.pat, names, scope);
            }
        }
        Pat::Or(or) => {
            for case in &or.cases {
                record_bindings(case, names, scope);
            }
        }
        Pat::Guard(guard) => record_bindings(&guard.pat, names, scope),
        _ => {}
    }
}

fn record_typed(
    pat: &Pat,
    ty: Option<String>,
    names: &NameScope<'_>,
    scope: &mut HashMap<String, Option<String>>,
) {
    match pat {
        Pat::Ident(ident) => {
            if ident.ident != "_" {
                scope.insert(ident.ident.to_string(), ty.clone());
            }
            if let Some((_, sub)) = &ident.subpat {
                record_bindings(sub, names, scope);
            }
        }
        Pat::Reference(inner) => record_typed(&inner.pat, ty, names, scope),
        Pat::Paren(inner) => record_typed(&inner.pat, ty, names, scope),
        Pat::Type(inner) => {
            let named = type_name(&inner.ty, names);
            record_typed(&inner.pat, named, names, scope);
        }
        other => record_bindings(other, names, scope),
    }
}

#[derive(Clone)]
struct FilePlace {
    crate_name: String,
    file_modules: Vec<String>,
    /// A `#[path]` target is not a conventional `src/` module.
    path_attributed: bool,
}

impl FilePlace {
    fn fixture() -> Self {
        Self {
            crate_name: "fixture".to_string(),
            file_modules: Vec::new(),
            path_attributed: false,
        }
    }

    /// Identity comes from the crate root that declares the file. `#[path]`
    /// targets and files no root declares stay unresolved.
    fn from_path(path: &Path, workspace: &Path, index: &ModuleIndex) -> Self {
        let absolute = absolute_path(path, workspace);
        if index.unresolved.contains(&absolute) {
            return Self::unresolved(&absolute);
        }
        let Some(owned) = index.owners.get(&absolute) else {
            return Self::unresolved(&absolute);
        };
        let Some(root) = crate_root(&absolute) else {
            return Self::fixture();
        };
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let package = root
            .strip_prefix(&workspace)
            .unwrap_or(root.as_path())
            .to_string_lossy()
            .replace('\\', "/");
        Self {
            crate_name: format!("{package}::{}", owned.target),
            file_modules: owned.modules.clone(),
            path_attributed: false,
        }
    }

    fn unresolved(absolute: &Path) -> Self {
        Self {
            crate_name: format!("path:{}", absolute.to_string_lossy().replace('\\', "/")),
            file_modules: Vec::new(),
            path_attributed: true,
        }
    }

    fn prefix(&self, inline: &[String]) -> Vec<String> {
        let mut parts = vec![self.crate_name.clone()];
        parts.extend(self.file_modules.iter().cloned());
        parts.extend(inline.iter().cloned());
        parts
    }

    fn local(&self, inline: &[String], name: &str) -> String {
        let mut parts = self.prefix(inline);
        parts.push(name.to_string());
        parts.join("::")
    }

    fn rooted(&self, tail: &[String]) -> String {
        let mut parts = vec![self.crate_name.clone()];
        parts.extend(tail.iter().cloned());
        parts.join("::")
    }

    fn parent(&self, inline: &[String], depth: usize) -> Vec<String> {
        let mut parts = self.prefix(inline);
        for _ in 0..depth {
            if parts.len() > 1 {
                parts.pop();
            }
        }
        parts
    }
}

struct NameScope<'a> {
    place: &'a FilePlace,
    inline: &'a [String],
    imports: &'a HashMap<String, String>,
    ambiguous: &'a HashSet<String>,
    defined: &'a HashSet<String>,
    has_glob: bool,
}

impl NameScope<'_> {
    fn local(&self, name: &str) -> String {
        self.place.local(self.inline, name)
    }

    fn resolve_path(&self, path: &syn::Path) -> Option<String> {
        if self.place.path_attributed {
            return None;
        }
        let idents: Vec<String> = path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect();
        if path.leading_colon.is_some() {
            return non_empty(idents.join("::"));
        }
        match idents.first().map(String::as_str) {
            Some("crate") => non_empty(self.place.rooted(&idents[1..])),
            Some("self") => non_empty(join_parts(&self.place.prefix(self.inline), &idents[1..])),
            Some("super") => {
                let mut depth = 0usize;
                let mut rest = idents.as_slice();
                while rest.first().is_some_and(|segment| segment == "super") {
                    depth += 1;
                    rest = &rest[1..];
                }
                non_empty(join_parts(&self.place.parent(self.inline, depth), rest))
            }
            _ if idents.len() == 1 => {
                let name = &idents[0];
                if self.ambiguous.contains(name) {
                    return None;
                }
                if let Some(imported) = self.imports.get(name) {
                    return Some(imported.clone());
                }
                if self.defined.contains(name) {
                    return Some(self.local(name));
                }
                if self.has_glob {
                    return None;
                }
                Some(self.local(name))
            }
            _ if self.place.file_modules.is_empty() && self.inline.is_empty() => {
                non_empty(self.place.rooted(&idents))
            }
            _ => None,
        }
    }
}

fn type_name(ty: &Type, names: &NameScope<'_>) -> Option<String> {
    match ty {
        Type::Reference(inner) => type_name(&inner.elem, names),
        Type::Paren(inner) => type_name(&inner.elem, names),
        Type::Group(inner) => type_name(&inner.elem, names),
        Type::Path(path) => names.resolve_path(&path.path),
        _ => None,
    }
}

fn delivers_block(block: &Block) -> bool {
    block.stmts.iter().any(|stmt| match stmt {
        Stmt::Expr(expr, _) => delivers_expr(expr),
        Stmt::Local(local) => local
            .init
            .as_ref()
            .is_some_and(|init| delivers_expr(&init.expr)),
        Stmt::Item(_) | Stmt::Macro(_) => false,
    })
}

/// A delivery is a function call, assignment, or early exit outside the arguments
/// of a store into `self`. Calls used only to compute the stored value stay stores.
fn delivers_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Call(_)
        | Expr::Assign(_)
        | Expr::Await(_)
        | Expr::Return(_)
        | Expr::Yield(_)
        | Expr::Break(_)
        | Expr::Continue(_) => true,
        Expr::Binary(expr) if assigns(expr.op) => true,
        Expr::MethodCall(call) if receiver_is_self(&call.receiver) && is_insert(&call.method) => {
            false
        }
        Expr::Try(expr) => delivers_expr(&expr.expr),
        Expr::If(expr) => {
            delivers_expr(&expr.cond)
                || delivers_block(&expr.then_branch)
                || expr
                    .else_branch
                    .as_ref()
                    .is_some_and(|(_, else_expr)| delivers_expr(else_expr))
        }
        Expr::Block(expr) => delivers_block(&expr.block),
        Expr::Match(expr) => {
            delivers_expr(&expr.expr) || expr.arms.iter().any(|arm| delivers_expr(&arm.body))
        }
        Expr::Unsafe(expr) => delivers_block(&expr.block),
        Expr::Loop(expr) => delivers_block(&expr.body),
        Expr::ForLoop(expr) => delivers_expr(&expr.expr) || delivers_block(&expr.body),
        Expr::While(expr) => delivers_expr(&expr.cond) || delivers_block(&expr.body),
        Expr::Reference(expr) => delivers_expr(&expr.expr),
        Expr::Paren(expr) => delivers_expr(&expr.expr),
        Expr::Group(expr) => delivers_expr(&expr.expr),
        Expr::Unary(expr) => delivers_expr(&expr.expr),
        _ => false,
    }
}

fn is_insert(name: &syn::Ident) -> bool {
    matches!(name.to_string().as_str(), "push" | "extend" | "push_str")
}

fn receiver_is_self(expr: &Expr) -> bool {
    match expr {
        Expr::Path(path) => path.path.is_ident("self"),
        Expr::Field(field) => receiver_is_self(&field.base),
        Expr::Reference(inner) => receiver_is_self(&inner.expr),
        Expr::Paren(inner) => receiver_is_self(&inner.expr),
        Expr::Group(inner) => receiver_is_self(&inner.expr),
        Expr::Unary(inner) => receiver_is_self(&inner.expr),
        _ => false,
    }
}

fn assigns(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
            | BinOp::BitOrAssign(_)
            | BinOp::BitAndAssign(_)
            | BinOp::BitXorAssign(_)
            | BinOp::ShlAssign(_)
            | BinOp::ShrAssign(_)
    )
}

struct ModuleFacts {
    imports: HashMap<String, String>,
    ambiguous: HashSet<String>,
    defined: HashSet<String>,
    has_glob: bool,
}

fn module_facts(items: &[Item], place: &FilePlace, inline: &[String]) -> ModuleFacts {
    let (imports, ambiguous) = module_imports(items, place, inline);
    ModuleFacts {
        imports,
        ambiguous,
        defined: defined_names(items),
        has_glob: has_glob_import(items),
    }
}

fn defined_names(items: &[Item]) -> HashSet<String> {
    let mut names = HashSet::new();
    for item in items {
        let name = match item {
            Item::Struct(item) => Some(item.ident.to_string()),
            Item::Enum(item) => Some(item.ident.to_string()),
            Item::Union(item) => Some(item.ident.to_string()),
            Item::Type(item) => Some(item.ident.to_string()),
            Item::Trait(item) => Some(item.ident.to_string()),
            _ => None,
        };
        if let Some(name) = name {
            names.insert(name);
        }
    }
    names
}

fn has_glob_import(items: &[Item]) -> bool {
    items.iter().any(|item| {
        let Item::Use(item_use) = item else {
            return false;
        };
        use_tree_has_glob(&item_use.tree)
    })
}

fn use_tree_has_glob(tree: &UseTree) -> bool {
    match tree {
        UseTree::Glob(_) => true,
        UseTree::Path(path) => use_tree_has_glob(&path.tree),
        UseTree::Group(group) => group.items.iter().any(use_tree_has_glob),
        UseTree::Name(_) | UseTree::Rename(_) => false,
    }
}

fn module_imports(
    items: &[Item],
    place: &FilePlace,
    inline: &[String],
) -> (HashMap<String, String>, HashSet<String>) {
    let mut imports = HashMap::new();
    let mut ambiguous = HashSet::new();
    for item in items {
        if let Item::Use(item_use) = item {
            record_use(
                &item_use.tree,
                &[],
                place,
                inline,
                &mut imports,
                &mut ambiguous,
            );
        }
    }
    (imports, ambiguous)
}

fn record_use(
    tree: &UseTree,
    base: &[String],
    place: &FilePlace,
    inline: &[String],
    imports: &mut HashMap<String, String>,
    ambiguous: &mut HashSet<String>,
) {
    match tree {
        UseTree::Path(path) => {
            let segment = path.ident.to_string();
            let next = if segment == "super" {
                if base.is_empty() {
                    place.parent(inline, 1)
                } else {
                    let mut next = base.to_vec();
                    if next.len() > 1 {
                        next.pop();
                    }
                    next
                }
            } else if base.is_empty() {
                match segment.as_str() {
                    "crate" => vec![place.crate_name.clone()],
                    "self" => place.prefix(inline),
                    _ if place.file_modules.is_empty() && inline.is_empty() => {
                        vec![place.crate_name.clone(), segment]
                    }
                    _ => return,
                }
            } else {
                let mut next = base.to_vec();
                next.push(segment);
                next
            };
            record_use(&path.tree, &next, place, inline, imports, ambiguous);
        }
        UseTree::Name(name) => bind_import(
            imports,
            ambiguous,
            name.ident.to_string(),
            join_parts(base, &[name.ident.to_string()]),
        ),
        UseTree::Rename(rename) => bind_import(
            imports,
            ambiguous,
            rename.rename.to_string(),
            join_parts(base, &[rename.ident.to_string()]),
        ),
        UseTree::Group(group) => {
            for item in &group.items {
                record_use(item, base, place, inline, imports, ambiguous);
            }
        }
        UseTree::Glob(_) => {}
    }
}

fn bind_import(
    imports: &mut HashMap<String, String>,
    ambiguous: &mut HashSet<String>,
    local: String,
    key: String,
) {
    if ambiguous.contains(&local) {
        return;
    }
    match imports.get(&local) {
        Some(existing) if existing == &key => {}
        Some(_) => {
            imports.remove(&local);
            ambiguous.insert(local);
        }
        None => {
            imports.insert(local, key);
        }
    }
}

fn join_parts(prefix: &[String], rest: &[String]) -> String {
    prefix
        .iter()
        .cloned()
        .chain(rest.iter().cloned())
        .collect::<Vec<_>>()
        .join("::")
}

fn non_empty(named: String) -> Option<String> {
    if named.is_empty() { None } else { Some(named) }
}

fn empty_map() -> &'static HashMap<String, String> {
    use std::sync::OnceLock;
    static EMPTY: OnceLock<HashMap<String, String>> = OnceLock::new();
    EMPTY.get_or_init(HashMap::new)
}

fn empty_set() -> &'static HashSet<String> {
    use std::sync::OnceLock;
    static EMPTY: OnceLock<HashSet<String>> = OnceLock::new();
    EMPTY.get_or_init(HashSet::new)
}

fn read_source(ctx: &Context<'_>, path: &Path) -> Option<String> {
    ctx.scan
        .source(path)
        .map(|text| text.to_string())
        .or_else(|| fs::read_to_string(absolute_path(path, ctx.workspace_root)).ok())
}

/// Diagnostic files are the scan's selection. Proof files are those plus every
/// `.rs` under each selected file's crate `src/`, so one file still sees its
/// sibling impl. Violations are emitted only for the diagnostic files.
fn proof_paths(diagnostic: &[PathBuf], workspace: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in diagnostic {
        let absolute = absolute_path(path, workspace);
        if seen.insert(absolute.clone()) {
            out.push(path.clone());
        }
        if let Some(root) = crate_root(&absolute) {
            collect_rs(&root.join("src"), &mut seen, &mut out);
        }
    }
    out
}

fn collect_rs(dir: &Path, seen: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == "target") {
            continue;
        }
        if path.is_dir() {
            collect_rs(&path, seen, out);
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "rs") {
            let absolute = path.canonicalize().unwrap_or(path);
            if seen.insert(absolute.clone()) {
                out.push(absolute);
            }
        }
    }
}

fn absolute_path(path: &Path, workspace: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    };
    joined.canonicalize().unwrap_or(joined)
}

fn crate_root(file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent()?.to_path_buf();
    loop {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct OwnedModule {
    target: String,
    modules: Vec<String>,
}

#[derive(Default)]
struct ModuleIndex {
    owners: HashMap<PathBuf, OwnedModule>,
    unresolved: HashSet<PathBuf>,
}

impl ModuleIndex {
    fn claim(&mut self, path: PathBuf, owned: OwnedModule) -> bool {
        if self.unresolved.contains(&path) {
            return false;
        }
        match self.owners.get(&path) {
            Some(existing) if existing == &owned => false,
            Some(_) => {
                self.mark_unresolved(path);
                false
            }
            None => {
                self.owners.insert(path, owned);
                true
            }
        }
    }

    fn mark_unresolved(&mut self, path: PathBuf) {
        if let Some(owner) = self.owners.remove(&path) {
            self.owners.retain(|file, candidate| {
                let descendant = candidate.target == owner.target
                    && candidate.modules.starts_with(&owner.modules);
                if descendant {
                    self.unresolved.insert(file.clone());
                }
                !descendant
            });
        }
        self.unresolved.insert(path);
    }
}

fn place_for(
    path: &Path,
    workspace: &Path,
    indexes: &mut HashMap<PathBuf, ModuleIndex>,
) -> FilePlace {
    let absolute = absolute_path(path, workspace);
    let Some(root) = crate_root(&absolute) else {
        return FilePlace::unresolved(&absolute);
    };
    if !indexes.contains_key(&root) {
        let built = index_package(&root);
        indexes.insert(root.clone(), built);
    }
    let Some(index) = indexes.get(&root) else {
        return FilePlace::unresolved(&absolute);
    };
    FilePlace::from_path(path, workspace, index)
}

/// Files reached from `src/lib.rs`, `src/main.rs`, and `src/bin`. External
/// `#[path]` files stay unresolved; an inline attribute supplies the directory
/// of its descendants. Paths are relative to the enclosing module directory.
fn index_package(crate_root: &Path) -> ModuleIndex {
    let mut index = ModuleIndex::default();
    let src = crate_root.join("src");
    if src.join("lib.rs").is_file() {
        walk_module_file(&src.join("lib.rs"), "lib", &[], &mut index);
    }
    if src.join("main.rs").is_file() {
        walk_module_file(&src.join("main.rs"), "bin", &[], &mut index);
    }
    let Ok(entries) = fs::read_dir(src.join("bin")) else {
        return index;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            walk_module_file(&path, &format!("bin::{name}"), &[], &mut index);
        } else if path.is_dir() && path.join("main.rs").is_file() {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            walk_module_file(
                &path.join("main.rs"),
                &format!("bin::{name}"),
                &[],
                &mut index,
            );
        }
    }
    index
}

fn walk_module_file(file: &Path, target: &str, modules: &[String], index: &mut ModuleIndex) {
    let absolute = canonical_file(file);
    let owned = OwnedModule {
        target: target.to_string(),
        modules: modules.to_vec(),
    };
    if !index.claim(absolute.clone(), owned) {
        return;
    }
    let Ok(source) = fs::read_to_string(&absolute) else {
        return;
    };
    let Ok(parsed) = syn::parse_file(&source) else {
        return;
    };
    let mod_dir = if modules.is_empty() {
        absolute.parent().unwrap_or(&absolute).to_path_buf()
    } else {
        module_dir(&absolute)
    };
    walk_items(&parsed.items, &mod_dir, target, modules, index);
}

fn walk_items(
    items: &[Item],
    mod_dir: &Path,
    target: &str,
    modules: &[String],
    index: &mut ModuleIndex,
) {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        let name = module.ident.to_string();
        let relative = path_attribute(&module.attrs);
        if let Some((_, content)) = &module.content {
            let child_dir = relative
                .as_ref()
                .map_or_else(|| mod_dir.join(&name), |relative| mod_dir.join(relative));
            let mut child_modules = modules.to_vec();
            child_modules.push(name);
            walk_items(content, &child_dir, target, &child_modules, index);
            continue;
        }
        if let Some(relative) = relative {
            index.mark_unresolved(canonical_file(&mod_dir.join(relative)));
            continue;
        }
        let Some(child) = resolve_mod_file(mod_dir, &name) else {
            continue;
        };
        let mut child_modules = modules.to_vec();
        child_modules.push(name);
        walk_module_file(&child, target, &child_modules, index);
    }
}

fn module_dir(file: &Path) -> PathBuf {
    let parent = file.parent().unwrap_or(file);
    match file.file_name().and_then(|name| name.to_str()) {
        Some("mod.rs") => parent.to_path_buf(),
        _ => parent.join(file.file_stem().unwrap_or_default()),
    }
}

fn resolve_mod_file(mod_dir: &Path, name: &str) -> Option<PathBuf> {
    let file = mod_dir.join(format!("{name}.rs"));
    if file.is_file() {
        return Some(file);
    }
    let module = mod_dir.join(name).join("mod.rs");
    module.is_file().then_some(module)
}

fn path_attribute(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        let syn::Meta::NameValue(name) = &attr.meta else {
            continue;
        };
        if !name.path.is_ident("path") {
            continue;
        }
        let Expr::Lit(literal) = &name.value else {
            continue;
        };
        let syn::Lit::Str(value) = &literal.lit else {
            continue;
        };
        return Some(value.value());
    }
    None
}

fn canonical_file(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use kithara_devtools_ratchet::{baseline::Baseline, violation::Severity};

    use super::*;

    fn check(src: &str) -> Vec<Violation> {
        judge(&FilePlace::fixture(), &[(FilePlace::fixture(), src)], src)
    }

    fn judge(place: &FilePlace, indexed: &[(FilePlace, &str)], src: &str) -> Vec<Violation> {
        let mut delivering = HashSet::new();
        let mut stores = HashSet::new();
        let mut fields = HashMap::new();
        for (indexed_place, text) in indexed {
            let file = syn::parse_file(text).expect("indexed fixture parses");
            index_file(
                &file,
                indexed_place,
                &mut delivering,
                &mut stores,
                &mut fields,
            );
        }
        let file = syn::parse_file(src).expect("fixture parses");
        let suppress = Suppressions::parse(src);
        let mut out = Vec::new();
        CollectVisitor {
            rel: "fixture.rs",
            suppress: &suppress,
            delivering: &delivering,
            fields: &fields,
            place: place.clone(),
            facts: Vec::new(),
            modules: Vec::new(),
            scopes: Vec::new(),
            out: &mut out,
        }
        .visit_file(&file);
        out
    }

    struct TempWorkspace(PathBuf);

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_workspace(label: &str) -> TempWorkspace {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("kithara-pure-{label}-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        TempWorkspace(path)
    }

    fn messages(src: &str) -> Vec<String> {
        check(src)
            .into_iter()
            .map(|violation| violation.message)
            .collect()
    }

    #[test]
    fn a_push_loop_is_a_deny_and_an_empty_baseline_fails() {
        let src = "fn f(xs: &[u8]) -> Vec<u8> {\n    let mut out = Vec::new();\n    for x in xs { out.push(*x); }\n    out\n}\n";
        let out = check(src);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].severity, Severity::Deny);
        assert!(
            Baseline::default().diff(&out).has_failures(),
            "a new deny fails an empty baseline"
        );
    }

    #[test]
    fn a_delivering_push_is_not_a_collect_and_vec_push_and_extend_still_are() {
        let src = "\
struct Batch(Vec<u8>);
impl Batch {
    fn push(&mut self, entry: u8) {
        if entry == 0 {
            self.0.push(entry);
        } else {
            deliver(entry);
        }
    }
}
fn deliver(_: u8) {}
fn cancelled(items: &[u8], batch: &mut Batch) {
    for entry in items {
        batch.push(*entry);
    }
}
fn stored(xs: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for x in xs {
        out.push(*x);
    }
    out
}
fn extended(xs: &[Vec<u8>], mut out: Vec<u8>) {
    for x in xs {
        out.extend(x.clone());
    }
}
fn field(xs: &[u8], batch: &mut Batch) {
    for x in xs {
        batch.0.push(*x);
    }
}
";
        assert_eq!(messages(src).len(), 3);
    }

    #[test]
    fn the_real_cancelled_batch_is_indexed_as_a_delivery() {
        let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let batch_path = workspace.join("crates/kithara-download/src/batch.rs");
        let slots_path = workspace.join("crates/kithara-download/src/registry/slots.rs");
        let root = crate_root(&batch_path).expect("download crate");
        let index = index_package(&root);
        let batch_place = FilePlace::from_path(&batch_path, &workspace, &index);
        let slots_place = FilePlace::from_path(&slots_path, &workspace, &index);
        let key = batch_place.local(&[], "CancelledBatch");
        let batch = fs::read_to_string(&batch_path).expect("batch.rs");
        let slots = fs::read_to_string(&slots_path).expect("slots.rs");
        let proof = proof_paths(std::slice::from_ref(&slots_path), &workspace);
        assert!(
            proof.iter().any(|path| path.ends_with("batch.rs")),
            "a slots-only diagnostic still proves batch.rs: {proof:?}"
        );

        let together = judge(
            &slots_place,
            &[
                (batch_place.clone(), batch.as_str()),
                (slots_place.clone(), slots.as_str()),
            ],
            &slots,
        );
        assert!(
            together.is_empty(),
            "real slots loop stayed a collect: {together:?} key={key}"
        );

        let alone = judge(
            &slots_place,
            &[(slots_place.clone(), slots.as_str())],
            &slots,
        );
        assert!(
            !alone.is_empty(),
            "slots without batch.rs must not inherit CancelledBatch"
        );
        let mut delivering = HashSet::new();
        let mut stores = HashSet::new();
        let mut fields = HashMap::new();
        index_file(
            &syn::parse_file(&batch).expect("batch.rs parses"),
            &batch_place,
            &mut delivering,
            &mut stores,
            &mut fields,
        );
        assert!(
            delivering.contains(&key),
            "delivering={delivering:?} stores={stores:?} key={key}"
        );
        assert!(!delivering.contains("CancelledBatch"));
    }

    #[test]
    fn an_untyped_rebind_does_not_keep_the_outer_delivery() {
        let src = "\
struct Batch(Vec<u8>);
impl Batch {
    fn push(&mut self, entry: u8) {
        deliver(entry);
    }
}
fn deliver(_: u8) {}
fn f(out: &mut Batch, xs: &[u8]) {
    let mut out = Vec::new();
    for x in xs {
        out.push(*x);
    }
}
";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn a_different_path_does_not_share_delivery() {
        let src = "\
mod a {
    pub struct Batch;
    impl Batch {
        pub fn push(&mut self, entry: u8) {
            deliver(entry);
        }
    }
    pub fn deliver(_: u8) {}
    pub fn same(out: &mut Batch, xs: &[u8]) {
        for x in xs {
            out.push(*x);
        }
    }
}
mod b {
    pub struct Batch(Vec<u8>);
    impl Batch {
        pub fn push(&mut self, entry: u8) {
            self.0.push(entry);
        }
    }
    pub fn other(out: &mut Batch, xs: &[u8]) {
        for x in xs {
            out.push(*x);
        }
    }
}
fn uses_b(out: &mut b::Batch, xs: &[u8]) {
    for x in xs {
        out.push(*x);
    }
}
fn uses_a(out: &mut a::Batch, xs: &[u8]) {
    for x in xs {
        out.push(*x);
    }
}
";
        assert_eq!(messages(src).len(), 2);
    }

    #[test]
    fn a_nested_relative_path_does_not_inherit_root_delivery() {
        let src = "\
mod a {
    pub struct Batch;
    impl Batch {
        pub fn push(&mut self, entry: u8) {
            deliver(entry);
        }
    }
    pub fn deliver(_: u8) {}
}
mod b {
    pub mod a {
        pub struct Batch(Vec<u8>);
        impl Batch {
            pub fn push(&mut self, entry: u8) {
                self.0.push(entry);
            }
        }
    }
    pub fn nested(out: &mut a::Batch, xs: &[u8]) {
        for x in xs {
            out.push(*x);
        }
    }
    pub fn rooted(out: &mut crate::a::Batch, xs: &[u8]) {
        for x in xs {
            out.push(*x);
        }
    }
}
";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn a_function_call_in_the_filter_is_not_pure() {
        let src = "\
fn accept(value: &mut u8) -> bool {
    *value += 1;
    true
}
fn f(xs: &mut [u8]) {
    let mut out = Vec::new();
    for x in xs.iter_mut() {
        if accept(x) {
            out.push(*x);
        }
    }
}
";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn a_trait_delivery_does_not_exempt_an_inherent_vec_push() {
        let src = "\
type Batch = Vec<u8>;
trait Delivery { fn push(&mut self, value: u8); }
impl Delivery for Batch {
    fn push(&mut self, value: u8) { emit(value); }
}
fn emit(_: u8) {}
fn collect(out: &mut Batch, xs: &[u8]) {
    for x in xs { out.push(*x); }
}
";
        let found = check(src);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].severity, Severity::Deny);
        assert!(Baseline::default().diff(&found).has_failures());
        let explicit = src.replace("out.push(*x)", "Delivery::push(out, *x)");
        assert!(check(&explicit).is_empty());
    }

    #[test]
    fn a_storing_inherent_push_wins_over_trait_delivery_in_either_index_order() {
        let inherent = "\
impl Batch {
    fn push(&mut self, value: u8) { self.0.push(value); }
}
";
        let delivery = "\
impl Delivery for Batch {
    fn push(&mut self, value: u8) { emit(value); }
}
";
        for bodies in [[inherent, delivery], [delivery, inherent]] {
            let src = format!(
                "struct Batch(Vec<u8>);\n\
                 trait Delivery {{ fn push(&mut self, value: u8); }}\n\
                 fn emit(_: u8) {{}}\n{}{}\
                 fn collect(out: &mut Batch, xs: &[u8]) {{\n\
                     for x in xs {{ out.push(*x); }}\n\
                 }}\n",
                bodies[0], bodies[1],
            );
            assert_eq!(messages(&src).len(), 1);
        }
    }

    #[test]
    fn a_push_that_only_stores_into_self_stays_a_collect() {
        let src = "\
struct Wrap(Vec<u8>);
impl Wrap {
    fn push(&mut self, value: u8) {
        self.0.push(value);
    }
}
fn f(xs: &[u8], out: &mut Wrap) {
    for x in xs {
        out.push(*x);
    }
}
";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn filter_push_is_a_collect() {
        let src = "fn f(xs: &[u8]) {\n    let mut out = Vec::new();\n    for x in xs { if *x > 0 { out.push(*x); } }\n}\n";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn extend_of_a_path_is_a_collect() {
        let src = "fn f(xs: &[Vec<u8>], mut out: Vec<u8>) {\n    for x in xs { out.extend(x.clone()); }\n}\n";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn in_place_scale_is_not_a_sum() {
        let src = "fn f(samples: &mut [f32], gain: f32) {\n    for sample in samples.iter_mut() { *sample *= gain; }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn arithmetic_add_assign_is_not_a_collect() {
        let src = "fn f(xs: &[u32]) -> u32 {\n    let mut sum = 0;\n    for x in xs { sum += *x; }\n    sum\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn a_flag_write_is_not_a_collect() {
        let src = "fn f(xs: &[u8]) -> bool {\n    let mut found = false;\n    for x in xs { if *x == 0 { found = true; } }\n    found\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn an_extra_statement_is_not_a_pure_collect() {
        let src = "fn f(xs: &[u8]) {\n    let mut out = Vec::new();\n    for x in xs { out.push(*x); log(*x); }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn await_in_the_pushed_value_is_not_pure() {
        let src = "async fn f(xs: &[u8]) {\n    let mut out = Vec::new();\n    for x in xs { out.push(load(*x).await); }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn a_counted_repeat_is_not_a_collect() {
        let src = "fn f(encoded: &mut String, n: usize) {\n    for _ in 0..n { encoded.push_str(\"~2e\"); }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn if_let_remove_is_not_a_filter() {
        let src = "fn f(keys: &[u8], map: &mut std::collections::HashMap<u8, u8>, woken: &mut Vec<u8>) {\n    for key in keys { if let Some(entry) = map.remove(key) { woken.push(entry); } }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn an_insert_predicate_is_not_a_filter() {
        let src = "fn f(rows: &[String]) {\n    let mut known = std::collections::HashSet::new();\n    let mut out = Vec::new();\n    for row in rows { if known.insert(row.clone()) { out.push(row.clone()); } }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn is_empty_is_a_filter() {
        let src = "fn f(rows: &[String]) {\n    let mut out = Vec::new();\n    for row in rows { if row.is_empty() { out.push(row.clone()); } }\n}\n";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn a_latch_call_is_not_a_filter() {
        let src = "fn f(blocks: &[bool]) {\n    let mut changed = Vec::new();\n    for block in blocks { if block.shown() && block.latch() { changed.push(*block); } }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn an_entry_extend_is_not_a_path_collect() {
        let src = "fn f(map: &mut std::collections::BTreeMap<String, Vec<u8>>, items: Vec<(String, u8)>) {\n    for (key, value) in items { map.entry(key).or_default().push(value); }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn the_same_short_name_in_another_crate_does_not_share_delivery() {
        let alpha = FilePlace {
            crate_name: "alpha".to_string(),
            file_modules: Vec::new(),
            path_attributed: false,
        };
        let beta = FilePlace {
            crate_name: "beta".to_string(),
            file_modules: Vec::new(),
            path_attributed: false,
        };
        let delivering = "\
struct Batch;
impl Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
";
        let caller = "\
fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
        let out = judge(
            &beta,
            &[(alpha, delivering), (beta.clone(), caller)],
            caller,
        );
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_named_use_is_clean_only_when_the_impl_file_is_indexed() {
        let batch_place = FilePlace {
            crate_name: "demo".to_string(),
            file_modules: vec!["batch".to_string()],
            path_attributed: false,
        };
        let slots_place = FilePlace {
            crate_name: "demo".to_string(),
            file_modules: vec!["registry".to_string(), "slots".to_string()],
            path_attributed: false,
        };
        let batch = "\
pub struct Batch;
impl Batch {
    pub fn push(&mut self, entry: u8) { deliver(entry); }
}
pub fn deliver(_: u8) {}
";
        let slots = "\
use crate::batch::Batch;
fn cancel(items: &[u8], batch: &mut Batch) {
    for entry in items { batch.push(*entry); }
}
";
        let qualified = "\
fn cancel(items: &[u8], batch: &mut crate::batch::Batch) {
    for entry in items { batch.push(*entry); }
}
";
        let together = judge(
            &slots_place,
            &[(batch_place.clone(), batch), (slots_place.clone(), slots)],
            slots,
        );
        assert!(together.is_empty(), "{together:?}");
        let alone = judge(&slots_place, &[(slots_place.clone(), slots)], slots);
        assert_eq!(alone.len(), 1);
        let by_path = judge(
            &slots_place,
            &[(batch_place, batch), (slots_place.clone(), qualified)],
            qualified,
        );
        assert!(by_path.is_empty(), "{by_path:?}");
    }

    #[test]
    fn a_loop_bound_receiver_is_not_a_collect() {
        let src =
            "fn f(pairs: Vec<(Vec<u8>, u8)>) {\n    for (out, x) in pairs { out.push(x); }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn a_payload_that_reads_the_destination_is_not_a_collect() {
        let src = "fn f(xs: &[u8]) {\n    let mut out = Vec::new();\n    for x in xs { out.push(out.len() + *x); }\n}\n";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn an_if_let_chain_does_not_keep_the_outer_delivery() {
        let header = "\
struct Batch;
impl Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
";
        let chained = "\
fn f(out: &mut Batch, xs: &[u8], maybe: Option<Vec<u8>>) {
    if let Some(mut out) = maybe && true {
        for x in xs { out.push(*x); }
    } else {
        for x in xs { out.push(*x); }
    }
}
";
        let repeated = "\
fn g(out: &mut Batch, xs: &[u8], maybe: Option<Vec<u8>>) {
    while let Some(mut out) = maybe && true {
        for x in xs { out.push(*x); }
    }
}
";
        assert_eq!(messages(&format!("{header}{chained}")).len(), 1);
        assert_eq!(messages(&format!("{header}{repeated}")).len(), 1);
    }

    #[test]
    fn a_match_guard_push_does_not_keep_the_outer_delivery() {
        let src = "\
struct Batch;
impl Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
fn f(out: &mut Batch, xs: &[u8]) {
    match xs {
        _ if {
            let mut out = Vec::new();
            for y in xs { out.push(*y); }
            false
        } => {}
        _ => {}
    }
}
";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn a_library_delivery_does_not_cover_the_package_binary() {
        let workspace = temp_workspace("bin");
        let src = workspace.0.join("demo/src");
        fs::create_dir_all(&src).expect("temp crate");
        fs::write(
            workspace.0.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        let lib = "\
pub struct Batch;
impl Batch {
    pub fn push(&mut self, entry: u8) { deliver(entry); }
}
pub fn deliver(_: u8) {}
";
        let bin = "\
type Batch = Vec<u8>;
fn main() {}
fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
        let lib_path = src.join("lib.rs");
        let bin_path = src.join("main.rs");
        fs::write(&lib_path, lib).unwrap();
        fs::write(&bin_path, bin).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let bin_place = FilePlace::from_path(&bin_path, &workspace.0, &index);
        assert!(
            lib_place.crate_name.ends_with("::lib"),
            "{}",
            lib_place.crate_name
        );
        assert!(
            bin_place.crate_name.ends_with("::bin"),
            "{}",
            bin_place.crate_name
        );
        let out = judge(
            &bin_place,
            &[(lib_place, lib), (bin_place.clone(), bin)],
            bin,
        );
        assert_eq!(out.len(), 1, "{out:?}");
    }

    #[test]
    fn a_path_attribute_file_does_not_grant_its_filesystem_name() {
        let workspace = temp_workspace("path");
        let src = workspace.0.join("demo/src");
        fs::create_dir_all(&src).expect("temp crate");
        fs::write(
            workspace.0.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        let batch = "\
pub struct Batch;
impl Batch {
    pub fn push(&mut self, entry: u8) { deliver(entry); }
}
pub fn deliver(_: u8) {}
";
        let guessed = "\
#[path = \"batch.rs\"]
mod real;
fn f(xs: &[u8], out: &mut batch::Batch) {
    for x in xs { out.push(*x); }
}
";
        let conventional = "\
mod batch;
fn f(xs: &[u8], out: &mut batch::Batch) {
    for x in xs { out.push(*x); }
}
";
        let lib_path = src.join("lib.rs");
        let batch_path = src.join("batch.rs");
        fs::write(&batch_path, batch).unwrap();
        fs::write(&lib_path, guessed).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let batch_place = FilePlace::from_path(&batch_path, &workspace.0, &index);
        assert!(batch_place.path_attributed);
        let flagged = judge(
            &lib_place,
            &[(lib_place.clone(), guessed), (batch_place, batch)],
            guessed,
        );
        assert_eq!(flagged.len(), 1, "{flagged:?}");

        fs::write(&lib_path, conventional).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let batch_place = FilePlace::from_path(&batch_path, &workspace.0, &index);
        let clean = judge(
            &lib_place,
            &[(batch_place, batch), (lib_place.clone(), conventional)],
            conventional,
        );
        assert!(clean.is_empty(), "{clean:?}");
    }

    #[test]
    fn a_binary_module_does_not_inherit_the_library_inline_module() {
        for (root, target, worker_file) in [
            ("main.rs", "bin", "worker.rs"),
            ("bin/runner.rs", "bin::runner", "bin/worker/mod.rs"),
            ("bin/runner/main.rs", "bin::runner", "bin/runner/worker.rs"),
        ] {
            let workspace = temp_workspace("worker");
            let src = workspace.0.join("demo/src");
            fs::create_dir_all(&src).expect("temp crate");
            fs::write(
                workspace.0.join("demo/Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
            )
            .expect("manifest");
            let lib = "\
mod worker {
    pub struct Batch;
    impl Batch {
        pub fn push(&mut self, entry: u8) { deliver(entry); }
    }
    pub fn deliver(_: u8) {}
}
";
            let bin = "mod worker;\nfn main() {}\n";
            let worker = "\
type Batch = Vec<u8>;
pub fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
            let lib_path = src.join("lib.rs");
            let bin_path = src.join(root);
            let worker_path = src.join(worker_file);
            fs::create_dir_all(bin_path.parent().unwrap()).unwrap();
            fs::create_dir_all(worker_path.parent().unwrap()).unwrap();
            fs::write(&lib_path, lib).unwrap();
            fs::write(&bin_path, bin).unwrap();
            fs::write(&worker_path, worker).unwrap();
            let index = index_package(&workspace.0.join("demo"));
            let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
            let worker_place = FilePlace::from_path(&worker_path, &workspace.0, &index);
            assert!(
                worker_place.crate_name.ends_with(&format!("::{target}")),
                "{}",
                worker_place.crate_name
            );
            assert_eq!(worker_place.file_modules, ["worker"]);
            let out = judge(
                &worker_place,
                &[(lib_place, lib), (worker_place.clone(), worker)],
                worker,
            );
            assert_eq!(out.len(), 1, "{out:?}");
            let delivery = "\
struct Batch;
impl Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
            let clean = judge(&worker_place, &[(worker_place.clone(), delivery)], delivery);
            assert!(clean.is_empty(), "{clean:?}");
        }
    }

    #[test]
    fn ambiguous_module_descendants_do_not_keep_the_first_target() {
        let workspace = temp_workspace("shared-descendants");
        let src = workspace.0.join("demo/src");
        fs::create_dir_all(src.join("shared")).expect("temp crate");
        fs::write(
            workspace.0.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        let lib = "\
mod shared;
mod separate;
mod batch {
    pub struct Batch;
    impl Batch {
        pub fn push(&mut self, entry: u8) { deliver(entry); }
    }
    fn deliver(_: u8) {}
}
";
        let bin = "\
mod shared;
mod batch { pub type Batch = Vec<u8>; }
fn main() {}
";
        let worker = "\
use crate::batch::Batch;
pub fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
        let lib_path = src.join("lib.rs");
        let bin_path = src.join("main.rs");
        let worker_path = src.join("shared/worker.rs");
        let separate_path = src.join("separate.rs");
        fs::write(&lib_path, lib).unwrap();
        fs::write(&bin_path, bin).unwrap();
        fs::write(src.join("shared.rs"), "pub mod worker;\n").unwrap();
        fs::write(&worker_path, worker).unwrap();
        fs::write(&separate_path, worker).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let worker_place = FilePlace::from_path(&worker_path, &workspace.0, &index);
        let separate_place = FilePlace::from_path(&separate_path, &workspace.0, &index);
        let indexed = [(lib_place, lib), (worker_place.clone(), worker)];
        let flagged = judge(&worker_place, &indexed, worker);
        assert_eq!(flagged.len(), 1, "{flagged:?}");
        assert!(worker_place.path_attributed);
        assert!(!separate_place.path_attributed);
        assert!(judge(&separate_place, &indexed, worker).is_empty());

        fs::write(&bin_path, "fn main() {}\n").unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let worker_place = FilePlace::from_path(&worker_path, &workspace.0, &index);
        let clean = judge(
            &worker_place,
            &[(lib_place, lib), (worker_place.clone(), worker)],
            worker,
        );
        assert!(!worker_place.path_attributed);
        assert!(clean.is_empty(), "{clean:?}");
    }

    #[test]
    fn inline_path_directory_does_not_claim_a_conventional_decoy() {
        let workspace = temp_workspace("inline-path");
        let src = workspace.0.join("demo/src");
        fs::create_dir_all(src.join("alternate")).expect("temp crate");
        fs::create_dir_all(src.join("outer")).expect("decoy directory");
        fs::write(
            workspace.0.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        let lib = "\
#[path = \"alternate\"]
mod outer { pub mod batch; }
fn f(xs: &[u8], out: &mut outer::batch::Batch) {
    for x in xs { out.push(*x); }
}
";
        let delivery = "\
pub struct Batch;
impl Batch {
    pub fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
";
        let actual = "pub type Batch = Vec<u8>;\n";
        let lib_path = src.join("lib.rs");
        let actual_path = src.join("alternate/batch.rs");
        let decoy_path = src.join("outer/batch.rs");
        fs::write(&lib_path, lib).unwrap();
        fs::write(&actual_path, actual).unwrap();
        fs::write(&decoy_path, delivery).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let actual_place = FilePlace::from_path(&actual_path, &workspace.0, &index);
        let decoy_place = FilePlace::from_path(&decoy_path, &workspace.0, &index);
        let flagged = judge(
            &lib_place,
            &[
                (lib_place.clone(), lib),
                (actual_place, actual),
                (decoy_place, delivery),
            ],
            lib,
        );
        assert_eq!(flagged.len(), 1, "{flagged:?}");

        fs::write(&actual_path, delivery).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let actual_place = FilePlace::from_path(&actual_path, &workspace.0, &index);
        let decoy_place = FilePlace::from_path(&decoy_path, &workspace.0, &index);
        assert!(!actual_place.path_attributed);
        assert!(decoy_place.path_attributed);
        let clean = judge(
            &lib_place,
            &[(lib_place.clone(), lib), (actual_place, delivery)],
            lib,
        );
        assert!(clean.is_empty(), "{clean:?}");
    }

    #[test]
    fn a_nested_path_attribute_does_not_grant_the_module_directory_name() {
        let workspace = temp_workspace("nested-path");
        let src = workspace.0.join("demo/src");
        fs::create_dir_all(src.join("outer")).expect("temp crate");
        fs::write(
            workspace.0.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        let lib = "\
mod outer {
    #[path = \"batch.rs\"]
    mod real;
}
fn f(xs: &[u8], out: &mut outer::batch::Batch) {
    for x in xs { out.push(*x); }
}
";
        let batch = "\
pub struct Batch;
impl Batch {
    pub fn push(&mut self, entry: u8) { deliver(entry); }
}
pub fn deliver(_: u8) {}
";
        let lib_path = src.join("lib.rs");
        let nested = src.join("outer/batch.rs");
        let decoy = src.join("batch.rs");
        fs::write(&lib_path, lib).unwrap();
        fs::write(&nested, batch).unwrap();
        fs::write(&decoy, "fn decoy() {}\n").unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let nested_place = FilePlace::from_path(&nested, &workspace.0, &index);
        let decoy_place = FilePlace::from_path(&decoy, &workspace.0, &index);
        assert!(
            nested_place.path_attributed,
            "nested target stays unresolved"
        );
        assert!(
            decoy_place.path_attributed,
            "the file next to lib.rs is not the nested target"
        );
        let out = judge(
            &lib_place,
            &[(lib_place.clone(), lib), (nested_place, batch)],
            lib,
        );
        assert_eq!(out.len(), 1, "{out:?}");
    }

    #[test]
    fn a_nested_mod_file_keeps_the_declared_path() {
        let workspace = temp_workspace("nested-mod");
        let src = workspace.0.join("demo/src");
        fs::create_dir_all(src.join("outer")).expect("temp crate");
        fs::write(
            workspace.0.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .expect("manifest");
        let lib = "\
mod outer {
    mod batch;
}
fn f(xs: &[u8], out: &mut outer::batch::Batch) {
    for x in xs { out.push(*x); }
}
";
        let batch = "\
pub struct Batch;
impl Batch {
    pub fn push(&mut self, entry: u8) { deliver(entry); }
}
pub fn deliver(_: u8) {}
";
        let lib_path = src.join("lib.rs");
        let nested = src.join("outer/batch.rs");
        fs::write(&lib_path, lib).unwrap();
        fs::write(&nested, batch).unwrap();
        let index = index_package(&workspace.0.join("demo"));
        let lib_place = FilePlace::from_path(&lib_path, &workspace.0, &index);
        let nested_place = FilePlace::from_path(&nested, &workspace.0, &index);
        assert!(!nested_place.path_attributed);
        assert_eq!(nested_place.file_modules, ["outer", "batch"]);
        let out = judge(
            &lib_place,
            &[(lib_place.clone(), lib), (nested_place, batch)],
            lib,
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_glob_imported_name_does_not_inherit_a_local_delivery() {
        let src = "\
mod prelude {
    pub type Batch = Vec<u8>;
}
use prelude::*;
trait Push {
    fn push(&mut self, entry: u8);
}
impl Push for Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
        assert_eq!(messages(src).len(), 1);
    }

    #[test]
    fn a_local_type_still_wins_over_a_glob() {
        let src = "\
mod prelude {
    pub type Other = u8;
}
use prelude::*;
struct Batch;
impl Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
fn f(xs: &[u8], out: &mut Batch) {
    for x in xs { out.push(*x); }
}
";
        assert!(messages(src).is_empty());
    }

    #[test]
    fn a_shadowed_vec_does_not_inherit_an_outer_delivery() {
        let header = "\
struct Batch;
impl Batch {
    fn push(&mut self, entry: u8) { deliver(entry); }
}
fn deliver(_: u8) {}
";
        let cases = [
            "fn f(out: &mut Batch, xs: &[u8]) {\n    for out in [Vec::<u8>::new()] {\n        for x in xs { out.push(*x); }\n    }\n}\n",
            "fn f(out: &mut Batch, xs: &[u8]) {\n    let _ = |out: Vec<u8>| { for x in xs { out.push(x); } };\n}\n",
            "fn f(out: &mut Batch, xs: &[u8]) {\n    if let out = Vec::<u8>::new() {\n        for x in xs { out.push(*x); }\n    }\n}\n",
            "fn f(out: &mut Batch, xs: &[u8]) {\n    match Vec::<u8>::new() {\n        out => { for x in xs { out.push(*x); } }\n    }\n}\n",
        ];
        for case in cases {
            let src = format!("{header}{case}");
            assert_eq!(messages(&src).len(), 1, "{src}");
        }
    }

    #[test]
    fn a_dedup_against_the_destination_is_not_a_filter() {
        let src = "fn f(slots: &[u8]) {\n    let mut basis = Vec::new();\n    for slot in slots { if !basis.iter().any(|named| named == slot) { basis.push(*slot); } }\n}\n";
        assert!(messages(src).is_empty());
    }
}
