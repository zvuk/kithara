use proc_macro2::TokenStream;
use quote::ToTokens;
use syn::{
    Attribute, Block, Expr, ExprCall, ExprMacro, File, Ident, Item, ItemFn, Local, Pat, Stmt,
    Token, parse::Parser as _, punctuated::Punctuated, visit::Visit,
};

/// Normalize a Markdown Rust fence body by removing hidden rustdoc `# ` lines.
pub(crate) fn strip_rustdoc_hashes(body: &str) -> String {
    body.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed == "#" {
                ""
            } else if let Some(rest) = trimmed.strip_prefix("# ") {
                rest
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Inspect a non-ignored Rust code fence and return a rejection reason when the
/// fence is empty, syntactically invalid, tautological, declares an empty
/// function, or defines a runnable example that never executes its helper.
pub(crate) fn rust_fence_issue(body: &str, info: &str) -> Option<&'static str> {
    let is_compile_fail = has_fence_token(info, "compile_fail");
    let is_no_run = has_fence_token(info, "no_run");
    let stripped = strip_rustdoc_hashes(body);

    if !has_non_use_code_line(&stripped) {
        return Some("Rust example contains no executable code");
    }
    if is_compile_fail {
        return None;
    }

    let Some(stmts) = parse_fence_stmts(&stripped) else {
        return Some("Rust example does not parse as valid Rust syntax");
    };
    if contains_tautology(&stmts) {
        return Some("Rust example relies on a tautological assertion");
    }
    if contains_empty_fn(&stmts) {
        return Some("Rust example declares an empty function");
    }
    if !has_nontrivial_execution(&stmts, is_no_run) {
        return Some("Rust example does not execute meaningful behavior");
    }
    if !is_no_run && has_unreferenced_top_level_helper(&stmts) {
        return Some("runnable Rust example declares an uncalled helper function");
    }
    None
}

pub(crate) fn has_fence_token(info: &str, expected: &str) -> bool {
    info.split(|ch: char| ch == ',' || ch.is_whitespace())
        .any(|tok| tok == expected)
}

fn has_non_use_code_line(stripped: &str) -> bool {
    stripped.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && !trimmed.starts_with("//")
            && !trimmed.starts_with("use ")
            && !trimmed.starts_with("extern crate ")
    })
}

fn parse_fence_stmts(stripped: &str) -> Option<Vec<Stmt>> {
    let wrapped = format!("fn __kithara_doctest() {{\n{stripped}\n}}");
    if let Ok(item_fn) = syn::parse_str::<ItemFn>(&wrapped) {
        return Some(item_fn.block.stmts);
    }
    syn::parse_file(stripped)
        .ok()
        .map(|file: File| file.items.into_iter().map(Stmt::Item).collect())
}

fn contains_tautology(stmts: &[Stmt]) -> bool {
    let mut visitor = TautologyVisitor { found: false };
    for stmt in stmts {
        visitor.visit_stmt(stmt);
    }
    visitor.found
}

struct TautologyVisitor {
    found: bool,
}

impl<'ast> Visit<'ast> for TautologyVisitor {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.found {
            return;
        }
        if macro_is_tautology(mac) {
            self.found = true;
            return;
        }
        syn::visit::visit_macro(self, mac);
    }
}

fn macro_is_tautology(mac: &syn::Macro) -> bool {
    let Some(ident) = mac.path.segments.last().map(|seg| seg.ident.to_string()) else {
        return false;
    };
    match ident.as_str() {
        "assert" | "debug_assert" => {
            let args = split_top_level_args(mac.tokens.clone());
            let Some(first) = args.first() else {
                return false;
            };
            expr_tokens_are_tautology(first.clone())
        }
        "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => {
            let args = split_top_level_args(mac.tokens.clone());
            args.len() >= 2 && normalized_tokens(&args[0]) == normalized_tokens(&args[1])
        }
        _ => false,
    }
}

fn expr_tokens_are_tautology(tokens: TokenStream) -> bool {
    let Ok(expr) = syn::parse2::<Expr>(tokens) else {
        return false;
    };
    match expr {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Bool(lit_bool),
            ..
        }) => lit_bool.value,
        Expr::Macro(ExprMacro { mac, .. }) if mac.path.is_ident("matches") => {
            let args = split_top_level_args(mac.tokens);
            args.len() >= 2 && normalized_tokens(&args[0]) == normalized_tokens(&args[1])
        }
        _ => false,
    }
}

fn split_top_level_args(tokens: TokenStream) -> Vec<TokenStream> {
    let mut out = Vec::new();
    let mut current = TokenStream::new();
    for tree in tokens {
        if matches!(&tree, proc_macro2::TokenTree::Punct(p) if p.as_char() == ',') {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else {
            current.extend(std::iter::once(tree));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn normalized_tokens(tokens: &TokenStream) -> String {
    tokens
        .to_token_stream()
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn contains_empty_fn(stmts: &[Stmt]) -> bool {
    let mut visitor = EmptyFnVisitor { found: false };
    for stmt in stmts {
        visitor.visit_stmt(stmt);
    }
    visitor.found
}

struct EmptyFnVisitor {
    found: bool,
}

impl<'ast> Visit<'ast> for EmptyFnVisitor {
    fn visit_item_fn(&mut self, item_fn: &'ast ItemFn) {
        if item_fn.block.stmts.is_empty() {
            self.found = true;
            return;
        }
        syn::visit::visit_item_fn(self, item_fn);
    }
}

fn has_nontrivial_execution(stmts: &[Stmt], is_no_run: bool) -> bool {
    let mut top_level_exec = false;
    let mut entry_fn_exec = false;
    let mut no_run_fn_exec = false;
    for stmt in stmts {
        match stmt {
            Stmt::Item(Item::Fn(item_fn)) => {
                let body_nontrivial = block_has_executable_stmt(&item_fn.block);
                if is_entry_fn(item_fn) {
                    if !body_nontrivial {
                        return false;
                    }
                    entry_fn_exec = true;
                } else if is_no_run && body_nontrivial {
                    no_run_fn_exec = true;
                }
            }
            Stmt::Item(_) => {}
            other => {
                if stmt_has_executable_work(other) {
                    top_level_exec = true;
                }
            }
        }
    }
    top_level_exec || entry_fn_exec || (is_no_run && no_run_fn_exec)
}

fn block_has_executable_stmt(block: &Block) -> bool {
    block.stmts.iter().any(stmt_has_executable_work)
}

fn stmt_has_executable_work(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Local(local) => local_has_work(local),
        Stmt::Expr(expr, _) => expr_has_work(expr),
        Stmt::Macro(stmt_macro) => !macro_is_tautology(&stmt_macro.mac),
        Stmt::Item(_) => false,
    }
}

fn local_has_work(local: &Local) -> bool {
    let Some(init) = &local.init else {
        return false;
    };
    if matches!(&local.pat, Pat::Wild(_)) {
        return expr_has_call_or_macro(&init.expr);
    }
    expr_has_work(&init.expr)
}

fn expr_has_work(expr: &Expr) -> bool {
    !matches!(expr, Expr::Path(_) | Expr::Lit(_)) && !is_tautological_expr(expr)
}

fn is_tautological_expr(expr: &Expr) -> bool {
    matches!(expr, Expr::Macro(ExprMacro { mac, .. }) if macro_is_tautology(mac))
}

fn expr_has_call_or_macro(expr: &Expr) -> bool {
    let mut visitor = CallOrMacroVisitor { found: false };
    visitor.visit_expr(expr);
    visitor.found
}

struct CallOrMacroVisitor {
    found: bool,
}

impl<'ast> Visit<'ast> for CallOrMacroVisitor {
    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        self.found = true;
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.found = true;
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
        if !macro_is_tautology(&node.mac) {
            self.found = true;
        }
        syn::visit::visit_expr_macro(self, node);
    }
}

fn has_unreferenced_top_level_helper(stmts: &[Stmt]) -> bool {
    let helpers: Vec<(usize, &Ident)> = stmts
        .iter()
        .enumerate()
        .filter_map(|(idx, stmt)| match stmt {
            Stmt::Item(Item::Fn(item_fn)) if !is_entry_fn(item_fn) => {
                Some((idx, &item_fn.sig.ident))
            }
            _ => None,
        })
        .collect();

    for (idx, ident) in helpers {
        let mut referenced_elsewhere = false;
        for (other_idx, stmt) in stmts.iter().enumerate() {
            if other_idx == idx {
                continue;
            }
            if stmt_references_ident(stmt, ident) {
                referenced_elsewhere = true;
                break;
            }
        }
        if !referenced_elsewhere {
            return true;
        }
    }
    false
}

fn is_entry_fn(item_fn: &ItemFn) -> bool {
    item_fn.sig.ident == "main" || item_fn.attrs.iter().any(is_entry_attr)
}

fn is_entry_attr(attr: &Attribute) -> bool {
    let Some(last) = attr.path().segments.last() else {
        return false;
    };
    matches!(
        last.ident.to_string().as_str(),
        "test" | "wasm_bindgen_test" | "main"
    )
}

fn stmt_references_ident(stmt: &Stmt, needle: &Ident) -> bool {
    let mut visitor = IdentSearchVisitor {
        needle,
        found: false,
    };
    visitor.visit_stmt(stmt);
    visitor.found
}

struct IdentSearchVisitor<'a> {
    needle: &'a Ident,
    found: bool,
}

impl<'ast> Visit<'ast> for IdentSearchVisitor<'_> {
    fn visit_ident(&mut self, ident: &'ast Ident) {
        if ident == self.needle {
            self.found = true;
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if !self.found && tokens_contain_ident_str(mac.tokens.clone(), &self.needle.to_string()) {
            self.found = true;
        }
        syn::visit::visit_macro(self, mac);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if !self.found
            && let syn::Meta::List(list) = &attr.meta
            && tokens_contain_ident_str(list.tokens.clone(), &self.needle.to_string())
        {
            self.found = true;
        }
        syn::visit::visit_attribute(self, attr);
    }
}

fn tokens_contain_ident_str(tokens: TokenStream, needle: &str) -> bool {
    tokens.into_iter().any(|tree| match tree {
        proc_macro2::TokenTree::Ident(ident) => ident == needle,
        proc_macro2::TokenTree::Group(group) => tokens_contain_ident_str(group.stream(), needle),
        _ => false,
    })
}

pub(crate) fn attr_selects_doctest(attr: &Attribute) -> bool {
    let syn::Meta::List(list) = &attr.meta else {
        return false;
    };
    if !attr.path().is_ident("cfg") {
        return false;
    }
    syn::parse2::<syn::Meta>(list.tokens.clone()).is_ok_and(|meta| meta_selects_doctest(&meta))
}

fn meta_selects_doctest(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("doctest"),
        syn::Meta::List(list) if list.path.is_ident("all") => {
            Punctuated::<syn::Meta, Token![,]>::parse_terminated
                .parse2(list.tokens.clone())
                .is_ok_and(|nested| nested.iter().any(meta_selects_doctest))
        }
        syn::Meta::List(_) | syn::Meta::NameValue(_) => false,
    }
}
