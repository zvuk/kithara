use anyhow::Result;
use kithara_devtools_ratchet::{suppress::Suppressions, violation::Violation, walker::relative_to};
use syn::{
    BinOp, Block, Expr, ExprBinary, ExprCall, ExprField, ExprMethodCall, Pat, Stmt,
    spanned::Spanned,
    visit::{self, Visit},
};

use crate::checks::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "pure_collect_loop";

    pub(super) const EXPLANATION: &str = "\
A `for` body that only calls an absolute standard-library collection function \
(`::std::vec::Vec::push`, `::std::string::String::push` or `push_str`, including \
the `::alloc` spellings) with a mutable destination borrow is a collection loop. \
Use `map`/`collect` or `extend`; a single pure predicate can become `filter`. \
This AST contract requires the explicit function path: method syntax, imported \
short names, aliases, custom receivers, trait calls and `extend` stay outside \
Deny. The restored accumulator checks report their imperative shapes at Warn. \
No receiver type, method body or delivery effect is inferred. A loop-bound \
destination, destination reads in the payload, mutation, early exits, counted \
repeats and `if let` are outside this shape. This check is read-only and runs \
in full idiom scans, not `just lint fast` or `just lint gate`.";
}

pub(crate) struct PureCollectLoop;

impl Check<crate::config::IdiomsConfig> for PureCollectLoop {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let mut violations = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(source) = ctx.scan.source(path) else {
                continue;
            };
            let Ok(file) = ctx.scan.parse_file(path) else {
                continue;
            };
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");
            CollectVisitor {
                rel: &rel,
                suppress: &Suppressions::parse(&source),
                out: &mut violations,
            }
            .visit_file(&file);
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

struct CollectVisitor<'a> {
    suppress: &'a Suppressions,
    out: &'a mut Vec<Violation>,
    rel: &'a str,
}

impl Visit<'_> for CollectVisitor<'_> {
    fn visit_expr_for_loop(&mut self, expr: &syn::ExprForLoop) {
        if !effectful(&expr.expr)
            && let Some(message) = pure_collect_body(&expr.pat, &expr.body)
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
        visit::visit_expr_for_loop(self, expr);
    }
}

fn pure_collect_body(pat: &Pat, body: &Block) -> Option<&'static str> {
    let idents = pat_idents(pat);
    if idents.is_empty() {
        return None;
    }
    let [Stmt::Expr(expr, _)] = body.stmts.as_slice() else {
        return None;
    };
    let (call, condition) = match expr {
        Expr::Call(call) => (call, None),
        Expr::If(filter) if filter.else_branch.is_none() => {
            let [Stmt::Expr(Expr::Call(call), _)] = filter.then_branch.stmts.as_slice() else {
                return None;
            };
            (call, Some(filter.cond.as_ref()))
        }
        _ => return None,
    };
    let (receiver, payload) = collect_call(call)?;
    if receiver.first().is_some_and(|root| idents.contains(root))
        || mentions_receiver(payload, &receiver)
        || !expr_uses(payload, &idents)
    {
        return None;
    }
    if let Some(condition) = condition {
        if !pure_filter(condition, &idents, &receiver) {
            return None;
        }
        Some("loop body only filters into a collection; use `filter`/`map`/`collect`")
    } else {
        Some("loop body only fills a collection; use `map`/`collect` or `extend`")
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

/// The function path supplies the target; the receiver never supplies proof.
fn collect_call(call: &ExprCall) -> Option<(Vec<String>, &Expr)> {
    let Expr::Path(target) = call.func.as_ref() else {
        return None;
    };
    if target.qself.is_some() || target.path.leading_colon.is_none() || call.args.len() != 2 {
        return None;
    }
    let segments: Vec<_> = target.path.segments.iter().collect();
    let [root, module, ty, method] = segments.as_slice() else {
        return None;
    };
    if !matches!(root.ident.to_string().as_str(), "std" | "alloc")
        || !matches!(root.arguments, syn::PathArguments::None)
        || !matches!(module.arguments, syn::PathArguments::None)
        || !matches!(ty.arguments, syn::PathArguments::None)
        || !matches!(method.arguments, syn::PathArguments::None)
        || !matches!(
            (
                module.ident.to_string().as_str(),
                ty.ident.to_string().as_str(),
                method.ident.to_string().as_str()
            ),
            ("vec", "Vec", "push") | ("string", "String", "push" | "push_str")
        )
    {
        return None;
    }
    let Expr::Reference(destination) = &call.args[0] else {
        return None;
    };
    if destination.mutability.is_none() || effectful(&call.args[1]) {
        return None;
    }
    let receiver = access_chain(&destination.expr)?;
    Some((receiver, &call.args[1]))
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
        fn visit_expr_call(&mut self, _: &ExprCall) {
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

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
