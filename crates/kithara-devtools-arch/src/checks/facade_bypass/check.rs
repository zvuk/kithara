use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use kithara_devtools_context::common::scope::package_for_path;
use kithara_devtools_ratchet::{
    ScanPolicy,
    violation::Violation,
    walker::{relative_to, walk_rs_files},
};
use proc_macro2::{Group, Ident, Spacing, TokenStream, TokenTree};
use syn::{
    File, Item, ItemExternCrate, ItemMod, ItemUse, Path as SynPath, UseTree, Visibility,
    ext::IdentExt as _,
    parse::{ParseStream, Parser, discouraged::Speculative as _},
    visit::{self, Visit},
};

use super::consts;
use crate::checks::{Check, Context};

pub(crate) struct FacadeBypass;

impl Check<crate::config::ArchConfig> for FacadeBypass {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::Unfiltered
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let exports = load_facade_exports(ctx.workspace_root)?;
        if exports.is_empty() {
            return Ok(Vec::new());
        }

        let tests_root = ctx.workspace_root.join(consts::TESTS_DIR);
        let mut violations = Vec::new();
        for path in walk_rs_files(&tests_root)? {
            if skip_source(&path) {
                continue;
            }
            let rel = relative_to(ctx.workspace_root, &path)
                .to_string_lossy()
                .replace('\\', "/");
            if !ctx.scope.key_in_scope(&rel) {
                continue;
            }
            if package_for_path(ctx.metadata, &path)
                .is_some_and(|package| is_infra_crate(package.name.as_str()))
            {
                continue;
            }
            let file = ctx
                .parsed_file(&path)
                .with_context(|| format!("parse {rel}"))?;
            for hit in bypass_hits(&file, &exports) {
                violations.push(
                    Violation::deny(
                        consts::ID,
                        format!("{rel}:{}:{}", hit.line, hit.crate_ident),
                        format!(
                            "integration test imports `{}` directly; use `{}`",
                            hit.crate_ident, hit.facade_path
                        ),
                    )
                    .with_explanation(consts::EXPLANATION.into()),
                );
            }
        }
        violations.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(violations)
    }
}

pub(super) struct BypassHit {
    pub(super) crate_ident: String,
    pub(super) facade_path: String,
    pub(super) line: usize,
}

fn is_infra_crate(name: &str) -> bool {
    name == "kithara-integration-tests"
        || name.starts_with("kithara-test-")
        || name.starts_with("kithara-fixture-")
}

fn skip_source(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "target")
}

fn is_kithara_crate(ident: &str) -> bool {
    ident.starts_with("kithara_")
}

fn is_public(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn load_facade_exports(workspace_root: &Path) -> Result<BTreeMap<String, String>> {
    let src = workspace_root.join(consts::FACADE_SRC);
    let lib = src.join("lib.rs");
    if !lib.is_file() {
        anyhow::bail!("facade source missing: {}", lib.display());
    }
    let mut exports = BTreeMap::new();
    collect_module_exports(&src, &lib, "", &mut exports)?;
    Ok(exports)
}

fn collect_module_exports(
    src_dir: &Path,
    file_path: &Path,
    parent: &str,
    exports: &mut BTreeMap<String, String>,
) -> Result<()> {
    let source = fs::read_to_string(file_path)
        .with_context(|| format!("read facade source {}", file_path.display()))?;
    let file = syn::parse_file(&source)
        .with_context(|| format!("parse facade source {}", file_path.display()))?;
    if !parent.is_empty() {
        record_globs(&file.items, parent, exports);
    }
    collect_items(&file.items, src_dir, file_path, parent, exports)
}

pub(super) fn collect_items(
    items: &[Item],
    src_dir: &Path,
    file_path: &Path,
    parent: &str,
    exports: &mut BTreeMap<String, String>,
) -> Result<()> {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        if !is_public(&module.vis) {
            continue;
        }
        let name = module.ident.to_string();
        let facade_mod = join_mod(parent, &name);
        if let Some((_, nested)) = &module.content {
            record_globs(nested, &facade_mod, exports);
            collect_items(nested, src_dir, file_path, &facade_mod, exports)?;
            continue;
        }
        if let Some(child) = module_file(src_dir, file_path, module) {
            let child_dir = child.parent().unwrap_or(src_dir);
            collect_module_exports(child_dir, &child, &facade_mod, exports)?;
        }
    }
    Ok(())
}

fn join_mod(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}::{name}")
    }
}

fn module_file(src_dir: &Path, file_path: &Path, module: &ItemMod) -> Option<PathBuf> {
    let name = module.ident.to_string();
    let base = if file_path.file_name().and_then(|file| file.to_str()) == Some("lib.rs")
        || file_path.file_name().and_then(|file| file.to_str()) == Some("mod.rs")
    {
        file_path.parent().unwrap_or(src_dir).to_path_buf()
    } else {
        file_path.with_extension("")
    };
    let sibling = base.join(format!("{name}.rs"));
    if sibling.is_file() {
        return Some(sibling);
    }
    let nested = base.join(&name).join("mod.rs");
    nested.is_file().then_some(nested)
}

fn record_globs(items: &[Item], facade_mod: &str, exports: &mut BTreeMap<String, String>) {
    for item in items {
        let Item::Use(item_use) = item else {
            continue;
        };
        if !is_public(&item_use.vis) {
            continue;
        }
        for crate_ident in glob_crates(&item_use.tree) {
            record_export(exports, crate_ident, facade_mod);
        }
    }
}

fn glob_crates(tree: &UseTree) -> Vec<String> {
    match tree {
        UseTree::Path(path) if is_kithara_crate(&path.ident.unraw().to_string()) => {
            matches!(path.tree.as_ref(), UseTree::Glob(_))
                .then(|| path.ident.unraw().to_string())
                .into_iter()
                .collect()
        }
        UseTree::Group(group) => group.items.iter().flat_map(glob_crates).collect(),
        _ => Vec::new(),
    }
}

fn record_export(exports: &mut BTreeMap<String, String>, crate_ident: String, facade_mod: &str) {
    match exports.get(&crate_ident) {
        Some(existing) if module_owns_crate(existing, &crate_ident) => {}
        _ if module_owns_crate(facade_mod, &crate_ident) || !exports.contains_key(&crate_ident) => {
            exports.insert(crate_ident, facade_mod.to_owned());
        }
        _ => {}
    }
}

fn module_owns_crate(facade_mod: &str, crate_ident: &str) -> bool {
    facade_mod.rsplit("::").next() == crate_ident.strip_prefix("kithara_")
}

pub(super) fn bypass_hits(file: &File, exports: &BTreeMap<String, String>) -> Vec<BypassHit> {
    let mut visitor = BypassVisitor {
        exports,
        seen: BTreeSet::new(),
        hits: Vec::new(),
    };
    visitor.visit_file(file);
    visitor.hits
}

struct BypassVisitor<'exports> {
    exports: &'exports BTreeMap<String, String>,
    seen: BTreeSet<(usize, String)>,
    hits: Vec<BypassHit>,
}

impl BypassVisitor<'_> {
    fn flag(&mut self, line: usize, crate_ident: String) {
        let Some(module) = self.exports.get(&crate_ident) else {
            return;
        };
        if !self.seen.insert((line, crate_ident.clone())) {
            return;
        }
        self.hits.push(BypassHit {
            crate_ident,
            facade_path: format!("kithara::{module}"),
            line,
        });
    }

    fn scan_macro_rules(&mut self, stream: TokenStream) {
        let tokens: Vec<_> = stream.into_iter().collect();
        let mut tail = tokens.as_slice();
        while let [
            TokenTree::Group(_),
            TokenTree::Punct(equal),
            TokenTree::Punct(arrow),
            TokenTree::Group(transcriber),
            rest @ ..,
        ] = tail
        {
            if equal.as_char() != '=' || arrow.as_char() != '>' {
                break;
            }
            self.scan_macro_tokens(transcriber.stream());
            if let [TokenTree::Punct(separator), rest @ ..] = rest
                && separator.as_char() == ';'
            {
                tail = rest;
            } else {
                break;
            }
        }
    }

    /// Macro grammars mix Rust expressions, types, and token fragments.
    fn scan_macro_syntax(&mut self, input: ParseStream<'_>) -> bool {
        let fork = input.fork();
        if let Ok(item) = fork.parse::<Item>()
            && !matches!(&item, Item::Verbatim(_))
        {
            input.advance_to(&fork);
            self.visit_item(&item);
            return true;
        }
        let fork = input.fork();
        if let Ok(expr) = fork.parse::<syn::Expr>() {
            input.advance_to(&fork);
            self.visit_expr(&expr);
            return true;
        }
        let fork = input.fork();
        if let Ok(path) = fork.parse::<syn::TypePath>() {
            input.advance_to(&fork);
            self.visit_type_path(&path);
            return true;
        }
        let fork = input.fork();
        let Ok(path): syn::Result<syn::ExprPath> = fork.parse() else {
            return false;
        };
        input.advance_to(&fork);
        self.visit_expr_path(&path);
        true
    }

    fn scan_macro_tokens(&mut self, stream: TokenStream) {
        let parser = |input: ParseStream<'_>| {
            while !input.is_empty() {
                if self.scan_macro_syntax(input) {
                    continue;
                }
                if let TokenTree::Group(group) = input.parse::<TokenTree>()? {
                    self.scan_macro_tokens(group.stream());
                }
            }
            Ok(())
        };
        parser
            .parse2(literal_macro_tokens(stream))
            .expect("invariant: macro token scan consumes every token tree");
    }

    fn scan_use(&mut self, tree: &UseTree, prefix_len: usize) {
        match tree {
            UseTree::Path(path) => {
                let ident = path.ident.unraw().to_string();
                if prefix_len == 0 && is_kithara_crate(&ident) {
                    self.flag(path.ident.span().start().line, ident);
                } else {
                    self.scan_use(&path.tree, prefix_len + 1);
                }
            }
            UseTree::Name(name) => {
                let ident = name.ident.unraw().to_string();
                if prefix_len == 0 && is_kithara_crate(&ident) {
                    self.flag(name.ident.span().start().line, ident);
                }
            }
            UseTree::Rename(rename) => {
                let ident = rename.ident.unraw().to_string();
                if prefix_len == 0 && is_kithara_crate(&ident) {
                    self.flag(rename.ident.span().start().line, ident);
                }
            }
            UseTree::Glob(_) => {}
            UseTree::Group(group) => {
                for item in &group.items {
                    self.scan_use(item, prefix_len);
                }
            }
        }
    }

    fn visit_qself_path<'ast>(&mut self, qself: &'ast syn::QSelf, path: &'ast SynPath) {
        self.visit_qself(qself);
        if qself.position > 1
            && let Some(first) = path.segments.first()
        {
            let ident = first.ident.unraw().to_string();
            if is_kithara_crate(&ident) {
                self.flag(first.ident.span().start().line, ident);
            }
        }
        for segment in &path.segments {
            self.visit_path_arguments(&segment.arguments);
        }
    }
}

impl<'ast> Visit<'ast> for BypassVisitor<'_> {
    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if let Some(qself) = &node.qself {
            for attr in &node.attrs {
                self.visit_attribute(attr);
            }
            self.visit_qself_path(qself, &node.path);
        } else {
            visit::visit_expr_path(self, node);
        }
    }

    fn visit_item_extern_crate(&mut self, item: &'ast ItemExternCrate) {
        for attr in &item.attrs {
            self.visit_attribute(attr);
        }
        let ident = item.ident.unraw().to_string();
        if is_kithara_crate(&ident) {
            self.flag(item.ident.span().start().line, ident);
        }
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        for attr in &item.attrs {
            self.visit_attribute(attr);
        }
        self.scan_use(&item.tree, 0);
    }

    fn visit_macro(&mut self, item: &'ast syn::Macro) {
        visit::visit_macro(self, item);
        if item.path.is_ident("macro_rules") {
            self.scan_macro_rules(item.tokens.clone());
        } else {
            self.scan_macro_tokens(item.tokens.clone());
        }
    }

    fn visit_meta_list(&mut self, node: &'ast syn::MetaList) {
        visit::visit_meta_list(self, node);
        self.scan_macro_tokens(node.tokens.clone());
    }

    fn visit_path(&mut self, path: &'ast SynPath) {
        if path.segments.len() > 1
            && let Some(first) = path.segments.first()
        {
            let ident = first.ident.unraw().to_string();
            if is_kithara_crate(&ident) {
                self.flag(first.ident.span().start().line, ident);
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        if let Some(qself) = &node.qself {
            for attr in &node.attrs {
                self.visit_attribute(attr);
            }
            self.visit_qself_path(qself, &node.path);
        } else {
            visit::visit_type_path(self, node);
        }
    }
}

/// Keep one repetition and replace macro variables with neutral identifiers.
fn literal_macro_tokens(stream: TokenStream) -> TokenStream {
    let tokens: Vec<_> = stream.into_iter().collect();
    let mut literals = TokenStream::new();
    let mut index = 0;
    while index < tokens.len() {
        if matches!(&tokens[index], TokenTree::Punct(punct) if punct.as_char() == '$') {
            match tokens.get(index + 1) {
                Some(TokenTree::Ident(ident)) => {
                    literals.extend([TokenTree::Ident(Ident::new(
                        "__kithara_macro_variable",
                        ident.span(),
                    ))]);
                    index += 2;
                    continue;
                }
                Some(TokenTree::Group(group)) => {
                    if let Some(suffix_len) = repetition_suffix_len(&tokens[index + 2..]) {
                        literals.extend(literal_macro_tokens(group.stream()));
                        index += 2 + suffix_len;
                        continue;
                    }
                }
                _ => {}
            }
        }
        match &tokens[index] {
            TokenTree::Group(group) => {
                let mut literal =
                    Group::new(group.delimiter(), literal_macro_tokens(group.stream()));
                literal.set_span(group.span());
                literals.extend([TokenTree::Group(literal)]);
            }
            token => literals.extend([token.clone()]),
        }
        index += 1;
    }
    literals
}

fn repetition_suffix_len(tokens: &[TokenTree]) -> Option<usize> {
    let first = tokens.first()?;
    if is_repetition_operator(first) {
        return Some(1);
    }
    if matches!(first, TokenTree::Group(_)) {
        return None;
    }
    let mut separator_len = 1;
    while let Some(TokenTree::Punct(punct)) = tokens.get(separator_len - 1)
        && punct.spacing() == Spacing::Joint
        && tokens
            .get(separator_len)
            .is_some_and(|token| !is_repetition_operator(token))
    {
        separator_len += 1;
    }
    is_repetition_operator(tokens.get(separator_len)?).then_some(separator_len + 1)
}

fn is_repetition_operator(token: &TokenTree) -> bool {
    matches!(token, TokenTree::Punct(punct) if matches!(punct.as_char(), '*' | '+' | '?'))
}
