use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use kithara_test_args::{DEFAULT_TEST_PLATFORMS, PlatformSelector, default_platforms};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::{
    Attribute, Expr, ItemFn, ItemMod, Lit, LitStr, Macro, Meta,
    punctuated::Punctuated,
    visit::{self, Visit},
};

use super::apple_cfg;

/// Find the supplied Rust target roots declaring a test for the requested platform.
///
/// # Errors
/// Returns an error when a reachable Rust source cannot be read or parsed.
pub fn test_targets_for_platform(roots: &[&Path], platform: &str) -> Result<BTreeSet<PathBuf>> {
    let ident = platform.replace('-', "_");
    let prefix = format!("platform_{ident}_");
    matching_targets(
        roots,
        SourceQuery::Test {
            ident: &ident,
            prefix: &prefix,
        },
    )
}

/// Find Cargo target roots with Apple-specific source predicates.
/// # Errors
/// Returns an error when a reachable Rust source cannot be read or parsed.
pub fn apple_cfg_targets(roots: &[&Path]) -> Result<BTreeSet<PathBuf>> {
    matching_targets(roots, SourceQuery::AppleCfg)
}

#[derive(Clone, Copy)]
enum SourceQuery<'a> {
    Test { ident: &'a str, prefix: &'a str },
    AppleCfg,
}

fn matching_targets(roots: &[&Path], query: SourceQuery<'_>) -> Result<BTreeSet<PathBuf>> {
    default_platforms().context("invalid default test platforms")?;
    let mut cache = PlatformScanCache::default();
    let mut matching = BTreeSet::new();
    for &root in roots {
        if cache.target_matches(root, query)? {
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
    matched: bool,
}

impl PlatformScanCache {
    fn target_matches(&mut self, root_src: &Path, query: SourceQuery<'_>) -> Result<bool> {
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
                let scanned = scan_rust_file(&canonical, is_root, query)?;
                self.files.insert(key.clone(), scanned);
            }
            let cached = &self.files[&key];
            if cached.matched {
                return Ok(true);
            }
            pending.extend(cached.children.iter().cloned());
        }
        Ok(false)
    }
}

fn scan_rust_file(path: &Path, is_root: bool, query: SourceQuery<'_>) -> Result<CachedFile> {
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
        query,
        is_root,
        inline_dirs: Vec::new(),
        children: Vec::new(),
        matched: false,
    };
    visitor.visit_file(&ast);
    Ok(CachedFile {
        children: visitor.children,
        matched: visitor.matched,
    })
}

struct FilePlatformVisitor<'a> {
    query: SourceQuery<'a>,
    base_dir: PathBuf,
    file_stem: String,
    children: Vec<(PathBuf, bool)>,
    inline_dirs: Vec<PathBuf>,
    matched: bool,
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
        if !self.matched {
            self.matched = match self.query {
                SourceQuery::Test { ident, prefix } => {
                    attrs_declare_platform(&node.attrs, ident, true)
                        || (attrs_have_test_marker(&node.attrs)
                            && (node.sig.ident.to_string().starts_with(prefix)
                                || node
                                    .sig
                                    .ident
                                    .to_string()
                                    .starts_with(PlatformSelector::ALL_PREFIX)))
                }
                SourceQuery::AppleCfg => {
                    attrs_declare_platform(&node.attrs, "apple", false)
                        || attrs_declare_platform(&node.attrs, "ios", false)
                }
            };
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_attribute(&mut self, node: &'ast Attribute) {
        if matches!(self.query, SourceQuery::AppleCfg) {
            self.matched |= apple_cfg::in_meta(&node.meta);
        }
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
        visit::visit_item_mod(self, node);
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
        if !self.matched {
            self.matched = match self.query {
                SourceQuery::Test { ident, prefix } => {
                    tokens_declare_platform(node.tokens.clone(), ident, prefix, true)
                }
                SourceQuery::AppleCfg => {
                    apple_cfg::in_tokens(node.tokens.clone())
                        || tokens_declare_platform(
                            node.tokens.clone(),
                            "apple",
                            "platform_apple_",
                            false,
                        )
                        || tokens_declare_platform(
                            node.tokens.clone(),
                            "ios",
                            "platform_ios_",
                            false,
                        )
                }
            };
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

fn attrs_declare_platform(attrs: &[Attribute], platform_ident: &str, include_shared: bool) -> bool {
    let default = attrs.iter().find_map(|attr| {
        let is_test = attr
            .path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test");
        is_test.then(|| attr_platform(attr).unwrap_or_else(default_platform_names))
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
        return default
            .is_some_and(|names| names_match_platform(&names, platform_ident, include_shared));
    }
    cases.any(|case| {
        let declared = attr_platform(case);
        declared
            .as_ref()
            .or(default.as_ref())
            .is_some_and(|names| names_match_platform(names, platform_ident, include_shared))
    })
}

fn names_match_platform(names: &[String], platform: &str, include_shared: bool) -> bool {
    names
        .iter()
        .any(|name| name == platform || (include_shared && name == PlatformSelector::ALL_NAME))
}

fn default_platform_names() -> Vec<String> {
    DEFAULT_TEST_PLATFORMS
        .iter()
        .filter_map(|selector| match selector {
            PlatformSelector::All => Some(PlatformSelector::ALL_NAME.to_owned()),
            PlatformSelector::Only(platform) => Some(platform.name().to_owned()),
            PlatformSelector::Default | PlatformSelector::Not(_) => None,
        })
        .collect()
}

fn attr_platform(attr: &Attribute) -> Option<Vec<String>> {
    match &attr.meta {
        Meta::List(list) => platform_kv(list.tokens.clone()),
        _ => None,
    }
}

fn platform_kv(tokens: TokenStream) -> Option<Vec<String>> {
    let items: Vec<TokenTree> = tokens.into_iter().collect();
    for window in items.windows(3) {
        if let [TokenTree::Ident(key), TokenTree::Punct(eq), value] = window
            && *key == "platform"
            && eq.as_char() == '='
        {
            return match value {
                TokenTree::Ident(name) if name == PlatformSelector::DEFAULT_NAME => {
                    Some(default_platform_names())
                }
                TokenTree::Ident(name) if name != PlatformSelector::NOT_NAME => {
                    Some(vec![name.to_string()])
                }
                TokenTree::Ident(_) => Some(Vec::new()),
                TokenTree::Group(group) if group.delimiter() == Delimiter::Bracket => Some(
                    group
                        .stream()
                        .into_iter()
                        .flat_map(|token| match token {
                            TokenTree::Ident(name) if name == PlatformSelector::DEFAULT_NAME => {
                                default_platform_names()
                            }
                            TokenTree::Ident(name) if name != PlatformSelector::NOT_NAME => {
                                vec![name.to_string()]
                            }
                            _ => Vec::new(),
                        })
                        .collect(),
                ),
                _ => None,
            };
        }
    }
    None
}

fn tokens_declare_platform(
    tokens: TokenStream,
    platform_ident: &str,
    platform_prefix: &str,
    include_shared: bool,
) -> bool {
    let items: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, item) in items.iter().enumerate() {
        match item {
            TokenTree::Ident(ident)
                if ident.to_string().starts_with(platform_prefix)
                    || (include_shared
                        && ident.to_string().starts_with(PlatformSelector::ALL_PREFIX)) =>
            {
                return true;
            }
            TokenTree::Punct(punct)
                if punct.as_char() == '#'
                    && matches!(
                        items.get(index + 1),
                        Some(TokenTree::Group(group))
                            if group.delimiter() == Delimiter::Bracket
                                && bracket_attr_declares_platform(group.stream(), platform_ident, include_shared)
                    ) =>
            {
                return true;
            }
            TokenTree::Group(group)
                if tokens_declare_platform(
                    group.stream(),
                    platform_ident,
                    platform_prefix,
                    include_shared,
                ) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn bracket_attr_declares_platform(
    tokens: TokenStream,
    platform_ident: &str,
    include_shared: bool,
) -> bool {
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
    (is_test || is_case)
        && platform_kv(args.stream())
            .is_some_and(|names| names_match_platform(&names, platform_ident, include_shared))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_contracts_do_not_make_a_target_apple_specific() {
        let root = tempfile::tempdir().unwrap();
        let all = root.path().join("all.rs");
        let apple = root.path().join("apple.rs");
        let ios = root.path().join("ios.rs");
        fs::write(&all, "#[kithara::test(platform = all)] fn shared() {}").unwrap();
        fs::write(
            &apple,
            "#[kithara::test(platform = apple)] fn framework() {}",
        )
        .unwrap();
        fs::write(&ios, "#[kithara::test(platform = ios)] fn documents() {}").unwrap();
        assert_eq!(
            apple_cfg_targets(&[&all, &apple, &ios]).unwrap(),
            BTreeSet::from([apple.clone(), ios])
        );
        assert_eq!(
            test_targets_for_platform(&[&all, &apple], "apple").unwrap(),
            BTreeSet::from([all, apple])
        );
    }

    #[test]
    fn default_declarations_and_omissions_share_discovery() {
        let root = tempfile::tempdir().unwrap();
        let implicit = root.path().join("implicit.rs");
        let explicit = root.path().join("explicit.rs");
        fs::write(&implicit, "#[kithara::test] fn portable() {}").unwrap();
        fs::write(
            &explicit,
            "#[kithara::test(platform = default)] fn portable() {}",
        )
        .unwrap();
        for platform in kithara_test_args::TestPlatform::ALL {
            assert_eq!(
                test_targets_for_platform(&[&implicit], platform.name())
                    .unwrap()
                    .is_empty(),
                test_targets_for_platform(&[&explicit], platform.name())
                    .unwrap()
                    .is_empty()
            );
        }
        fs::write(
            &explicit,
            "#[kithara::test(platform = android)] #[case(platform = default, 1)] fn portable() {}",
        )
        .unwrap();
        assert!(
            test_targets_for_platform(&[&explicit], "android")
                .unwrap()
                .is_empty()
        );
        fs::write(
            &explicit,
            "#[kithara::test(platform = [default, android(feature = \"client-host\")])] fn shared() {}",
        )
        .unwrap();
        assert_eq!(
            test_targets_for_platform(&[&explicit], "android").unwrap(),
            BTreeSet::from([explicit.clone()])
        );
        assert!(
            test_targets_for_platform(&[&explicit], "apple")
                .unwrap()
                .is_empty()
        );
        assert!(apple_cfg_targets(&[&explicit]).unwrap().is_empty());
    }

    #[test]
    fn platform_lists_select_positive_entries_and_respect_case_overrides() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("selected.rs");
        let excluded = root.path().join("excluded.rs");
        let overridden = root.path().join("overridden.rs");
        let all = root.path().join("all.rs");
        fs::write(
            &selected,
            "#[kithara::test(platform = [demo_other, demo_os])] #[case(1)] fn contract() {}",
        )
        .unwrap();
        fs::write(
            &excluded,
            "#[kithara::test(platform = not(demo_os))] fn contract() {}",
        )
        .unwrap();
        fs::write(&overridden, "#[kithara::test(platform = demo_os)] #[case(platform = not(demo_os), 1)] fn contract() {}").unwrap();
        fs::write(
            &all,
            "#[kithara::test(platform = all)] #[case(1)] fn contract() {}",
        )
        .unwrap();
        assert_eq!(
            test_targets_for_platform(&[&selected, &excluded, &overridden, &all], "demo-os")
                .unwrap(),
            BTreeSet::from([selected, all]),
        );
    }

    #[test]
    fn apple_cfg_follows_target_modules_and_macro_conditions() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let platform = root.join("platform.rs");
        let dynamic = root.join("dynamic.rs");
        let portable = root.join("portable.rs");
        fs::write(&platform, "#[path = \"custom.rs\"] mod implementation;").unwrap();
        fs::write(
            root.join("custom.rs"),
            "#[cfg(target_os = \"ios\")] fn ios() {}",
        )
        .unwrap();
        fs::write(
            &dynamic,
            r#"cfg_if! { if #[cfg(target_vendor = "apple")] { fn apple() {} } }"#,
        )
        .unwrap();
        fs::write(
            &portable,
            r##"const EXAMPLE: &str = r#"#[cfg(target_os = "macos")]"#;
                #[cfg(target_os = "linux")] fn linux() {}
                fn portable() -> bool { cfg!(target_os = "macos") }"##,
        )
        .unwrap();

        assert_eq!(
            apple_cfg_targets(&[&platform, &dynamic, &portable]).unwrap(),
            BTreeSet::from([dynamic, platform])
        );
    }
}
