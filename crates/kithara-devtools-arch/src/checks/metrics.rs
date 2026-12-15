use kithara_devtools_ratchet::{
    exclude::{attrs_are_test_only, attrs_have_test_marker, item_is_test_only},
    parse::{qualified, self_ty_name},
};
use syn::{Block, ImplItem, ImplItemFn, Item, ItemImpl, Signature};

pub(super) fn walk_impl_fns(
    im: &ItemImpl,
    scope: &[String],
    skip_tests: bool,
    mut visit_fn: impl FnMut(String, &ImplItemFn),
) {
    let owner = self_ty_name(&im.self_ty).unwrap_or_else(|| "?".to_string());
    for it in &im.items {
        let ImplItem::Fn(f) = it else {
            continue;
        };
        if skip_tests && (attrs_are_test_only(&f.attrs) || attrs_have_test_marker(&f.attrs)) {
            continue;
        }
        visit_fn(qualified(scope, &format!("{owner}::{}", f.sig.ident)), f);
    }
}

pub(super) fn walk_fn_items<T>(
    items: &[Item],
    skip_tests: bool,
    mut visit_fn: impl FnMut(String, &Signature, &Block, &mut Vec<T>),
) -> Vec<T> {
    let mut out = Vec::new();
    walk_scoped(
        items,
        skip_tests,
        &mut Vec::new(),
        &mut |label, sig, block| {
            visit_fn(label, sig, block, &mut out);
        },
    );
    out
}

fn walk_scoped(
    items: &[Item],
    skip_tests: bool,
    scope: &mut Vec<String>,
    visit_fn: &mut dyn FnMut(String, &Signature, &Block),
) {
    for item in items {
        if skip_tests && item_is_test_only(item) {
            continue;
        }
        match item {
            Item::Fn(f) => {
                visit_fn(qualified(scope, &f.sig.ident.to_string()), &f.sig, &f.block);
            }
            Item::Impl(im) => {
                walk_impl_fns(im, scope, skip_tests, |label, f| {
                    visit_fn(label, &f.sig, &f.block);
                });
            }
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    scope.push(m.ident.to_string());
                    walk_scoped(inner, skip_tests, scope, visit_fn);
                    scope.pop();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::walk_fn_items;

    fn labels(source: &str, skip_tests: bool) -> Vec<String> {
        let file = syn::parse_file(source).expect("fixture parses");
        walk_fn_items(&file.items, skip_tests, |label, _, _, out| {
            out.push(label);
        })
    }

    const FIXTURE: &str = r#"
fn free() {}
impl Owner {
    fn method(&self) {}
    #[cfg(test)]
    fn test_method(&self) {}
}
mod nested {
    fn inner() {}
    #[cfg(test)]
    fn test_inner() {}
}
#[cfg(test)]
fn test_free() {}
#[cfg(test)]
impl Owner {
    fn skipped_impl(&self) {}
}
"#;

    #[test]
    fn skip_tests_true_omits_test_only_fns_methods_and_mods() {
        assert_eq!(
            labels(FIXTURE, true),
            [
                "free".to_string(),
                "Owner::method".to_string(),
                "nested::inner".to_string(),
            ]
        );
    }

    #[test]
    fn skip_tests_false_visits_every_fn_method_and_mod() {
        assert_eq!(
            labels(FIXTURE, false),
            [
                "free".to_string(),
                "Owner::method".to_string(),
                "Owner::test_method".to_string(),
                "nested::inner".to_string(),
                "nested::test_inner".to_string(),
                "test_free".to_string(),
                "Owner::skipped_impl".to_string(),
            ]
        );
    }
}
