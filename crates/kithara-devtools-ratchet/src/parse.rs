use std::{collections::BTreeMap, path::Path};

use anyhow::Result;
use syn::{
    Block, Expr, File, GenericArgument, ImplItem, ImplItemFn, Item, ItemImpl, Member,
    PathArguments, ReturnType, Signature, Stmt, Type,
    visit::{self, Visit},
};

use crate::exclude::{attrs_are_test_only, attrs_have_test_marker, item_is_test_only};

/// Counts of items in a parsed `.rs` file, excluding anything predicated on
/// `#[cfg(test)]`. Test code is not production surface, and the lint namespaces
/// that consume these counts measure production debt only.
#[derive(Debug, Default, Clone, Copy)]
pub struct ItemStats {
    pub fns: usize,
    pub types: usize,
}

/// Per-type accounting: how much code targets each type defined in the file.
#[derive(Debug, Default, Clone, Copy)]
pub struct TypeWeight {
    /// Number of distinct `impl` blocks targeting this type (own + trait impls).
    pub impl_blocks: usize,
    /// Total `fn`s across all `impl X` and `impl Trait for X` blocks targeting `X`.
    pub impl_fns: usize,
}

/// Parse a Rust source file into a `syn` file.
///
/// # Errors
///
/// Returns an error if the file cannot be read or parsed as Rust source.
pub fn parse_file(path: &Path) -> Result<File> {
    let source = std::fs::read_to_string(path)?;
    let file = syn::parse_file(&source)?;
    Ok(file)
}

#[must_use]
pub fn count_items(file: &File) -> ItemStats {
    let mut s = ItemStats::default();
    if !attrs_are_test_only(&file.attrs) {
        walk_items(&file.items, &mut s);
    }
    s
}

/// Returns `local_type_name → TypeWeight` for types defined in this file.
/// Impl blocks targeting external types are ignored.
#[must_use]
pub fn type_weights(file: &File) -> BTreeMap<String, TypeWeight> {
    let mut local_types: BTreeMap<String, TypeWeight> = BTreeMap::new();
    if !attrs_are_test_only(&file.attrs) {
        visit_production_items(&file.items, &mut |item| {
            let ident = match item {
                Item::Struct(s) => &s.ident,
                Item::Enum(e) => &e.ident,
                Item::Trait(t) => &t.ident,
                Item::Type(t) => &t.ident,
                _ => return,
            };
            local_types.entry(ident.to_string()).or_default();
        });
        visit_production_items(&file.items, &mut |item| {
            if let Item::Impl(im) = item
                && let Some(name) = self_ty_name(&im.self_ty)
                && let Some(weight) = local_types.get_mut(&name)
            {
                weight.impl_blocks += 1;
                for it in &im.items {
                    if let ImplItem::Fn(f) = it
                        && !attrs_are_test_only(&f.attrs)
                        && !attrs_have_test_marker(&f.attrs)
                    {
                        weight.impl_fns += 1;
                    }
                }
            }
        });
    }
    local_types
}

fn visit_production_items(items: &[Item], visit: &mut impl FnMut(&Item)) {
    for item in items {
        if item_is_test_only(item) {
            continue;
        }
        if let Item::Mod(module) = item
            && let Some((_, inner)) = &module.content
        {
            visit_production_items(inner, visit);
        } else {
            visit(item);
        }
    }
}

#[must_use]
pub fn self_ty_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        _ => None,
    }
}

#[must_use]
pub fn path_segment_names(path: &syn::Path) -> Vec<String> {
    path.segments.iter().map(|s| s.ident.to_string()).collect()
}

#[must_use]
pub fn starts_uppercase(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

#[must_use]
pub fn qualified(scope: &[String], name: &str) -> String {
    if scope.is_empty() {
        name.to_string()
    } else {
        format!("{}::{name}", scope.join("::"))
    }
}

/// Stable string for "subject" expressions (paths, field chains, zero-arg
/// method calls, references). Returns `None` for literals/calls/closures —
/// expressions that cannot be a sensible canonical key for grouping or
/// equality (e.g. for matching same-source loops or accumulator targets).
#[must_use]
pub fn canonical_subject(e: &Expr) -> Option<String> {
    match e {
        Expr::Path(p) => Some(
            p.path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::"),
        ),
        Expr::Field(fe) => {
            let base = canonical_subject(&fe.base)?;
            let m = match &fe.member {
                Member::Named(n) => n.to_string(),
                Member::Unnamed(i) => i.index.to_string(),
            };
            Some(format!("{base}.{m}"))
        }
        Expr::MethodCall(mc) if mc.args.is_empty() && mc.turbofish.is_none() => {
            let recv = canonical_subject(&mc.receiver)?;
            Some(format!("{recv}.{}()", mc.method))
        }
        Expr::Reference(r) => canonical_subject(&r.expr),
        Expr::Paren(p) => canonical_subject(&p.expr),
        Expr::Group(g) => canonical_subject(&g.expr),
        Expr::Unary(u) => canonical_subject(&u.expr),
        _ => None,
    }
}

/// Whether a method's signature is publicly visible (`pub` or restricted).
#[must_use]
pub const fn is_pub_visibility(vis: &syn::Visibility) -> bool {
    matches!(
        vis,
        syn::Visibility::Public(_) | syn::Visibility::Restricted(_)
    )
}

/// Strictly bare `pub` visibility.
#[must_use]
pub const fn is_strict_pub(vis: &syn::Visibility) -> bool {
    matches!(vis, syn::Visibility::Public(_))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPath {
    pub kind: AccessKind,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    Ref,
    RefMut,
    Clone,
    Move,
}

#[derive(Debug, Clone)]
pub struct PassthroughOpts {
    /// `as_ref`, `as_mut`, `as_str`, `as_slice`, `borrow`, `lock`, `read`, ... —
    /// 0-arg methods that expose internal data.
    pub expose_methods: Vec<String>,
    /// `Some`, `Ok`, `Box::new`, `Cow::Borrowed`, ... — single-arg ctors that
    /// wrap a passthrough value and preserve data identity.
    pub wrapper_ctors: Vec<String>,
}

impl Default for PassthroughOpts {
    fn default() -> Self {
        Self {
            wrapper_ctors: default_wrapper_ctors(),
            expose_methods: default_expose_methods(),
        }
    }
}

#[must_use]
pub fn default_wrapper_ctors() -> Vec<String> {
    [
        "Some",
        "Ok",
        "Err",
        "Box::new",
        "Arc::new",
        "Rc::new",
        "Pin::new",
        "Pin::new_unchecked",
        "Cow::Borrowed",
        "Cow::Owned",
        "Cell::new",
        "RefCell::new",
        "Mutex::new",
        "RwLock::new",
        "OnceCell::new",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[must_use]
pub fn default_expose_methods() -> Vec<String> {
    [
        "as_ref",
        "as_mut",
        "as_str",
        "as_slice",
        "as_path",
        "as_bytes",
        "as_deref",
        "deref",
        "deref_mut",
        "borrow",
        "borrow_mut",
        "read",
        "write",
        "lock",
        "get",
        "get_mut",
        "into_inner",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

#[must_use]
pub fn extract_passthrough_with(method: &ImplItemFn, opts: &PassthroughOpts) -> Option<AccessPath> {
    let tail = block_tail_expr(&method.block)?;
    expr_to_passthrough(tail, opts)
}

fn block_tail_expr(b: &Block) -> Option<&Expr> {
    match b.stmts.last()? {
        Stmt::Expr(e, None) => Some(e),
        Stmt::Expr(Expr::Return(r), _) => r.expr.as_deref(),
        _ => None,
    }
}

fn expr_to_passthrough(e: &Expr, opts: &PassthroughOpts) -> Option<AccessPath> {
    match e {
        Expr::Reference(r) => {
            let kind = if r.mutability.is_some() {
                AccessKind::RefMut
            } else {
                AccessKind::Ref
            };
            let fields = self_chain(&r.expr)?;
            Some(AccessPath { kind, fields })
        }
        Expr::MethodCall(mc) if mc.args.is_empty() => {
            let receiver_fields = self_chain(&mc.receiver)?;
            let m = mc.method.to_string();
            if m == "clone" {
                Some(AccessPath {
                    kind: AccessKind::Clone,
                    fields: receiver_fields,
                })
            } else if opts.expose_methods.contains(&m) {
                let kind = match m.as_str() {
                    "as_mut" | "borrow_mut" | "deref_mut" | "get_mut" | "write" => {
                        AccessKind::RefMut
                    }
                    _ => AccessKind::Ref,
                };
                Some(AccessPath {
                    kind,
                    fields: receiver_fields,
                })
            } else {
                None
            }
        }
        Expr::Call(call) if call.args.len() == 1 => {
            let callee_path = path_string(call.func.as_ref())?;
            let arg = call.args.first()?;
            if matches_ctor(&callee_path, "clone") {
                let Expr::Reference(r) = arg else { return None };
                let fields = self_chain(&r.expr)?;
                return Some(AccessPath {
                    fields,
                    kind: AccessKind::Clone,
                });
            }
            if opts
                .wrapper_ctors
                .iter()
                .any(|w| matches_ctor(&callee_path, w))
            {
                return expr_to_passthrough(arg, opts);
            }
            None
        }
        Expr::Cast(c) => expr_to_passthrough(&c.expr, opts),
        Expr::Field(_) | Expr::Path(_) => {
            let fields = self_chain(e)?;
            Some(AccessPath {
                fields,
                kind: AccessKind::Move,
            })
        }
        Expr::Block(b) => block_tail_expr(&b.block).and_then(|x| expr_to_passthrough(x, opts)),
        Expr::Return(r) => r.expr.as_deref().and_then(|x| expr_to_passthrough(x, opts)),
        Expr::Paren(p) => expr_to_passthrough(&p.expr, opts),
        _ => None,
    }
}

/// Render an `Expr::Path` callee as `"a::b::c"`. Returns `None` for non-path
/// callees (e.g. closures, parenthesised expressions).
fn path_string(e: &Expr) -> Option<String> {
    let Expr::Path(p) = e else { return None };
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    Some(segs.join("::"))
}

/// Match a path's final identifier independently of generic arguments.
#[must_use]
pub fn ends_with_segment(path: &syn::Path, name: &str) -> bool {
    path.segments.last().is_some_and(|seg| seg.ident == name)
}

fn matches_ctor(callee: &str, pat: &str) -> bool {
    callee == pat
        || callee
            .strip_suffix(pat)
            .is_some_and(|prefix| prefix.ends_with("::"))
}

fn self_chain(e: &Expr) -> Option<Vec<String>> {
    fn rec(e: &Expr, acc: &mut Vec<String>) -> bool {
        match e {
            Expr::Field(f) => {
                if !rec(&f.base, acc) {
                    return false;
                }
                match &f.member {
                    Member::Named(id) => {
                        acc.push(id.to_string());
                        true
                    }
                    Member::Unnamed(_) => false,
                }
            }
            Expr::Path(p) if p.path.is_ident("self") => true,
            _ => false,
        }
    }
    let mut out = Vec::new();
    if rec(e, &mut out) && !out.is_empty() {
        Some(out)
    } else {
        None
    }
}

/// First field of a `self.a.b.c…` chain (`a`). Returns `None` if expression
/// does not start at `self`.
#[must_use]
pub fn first_self_field(e: &Expr) -> Option<String> {
    let mut path = self_chain(e)?;
    if path.is_empty() {
        return None;
    }
    Some(path.remove(0))
}

/// Detect whether the return type **exposes** an interior-mutability handle.
/// Recognized shapes: `&T`, `&mut T`, `T`, `Option<T>`, `Arc<T>`, `Rc<T>`,
/// `Arc<&T>`, etc., where any path segment in the type tree matches one of
/// `mutable_types` (by last identifier of that segment).
///
/// Used by P3 (mutation handle detection) to flag `pub(crate) fn x_handle(&self) ->
/// Arc<AtomicUsize>` style methods, not just `&AtomicUsize` references.
#[must_use]
pub fn returns_handle_type(sig: &Signature, mutable_types: &[String]) -> bool {
    let ReturnType::Type(_, ty) = &sig.output else {
        return false;
    };
    type_exposes_handle(ty, mutable_types)
}

fn type_exposes_handle(ty: &Type, mutable_types: &[String]) -> bool {
    match ty {
        Type::Path(p) => {
            for seg in &p.path.segments {
                if mutable_types.iter().any(|t| seg.ident == *t) {
                    return true;
                }
                if let PathArguments::AngleBracketed(args) = &seg.arguments {
                    for a in &args.args {
                        if let GenericArgument::Type(t) = a
                            && type_exposes_handle(t, mutable_types)
                        {
                            return true;
                        }
                    }
                }
            }
            false
        }
        Type::Reference(r) => type_exposes_handle(&r.elem, mutable_types),
        _ => false,
    }
}

/// Visit a method body and collect names of `self.X` fields that are written
/// to. Recognized writes:
///   - `self.X = ...` (direct assignment),
///   - `self.X.<writer>(...)` for `<writer>` in the configurable list
///     (`store`, `set`, `swap`, `replace`, `fetch_add`, ...).
#[must_use]
pub fn collect_self_field_writes(method: &ImplItemFn, writer_methods: &[String]) -> Vec<String> {
    struct WriteVisitor<'a> {
        out: Vec<String>,
        writers: &'a [String],
    }

    impl<'ast> Visit<'ast> for WriteVisitor<'_> {
        fn visit_expr_assign(&mut self, ea: &'ast syn::ExprAssign) {
            if let Some(name) = first_self_field(&ea.left) {
                self.out.push(name);
            }
            visit::visit_expr_assign(self, ea);
        }

        fn visit_expr_method_call(&mut self, mc: &'ast syn::ExprMethodCall) {
            let method = mc.method.to_string();
            if self.writers.contains(&method)
                && let Some(name) = first_self_field(&mc.receiver)
            {
                self.out.push(name);
            }
            visit::visit_expr_method_call(self, mc);
        }
    }

    let mut v = WriteVisitor {
        out: Vec::new(),
        writers: writer_methods,
    };
    v.visit_block(&method.block);
    v.out
}

/// One scope (file root or a nested `mod`) with the items declared **directly**
/// in it. Used by checks that match impls against structs in the same module
/// to avoid cross-module name aliasing.
#[derive(Debug)]
pub struct Scope<'a> {
    pub impls: Vec<&'a ItemImpl>,
    /// Module path components, e.g. `["foo", "bar"]`. Empty for file root.
    pub path: Vec<String>,
    pub structs: Vec<&'a syn::ItemStruct>,
}

/// Recursively collect one `Scope` per module level in the file.
#[must_use]
pub fn collect_scopes(file: &File) -> Vec<Scope<'_>> {
    let mut out = Vec::new();
    collect_scope_inner(&file.items, &mut Vec::new(), &mut out);
    out
}

fn collect_scope_inner<'a>(items: &'a [Item], path: &mut Vec<String>, out: &mut Vec<Scope<'a>>) {
    let mut structs: Vec<&'a syn::ItemStruct> = Vec::new();
    let mut impls: Vec<&'a ItemImpl> = Vec::new();
    let mut sub_mods: Vec<(&'a syn::ItemMod, &'a [Item])> = Vec::new();
    for item in items {
        match item {
            Item::Struct(s) => structs.push(s),
            Item::Impl(im) => impls.push(im),
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    sub_mods.push((m, inner));
                }
            }
            _ => {}
        }
    }
    out.push(Scope {
        structs,
        impls,
        path: path.clone(),
    });
    for (m, inner) in sub_mods {
        path.push(m.ident.to_string());
        collect_scope_inner(inner, path, out);
        path.pop();
    }
}

/// Iterate `pub`/restricted methods of an impl block (skipping non-fn items).
pub fn pub_methods(im: &ItemImpl) -> impl Iterator<Item = &ImplItemFn> {
    im.items.iter().filter_map(|it| match it {
        ImplItem::Fn(f) if is_pub_visibility(&f.vis) => Some(f),
        _ => None,
    })
}

fn walk_items(items: &[Item], s: &mut ItemStats) {
    for item in items {
        if item_is_test_only(item) {
            continue;
        }
        match item {
            Item::Struct(_) | Item::Enum(_) | Item::Trait(_) | Item::Type(_) => s.types += 1,
            Item::Fn(_) => s.fns += 1,
            Item::Impl(im) => {
                for it in &im.items {
                    if let ImplItem::Fn(f) = it
                        && !attrs_are_test_only(&f.attrs)
                        && !attrs_have_test_marker(&f.attrs)
                    {
                        s.fns += 1;
                    }
                }
            }
            Item::Mod(m) => {
                if let Some((_, items)) = &m.content {
                    walk_items(items, s);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{count_items, ends_with_segment, matches_ctor, type_weights};

    #[test]
    fn path_matching_respects_segment_boundaries_and_generics() {
        let path: syn::Path = syn::parse_quote!(std::convert::From<u8>);
        assert!(ends_with_segment(&path, "From"));
        assert!(!ends_with_segment(&path, "rom"));
        assert!(matches_ctor("std::boxed::Box::new", "Box::new"));
        assert!(!matches_ctor("OtherBox::new", "Box::new"));
    }

    #[test]
    fn impls_before_nested_declarations_count_once() {
        let file =
            syn::parse_file("impl A { fn f() {} } mod nested { struct A; }").expect("fixture");
        let weights = type_weights(&file);
        assert_eq!(weights["A"].impl_blocks, 1);
        assert_eq!(weights["A"].impl_fns, 1);
    }

    fn stats(source: &str) -> (usize, usize) {
        let file = syn::parse_file(source).expect("fixture parses");
        let s = count_items(&file);
        (s.fns, s.types)
    }

    #[test]
    fn test_items_do_not_count_towards_production_density() {
        let source = "\
struct Real;
impl Real {
    fn one(&self) {}
    #[cfg(test)]
    fn only_under_test(&self) {}
}
#[cfg(test)]
mod tests {
    struct Fixture;
    fn helper() {}
    #[test]
    fn a_case() {}
}
";
        assert_eq!(stats(source), (1, 1));
    }

    #[test]
    fn cfg_test_nested_in_any_retains_production_density() {
        let source = "\
#[cfg(any(test, feature = \"usdt\"))]
fn under_either(&self) {}
fn always(&self) {}
";
        assert_eq!(stats(source), (2, 0));
    }

    #[test]
    fn file_inner_cfg_test_excludes_density_and_type_weights() {
        let source = "#![cfg(test)]\nstruct Fixture;\nimpl Fixture { fn helper(&self) {} }";
        let file = syn::parse_file(source).expect("fixture parses");

        assert_eq!(stats(source), (0, 0));
        assert!(type_weights(&file).is_empty());
    }

    #[test]
    fn test_markers_exclude_functions_without_hiding_annotated_types() {
        let source = r#"
#[some::test]
struct Real;
#[some::test]
impl Real { fn production(&self) {} }
#[test]
fn test_case() {}
#[tokio::test]
async fn async_test_case() {}
"#;
        let file = syn::parse_file(source).expect("fixture parses");
        let weights = type_weights(&file);

        assert_eq!(stats(source), (1, 1));
        assert_eq!(
            (weights["Real"].impl_blocks, weights["Real"].impl_fns),
            (1, 1)
        );
    }

    #[test]
    fn test_only_cfg_excludes_counts_without_hiding_production_branches() {
        let source = r#"
struct Real;
#[cfg(all(
    feature = "fixtures",
    test,
))]
mod fixtures {
    struct Helper;
    fn helper() {}
}
#[cfg(all(test, feature = "fixtures"))]
impl Real { fn helper(&self) {} }
impl Real {
    #[cfg(all(test, feature = "fixtures"))]
    fn helper(&self) {}
    #[cfg(any(test, feature = "runtime"))]
    fn runtime(&self) {}
    #[cfg(not(test))]
    fn production(&self) {}
}
#[cfg_attr(feature = "fixtures", allow(dead_code))]
fn conditional_attribute() {}
"#;
        let file = syn::parse_file(source).expect("fixture parses");
        let weights = type_weights(&file);

        assert_eq!(stats(source), (3, 1));
        assert_eq!(weights.len(), 1);
        assert_eq!(
            (weights["Real"].impl_blocks, weights["Real"].impl_fns),
            (1, 2)
        );
    }

    #[test]
    fn test_items_do_not_weigh_on_production_types() {
        let source = "\
struct Real;
impl Real {
    fn one(&self) {}
    #[cfg(test)]
    fn only_under_test(&self) {}
}
#[cfg(test)]
mod tests {
    struct Fixture;
    impl Fixture {
        fn helper(&self) {}
    }
    impl Real {
        fn test_only(&self) {}
    }
}
";
        let file = syn::parse_file(source).expect("fixture parses");
        let weights = type_weights(&file);

        assert_eq!(weights.keys().collect::<Vec<_>>(), ["Real"]);
        assert_eq!(
            (weights["Real"].impl_blocks, weights["Real"].impl_fns),
            (1, 1)
        );
    }
}
