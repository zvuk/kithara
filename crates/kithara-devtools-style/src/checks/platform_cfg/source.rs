use std::collections::BTreeSet;

use kithara_devtools_ratchet::{
    exclude::{attrs_are_test_only, item_attrs, item_is_test_only},
    violation::Violation,
};
use quote::ToTokens;
use syn::{
    Attribute, Item, Meta, UseTree,
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
};

use super::consts;

pub(super) fn inspect_source(rel: &str, source: &str) -> Vec<Violation> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    inspect_items(rel, &file.items, attrs_are_test_only(&file.attrs), &mut out);
    out
}

pub(super) fn inspect_items(
    rel: &str,
    items: &[Item],
    test_parent: bool,
    out: &mut Vec<Violation>,
) {
    let mut gated = Vec::new();
    for item in items {
        let attrs = item_attrs(item);
        let gates = platform_gates(attrs);
        if attrs
            .iter()
            .filter(|attr| attr.path().is_ident("cfg"))
            .count()
            > 1
            && attrs_are_test_only(attrs)
            && !gates.is_empty()
        {
            out.push(finding(
                rel,
                item.span().start().line,
                "stacked test/platform cfg attributes; fuse them into one #[cfg(all(test, ...))]",
            ));
        }
        let test_only = test_parent || item_is_test_only(item);
        if let Item::Mod(module) = item {
            if let Some((_, children)) = &module.content {
                inspect_items(rel, children, test_only, out);
            }
        } else if !test_only
            && !gates.is_empty()
            && matches!(
                item,
                Item::Fn(_)
                    | Item::Use(_)
                    | Item::Const(_)
                    | Item::Static(_)
                    | Item::Type(_)
                    | Item::Struct(_)
                    | Item::Enum(_)
                    | Item::Impl(_)
                    | Item::Trait(_)
            )
        {
            gated.push(GatedItem {
                item,
                gates,
                names: definitions(item),
                refs: references(item),
            });
        }
    }
    inspect_related(rel, &gated, out);
}

struct GatedItem<'a> {
    item: &'a Item,
    gates: BTreeSet<String>,
    names: BTreeSet<String>,
    refs: BTreeSet<String>,
}

fn inspect_related(rel: &str, gated: &[GatedItem<'_>], out: &mut Vec<Violation>) {
    let mut remaining: BTreeSet<_> = (0..gated.len()).collect();
    while let Some(start) = remaining.pop_first() {
        let mut component = vec![start];
        let mut cursor = 0;
        while cursor < component.len() {
            let current = &gated[component[cursor]];
            let neighbors: Vec<_> = remaining
                .iter()
                .copied()
                .filter(|index| {
                    let other = &gated[*index];
                    current.gates == other.gates
                        && (!current.names.is_disjoint(&other.refs)
                            || !current.refs.is_disjoint(&other.names))
                })
                .collect();
            for index in neighbors {
                remaining.remove(&index);
                component.push(index);
            }
            cursor += 1;
        }
        let owners: Vec<_> = component
            .iter()
            .filter(|index| !matches!(gated[**index].item, Item::Use(_) | Item::Impl(_)))
            .collect();
        if let Some(index) = owners.get(1) {
            out.push(finding(rel, gated[**index].item.span().start().line,
                "scattered related platform gates; reuse their cohesive owner or group the related items in an inline platform module"));
        }
    }
}

pub(super) fn finding(rel: &str, line: usize, message: &str) -> Violation {
    Violation::deny(consts::ID, format!("{rel}:{line}"), message)
}

pub(super) fn platform_gates(attrs: &[Attribute]) -> BTreeSet<String> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .filter_map(|attr| attr.parse_args::<Meta>().ok())
        .filter(has_platform)
        .map(|meta| meta.to_token_stream().to_string())
        .collect()
}

fn has_platform(meta: &Meta) -> bool {
    let path = meta.path();
    if path.get_ident().is_some_and(|ident| {
        let name = ident.to_string();
        name.starts_with("target_") || matches!(name.as_str(), "unix" | "windows")
    }) {
        return true;
    }
    match meta {
        Meta::List(list) => list
            .parse_args_with(Punctuated::<Meta, syn::Token![,]>::parse_terminated)
            .is_ok_and(|nested| nested.iter().any(has_platform)),
        _ => false,
    }
}

fn definitions(item: &Item) -> BTreeSet<String> {
    match item {
        Item::Fn(item) => BTreeSet::from([item.sig.ident.to_string()]),
        Item::Const(item) => BTreeSet::from([item.ident.to_string()]),
        Item::Static(item) => BTreeSet::from([item.ident.to_string()]),
        Item::Type(item) => BTreeSet::from([item.ident.to_string()]),
        Item::Struct(item) => BTreeSet::from([item.ident.to_string()]),
        Item::Enum(item) => BTreeSet::from([item.ident.to_string()]),
        Item::Trait(item) => BTreeSet::from([item.ident.to_string()]),
        Item::Use(item) => {
            let mut names = BTreeSet::new();
            import_names(&item.tree, &mut names);
            names
        }
        _ => BTreeSet::new(),
    }
}

fn import_names(tree: &UseTree, out: &mut BTreeSet<String>) {
    match tree {
        UseTree::Name(name) => {
            out.insert(name.ident.to_string());
        }
        UseTree::Rename(name) => {
            out.insert(name.rename.to_string());
        }
        UseTree::Path(path) => import_names(&path.tree, out),
        UseTree::Group(group) => group.items.iter().for_each(|item| import_names(item, out)),
        UseTree::Glob(_) => {}
    }
}

#[derive(Default)]
struct References(BTreeSet<String>);

impl<'ast> Visit<'ast> for References {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if let Some(segment) = path.segments.first() {
            self.0.insert(segment.ident.to_string());
        }
        visit::visit_path(self, path);
    }
}

fn references(item: &Item) -> BTreeSet<String> {
    let mut visitor = References::default();
    visitor.visit_item(item);
    visitor.0
}
