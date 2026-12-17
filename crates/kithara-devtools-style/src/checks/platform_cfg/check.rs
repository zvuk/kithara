use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use kithara_devtools_ratchet::{
    ScanPolicy,
    exclude::{cfg_test_module_globs_for_targets, item_is_test_only, module_paths},
    violation::Violation,
    walker::relative_to,
};
use quote::ToTokens;
use syn::{Item, spanned::Spanned};

use super::{
    super::{Check, Context},
    source::{finding, inspect_items, inspect_source, platform_gates},
};

pub(crate) mod consts {
    pub(crate) const ID: &str = "platform_cfg";
}

pub(crate) struct PlatformCfg;

impl Check<crate::config::StyleConfig> for PlatformCfg {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::WorkspaceSources
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let targets: Vec<_> = ctx
            .metadata
            .workspace_packages()
            .into_iter()
            .flat_map(|package| {
                package
                    .targets
                    .iter()
                    .map(|target| target.src_path.as_std_path())
            })
            .collect();
        let test_files =
            cfg_test_module_globs_for_targets(ctx.workspace_root, targets.iter().copied());
        let target_roots: BTreeSet<_> = targets.into_iter().map(Path::to_path_buf).collect();
        inspect_files(
            ctx.workspace_root,
            ctx.scan.rs_files(ctx.scope)?.as_ref(),
            &test_files,
            &target_roots,
        )
    }
}

pub(super) fn inspect_files(
    root: &Path,
    paths: &[PathBuf],
    test_files: &[String],
    target_roots: &BTreeSet<PathBuf>,
) -> Result<Vec<Violation>> {
    let target_roots: BTreeSet<_> = target_roots
        .iter()
        .map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
        .collect();
    let mut violations = Vec::new();
    for path in paths {
        let rel = relative_to(root, path).to_string_lossy().replace('\\', "/");
        let source =
            fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let file = syn::parse_file(&source).with_context(|| format!("parse {}", path.display()))?;
        let integration_test = rel
            .strip_prefix("crates/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(_, path)| path.starts_with("tests/"));
        if test_files.contains(&rel) || integration_test {
            inspect_items(&rel, &file.items, true, &mut violations);
        } else {
            violations.extend(inspect_source(&rel, &source));
        }
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        let dir = module_dir(path, target_roots.contains(&canonical));
        inspect_external(
            &rel,
            &file.items,
            &dir,
            path.parent().unwrap_or(root),
            &mut violations,
        )?;
    }
    Ok(violations)
}

fn module_dir(path: &Path, is_target_root: bool) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if is_target_root
        || matches!(
            path.file_stem().and_then(|s| s.to_str()),
            Some("lib" | "main" | "mod")
        )
    {
        parent.to_owned()
    } else {
        parent.join(path.file_stem().unwrap_or_default())
    }
}

fn inspect_external(
    rel: &str,
    items: &[Item],
    dir: &Path,
    path_base: &Path,
    out: &mut Vec<Violation>,
) -> Result<()> {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        let (explicit, conditional) = module_paths(&module.attrs);
        if conditional {
            continue;
        }
        if let Some((_, children)) = &module.content {
            let child_dirs = if explicit.is_empty() {
                vec![dir.join(module.ident.to_string())]
            } else {
                explicit.iter().map(|path| path_base.join(path)).collect()
            };
            for child_dir in child_dirs {
                inspect_external(rel, children, &child_dir, &child_dir, out)?;
            }
            continue;
        }
        if platform_gates(&module.attrs).is_empty() || item_is_test_only(item) {
            continue;
        }
        let candidates = if explicit.is_empty() {
            vec![
                dir.join(format!("{}.rs", module.ident)),
                dir.join(module.ident.to_string()).join("mod.rs"),
            ]
        } else {
            explicit.iter().map(|path| path_base.join(path)).collect()
        };
        for path in candidates.iter().filter(|path| path.is_file()) {
            out.extend(inspect_target_file(rel, module, path)?);
        }
    }
    Ok(())
}

fn inspect_target_file(rel: &str, module: &syn::ItemMod, path: &Path) -> Result<Option<Violation>> {
    let source = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let file = syn::parse_file(&source).with_context(|| format!("parse {}", path.display()))?;
    Ok((trivial_unit(&file.items) && !public_facade(module, &file.items)).then(|| finding(
        rel, module.span().start().line,
        "trivial target-file extraction; reuse a cohesive platform owner or keep these helpers in an inline module",
    )))
}

/// A public target namespace can forward an owning crate's API without copying
/// its implementation. It is an API facade, rather than a helper extraction.
fn public_facade(module: &syn::ItemMod, items: &[Item]) -> bool {
    matches!(module.vis, syn::Visibility::Public(_))
        && items.iter().all(|item| match item {
            Item::Use(_) => true,
            Item::Fn(function) if matches!(function.vis, syn::Visibility::Public(_)) => {
                let Some(syn::Stmt::Expr(syn::Expr::Call(call), _)) = function.block.stmts.last()
                else {
                    return false;
                };
                let syn::Expr::Path(path) = call.func.as_ref() else {
                    return false;
                };
                path.path.segments.len() > 1
                    && path
                        .path
                        .segments
                        .last()
                        .is_some_and(|segment| segment.ident == function.sig.ident)
            }
            _ => item_is_test_only(item),
        })
}

/// Count code-bearing lines without documentation, comments or whitespace padding.
/// Types, implementations and child modules represent cohesive units themselves.
fn trivial_unit(items: &[Item]) -> bool {
    const MAX_HELPER_LINES: usize = 25;

    let production: Vec<_> = items
        .iter()
        .filter(|item| !item_is_test_only(item))
        .collect();
    if !production.iter().any(|item| !matches!(item, Item::Use(_)))
        || !production.iter().all(|item| {
            matches!(
                item,
                Item::Fn(_) | Item::Use(_) | Item::Const(_) | Item::Static(_) | Item::Type(_)
            )
        })
    {
        return false;
    }
    let mut lines = BTreeSet::new();
    for item in items {
        item_lines(item, &mut lines);
    }
    lines.len() <= MAX_HELPER_LINES
}

fn item_lines(item: &Item, out: &mut BTreeSet<usize>) {
    if let Item::Mod(module) = item
        && let Some((_, children)) = &module.content
    {
        out.insert(module.ident.span().start().line);
        out.insert(module.span().end().line);
        for child in children {
            item_lines(child, out);
        }
        return;
    }
    let mut item = item.clone();
    match &mut item {
        Item::Fn(item) => item.attrs.clear(),
        Item::Use(item) => item.attrs.clear(),
        Item::Const(item) => item.attrs.clear(),
        Item::Static(item) => item.attrs.clear(),
        Item::Type(item) => item.attrs.clear(),
        _ => {}
    }
    token_lines(item.to_token_stream(), out);
}

fn token_lines(tokens: proc_macro2::TokenStream, out: &mut BTreeSet<usize>) {
    for token in tokens {
        let span = token.span();
        if let proc_macro2::TokenTree::Group(group) = token {
            out.insert(span.start().line);
            out.insert(span.end().line);
            token_lines(group.stream(), out);
        } else {
            out.extend(span.start().line..=span.end().line);
        }
    }
}
