use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::{
    Attribute, Expr, ItemFn, ItemMod, Lit, LitStr, Macro, Meta,
    punctuated::Punctuated,
    visit::{self, Visit},
};

/// Find the supplied Rust target roots declaring a test for the requested platform.
///
/// # Errors
/// Returns an error when a reachable Rust source cannot be read or parsed.
pub fn test_targets_for_platform(roots: &[&Path], platform: &str) -> Result<BTreeSet<PathBuf>> {
    let ident = platform.replace('-', "_");
    let prefix = format!("platform_{ident}_");
    let mut cache = PlatformScanCache::default();
    let mut matching = BTreeSet::new();
    for &root in roots {
        if cache.target_declares_platform(root, &ident, &prefix)? {
            matching.insert(root.to_path_buf());
        }
    }
    Ok(matching)
}

#[derive(Default)]
struct PlatformScanCache {
    files: BTreeMap<(PathBuf, bool), CachedFile>,
}

struct CachedFile {
    children: Vec<(PathBuf, bool)>,
    declares_platform: bool,
}

impl PlatformScanCache {
    fn target_declares_platform(
        &mut self,
        root_src: &Path,
        platform_ident: &str,
        platform_prefix: &str,
    ) -> Result<bool> {
        let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
        let mut pending: Vec<(PathBuf, bool)> = vec![(root_src.to_path_buf(), true)];

        while let Some((path, is_root)) = pending.pop() {
            let canonical = fs::canonicalize(&path)
                .with_context(|| format!("resolve Rust source {}", path.display()))?;
            if !visited.insert(canonical.clone()) {
                continue;
            }
            let key = (canonical.clone(), is_root);
            if !self.files.contains_key(&key) {
                let scanned = scan_rust_file(&canonical, is_root, platform_ident, platform_prefix)?;
                self.files.insert(key.clone(), scanned);
            }
            let cached = &self.files[&key];
            if cached.declares_platform {
                return Ok(true);
            }
            pending.extend(cached.children.iter().cloned());
        }
        Ok(false)
    }
}

fn scan_rust_file(
    path: &Path,
    is_root: bool,
    platform_ident: &str,
    platform_prefix: &str,
) -> Result<CachedFile> {
    let source =
        fs::read_to_string(path).with_context(|| format!("read Rust source {}", path.display()))?;
    let ast = syn::parse_file(&source)
        .with_context(|| format!("parse Rust source {}", path.display()))?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    let file_stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_owned();
    let mut visitor = FilePlatformVisitor {
        base_dir,
        file_stem,
        platform_ident,
        platform_prefix,
        is_root,
        inline_dirs: Vec::new(),
        children: Vec::new(),
        declares_platform: false,
    };
    visitor.visit_file(&ast);
    Ok(CachedFile {
        children: visitor.children,
        declares_platform: visitor.declares_platform,
    })
}

struct FilePlatformVisitor<'a> {
    platform_ident: &'a str,
    platform_prefix: &'a str,
    base_dir: PathBuf,
    file_stem: String,
    children: Vec<(PathBuf, bool)>,
    inline_dirs: Vec<PathBuf>,
    declares_platform: bool,
    is_root: bool,
}

impl FilePlatformVisitor<'_> {
    fn mod_dir(&self) -> PathBuf {
        if let Some(dir) = self.inline_dirs.last() {
            return dir.clone();
        }
        if self.is_root || self.file_stem == "mod" {
            self.base_dir.clone()
        } else {
            self.base_dir.join(&self.file_stem)
        }
    }

    fn path_attr_dir(&self) -> PathBuf {
        self.inline_dirs
            .last()
            .cloned()
            .unwrap_or_else(|| self.base_dir.clone())
    }
}

impl<'ast> Visit<'ast> for FilePlatformVisitor<'_> {
    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if !self.declares_platform
            && (attrs_declare_platform(&node.attrs, self.platform_ident)
                || (attrs_have_test_marker(&node.attrs)
                    && node.sig.ident.to_string().starts_with(self.platform_prefix)))
        {
            self.declares_platform = true;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        let explicit_paths = extract_path_attrs(&node.attrs);
        if node.content.is_some() {
            let next_dir = explicit_paths.first().map_or_else(
                || self.mod_dir().join(node.ident.to_string()),
                |rel| self.path_attr_dir().join(rel),
            );
            self.inline_dirs.push(next_dir);
            visit::visit_item_mod(self, node);
            self.inline_dirs.pop();
            return;
        }
        if !explicit_paths.is_empty() {
            let dir = self.path_attr_dir();
            for rel in explicit_paths {
                let candidate = dir.join(rel);
                if candidate.is_file() {
                    self.children.push((candidate, true));
                }
            }
        } else {
            let name = node.ident.to_string();
            let dir = self.mod_dir();
            for candidate in [
                dir.join(format!("{name}.rs")),
                dir.join(&name).join("mod.rs"),
            ] {
                if candidate.is_file() {
                    self.children.push((candidate, false));
                    break;
                }
            }
        }
    }

    fn visit_macro(&mut self, node: &'ast Macro) {
        if node
            .path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "include")
            && let Ok(lit) = syn::parse2::<LitStr>(node.tokens.clone())
        {
            let candidate = self.base_dir.join(lit.value());
            if candidate.is_file() {
                self.children.push((candidate, self.is_root));
            }
        }
        if !self.declares_platform
            && tokens_declare_platform(
                node.tokens.clone(),
                self.platform_ident,
                self.platform_prefix,
            )
        {
            self.declares_platform = true;
        }
        visit::visit_macro(self, node);
    }
}

fn extract_path_attrs(attrs: &[Attribute]) -> Vec<String> {
    let mut paths = Vec::new();
    for attr in attrs {
        collect_path_meta(&attr.meta, &mut paths);
    }
    paths
}

fn collect_path_meta(meta: &Meta, out: &mut Vec<String>) {
    match meta {
        Meta::NameValue(nv) if nv.path.is_ident("path") => {
            if let Expr::Lit(expr_lit) = &nv.value
                && let Lit::Str(lit) = &expr_lit.lit
            {
                out.push(lit.value());
            }
        }
        Meta::List(list) if list.path.is_ident("cfg_attr") => {
            if let Ok(nested) =
                list.parse_args_with(Punctuated::<Meta, syn::Token![,]>::parse_terminated)
            {
                for item in nested.iter().skip(1) {
                    collect_path_meta(item, out);
                }
            }
        }
        _ => {}
    }
}

fn attrs_have_test_marker(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test")
    })
}

fn attrs_declare_platform(attrs: &[Attribute], platform_ident: &str) -> bool {
    let default = attrs.iter().find_map(|attr| {
        let is_test = attr
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test");
        is_test.then(|| attr_platform(attr)).flatten()
    });
    let mut cases = attrs
        .iter()
        .filter(|attr| {
            attr.path()
                .segments
                .first()
                .is_some_and(|segment| segment.ident == "case")
        })
        .peekable();
    if cases.peek().is_none() {
        return default.as_deref() == Some(platform_ident);
    }
    cases.any(|case| attr_platform(case).as_deref().or(default.as_deref()) == Some(platform_ident))
}

fn attr_platform(attr: &Attribute) -> Option<String> {
    match &attr.meta {
        Meta::List(list) => platform_kv(list.tokens.clone()),
        _ => None,
    }
}

fn platform_kv(tokens: TokenStream) -> Option<String> {
    let items: Vec<TokenTree> = tokens.into_iter().collect();
    for window in items.windows(3) {
        if let [
            TokenTree::Ident(key),
            TokenTree::Punct(eq),
            TokenTree::Ident(value),
        ] = window
            && *key == "platform"
            && eq.as_char() == '='
        {
            return Some(value.to_string());
        }
    }
    None
}

fn tokens_declare_platform(
    tokens: TokenStream,
    platform_ident: &str,
    platform_prefix: &str,
) -> bool {
    let items: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, item) in items.iter().enumerate() {
        match item {
            TokenTree::Ident(ident) if ident.to_string().starts_with(platform_prefix) => {
                return true;
            }
            TokenTree::Punct(punct)
                if punct.as_char() == '#'
                    && matches!(
                        items.get(index + 1),
                        Some(TokenTree::Group(group))
                            if group.delimiter() == Delimiter::Bracket
                                && bracket_attr_declares_platform(group.stream(), platform_ident)
                    ) =>
            {
                return true;
            }
            TokenTree::Group(group)
                if tokens_declare_platform(group.stream(), platform_ident, platform_prefix) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn bracket_attr_declares_platform(tokens: TokenStream, platform_ident: &str) -> bool {
    let items: Vec<TokenTree> = tokens.into_iter().collect();
    let Some(TokenTree::Group(args)) = items.last() else {
        return false;
    };
    if args.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let path_idents: Vec<String> = items[..items.len() - 1]
        .iter()
        .filter_map(|token| match token {
            TokenTree::Ident(ident) => Some(ident.to_string()),
            _ => None,
        })
        .collect();
    let is_test = path_idents.last().is_some_and(|ident| ident == "test");
    let is_case = path_idents.first().is_some_and(|ident| ident == "case");
    (is_test || is_case) && platform_kv(args.stream()).as_deref() == Some(platform_ident)
}
