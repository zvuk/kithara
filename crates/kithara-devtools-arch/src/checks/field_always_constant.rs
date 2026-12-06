//! Finds private fields whose struct literals always use the same expression.
//!
//! Direct and compound assignments suppress a finding by crate and field name.
//! A same-named field assigned on another struct in that crate can therefore
//! cause a false negative, which is safer for this warning than suggesting
//! removal of a live field. Mutations through calls such as `mem::take` and
//! `mem::replace` are not tracked.
use anyhow::Result;
use kithara_devtools_ratchet::{
    suppress::Suppressions, violation::Violation, walker::compile_globs,
};

use super::{
    Check, Context,
    struct_index::{
        LiteralSite, WorkspaceStructIndex, build_index, crate_name_from_rel, full_literal_sites,
    },
};

pub(crate) mod consts {
    pub(crate) const ID: &str = "field_always_constant";
}

pub(crate) struct FieldAlwaysConstant;

impl Check<crate::config::ArchConfig> for FieldAlwaysConstant {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.field_always_constant;
        let exempt = compile_globs(&cfg.exempt_files);
        let idx = build_index(ctx, &exempt)?;
        let mut out = Vec::new();
        emit(&idx, cfg.min_call_sites, &mut out);
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
}

fn emit(idx: &WorkspaceStructIndex, min_call_sites: usize, out: &mut Vec<Violation>) {
    let empty = Suppressions::default();
    for (identity, info) in &idx.structs {
        let name = &info.name;
        if info.is_pub {
            continue;
        }
        let Some(sites) = idx.literals.get(identity) else {
            continue;
        };
        let full_sites = full_literal_sites(sites);
        if full_sites.len() < min_call_sites {
            continue;
        }
        for field in &info.field_names {
            let assigned = crate_name_from_rel(&info.rel)
                .and_then(|crate_name| idx.assigned_fields.get(crate_name))
                .is_some_and(|fields| fields.contains(field));
            if assigned {
                continue;
            }
            let Some(value) = constant_value(field, &full_sites) else {
                continue;
            };
            let sup = idx.suppressions.get(&info.rel).unwrap_or(&empty);
            if sup.is_suppressed(info.line, consts::ID) {
                continue;
            }
            let key = format!("{}:{}:{}::{}", info.rel, info.line, name, field);
            out.push(Violation::warn(
                consts::ID,
                key,
                format!(
                    "field `{name}.{field}` is initialised with `{value}` at every \
                     ({sites}) call site — fold it into a constant or method, or \
                     drop the field if it's redundant",
                    sites = full_sites.len(),
                ),
            ));
        }
    }
}

/// Returns the expression shared by every assignment to `field`, or `None`
/// for differing expressions, missing fields, or no sites. Shorthand fields
/// carry local values despite textual agreement, so they are excluded.
/// Trivial defaults carry no per-site information; requiring struct update
/// syntax would be invalid for types without `Default`. `PhantomData` tracks
/// type parameters and variance rather than a foldable runtime value.
fn constant_value(field: &str, sites: &[&LiteralSite]) -> Option<String> {
    let mut shared: Option<&str> = None;
    for site in sites {
        let value = site.field_exprs.get(field)?;
        if is_no_information_expr(value, field) {
            return None;
        }
        match shared {
            None => shared = Some(value.as_str()),
            Some(prev) if prev == value.as_str() => {}
            Some(_) => return None,
        }
    }
    shared.map(str::to_string)
}

fn is_no_information_expr(expr: &str, field: &str) -> bool {
    if expr == field {
        return true;
    }
    let trimmed = expr.replace(' ', "");
    trimmed == "Default::default()"
        || trimmed == "Vec::new()"
        || trimmed == "HashMap::new()"
        || trimmed == "HashSet::new()"
        || trimmed == "PhantomData"
        || trimmed.ends_with("::default()")
        || trimmed.ends_with("::new()")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::build_index_from_source;

    fn count(src: &str, min: usize) -> usize {
        let idx = build_index_from_source(src);
        let mut out = Vec::new();
        emit(&idx, min, &mut out);
        out.len()
    }

    fn keys(src: &str, min: usize) -> Vec<String> {
        let idx = build_index_from_source(src);
        let mut out = Vec::new();
        emit(&idx, min, &mut out);
        out.into_iter().map(|v| v.key).collect()
    }

    #[test]
    fn root_attributes_keep_field_checker_identity() {
        let source = r#"
            #![forbid(unsafe_code)]
            #![cfg_attr(all(rtsan, not(rtsan_standalone)),
                cfg_attr(feature = "nightly", feature(sanitize)))]
            struct Meter { value: u32 }
            #[inline]
            fn first() -> Meter { Meter { value: 7 } }
            impl Meter {
                #[inline(always)]
                fn second() -> Self { Self { value: 7 } }
                #[track_caller]
                fn third() -> Self { Self { value: 7 } }
            }
        "#;
        assert_eq!(count(source, 3), 1);
    }

    #[test]
    fn field_always_zero_flagged() {
        let src = r#"
            pub(crate) struct Ev { id: u32, kind: u32 }
            fn a() -> Ev { Ev { id: 0, kind: 1 } }
            fn b() -> Ev { Ev { id: 0, kind: 2 } }
            fn c() -> Ev { Ev { id: 0, kind: 3 } }
        "#;
        assert_eq!(count(src, 3), 1);
    }

    #[test]
    fn mutated_field_not_flagged() {
        let src = r#"
            pub(crate) struct E { field: u32, kind: u32 }
            fn a() -> E { E { field: 0, kind: 1 } }
            fn b() -> E { E { field: 0, kind: 2 } }
            fn c() -> E { E { field: 0, kind: 3 } }
            fn mutate(mut x: E, other: u32) { x.field = other; }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn constant_field_still_flagged() {
        let src = r#"
            pub(crate) struct E { mutated: u32, constant: u32, kind: u32 }
            fn a() -> E { E { mutated: 0, constant: 7, kind: 1 } }
            fn b() -> E { E { mutated: 0, constant: 7, kind: 2 } }
            fn c() -> E { E { mutated: 0, constant: 7, kind: 3 } }
            fn mutate(mut x: E, other: u32) { x.mutated = other; }
        "#;
        let ks = keys(src, 3);
        assert_eq!(ks.len(), 1, "{ks:?}");
        assert!(ks[0].ends_with("E::constant"), "{ks:?}");
    }

    #[test]
    fn compound_assignment_counts() {
        let src = r#"
            pub(crate) struct E { count: u32, kind: u32 }
            fn a() -> E { E { count: 0, kind: 1 } }
            fn b() -> E { E { count: 0, kind: 2 } }
            fn c() -> E { E { count: 0, kind: 3 } }
            fn increment(mut x: E) { x.count += 1; }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn nested_receiver_assignment_counts() {
        let src = r#"
            pub(crate) struct Inner { field: u32, kind: u32 }
            struct Outer { inner: Inner }
            fn a() -> Inner { Inner { field: 0, kind: 1 } }
            fn b() -> Inner { Inner { field: 0, kind: 2 } }
            fn c() -> Inner { Inner { field: 0, kind: 3 } }
            impl Outer {
                fn mutate(&mut self, value: u32) { self.inner.field = value; }
            }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn task_id_equals_seek_epoch_pattern_flagged_per_field() {
        let src = r#"
            pub(crate) struct E { task_id: u64, seek_epoch: u64, kind: u32 }
            fn a(epoch: u64) -> E { E { task_id: epoch, seek_epoch: epoch, kind: 1 } }
            fn b(epoch: u64) -> E { E { task_id: epoch, seek_epoch: epoch, kind: 2 } }
            fn c(epoch: u64) -> E { E { task_id: epoch, seek_epoch: epoch, kind: 3 } }
        "#;
        let ks = keys(src, 3);
        assert!(ks.iter().any(|k| k.ends_with("E::task_id")), "{ks:?}");
        assert!(ks.iter().any(|k| k.ends_with("E::seek_epoch")), "{ks:?}");
    }

    #[test]
    fn varying_field_clean() {
        let src = r#"
            pub(crate) struct E { id: u32, kind: u32 }
            fn a() -> E { E { id: 0, kind: 1 } }
            fn b() -> E { E { id: 1, kind: 2 } }
            fn c() -> E { E { id: 2, kind: 3 } }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn under_min_call_sites_skipped() {
        let src = r#"
            pub(crate) struct E { id: u32, kind: u32 }
            fn a() -> E { E { id: 0, kind: 1 } }
            fn b() -> E { E { id: 0, kind: 2 } }
        "#;
        assert_eq!(count(src, 3), 0);
        assert_eq!(count(src, 2), 1);
    }

    #[test]
    fn rest_spread_sites_excluded() {
        let src = r#"
            pub(crate) struct E { id: u32, kind: u32 }
            fn a() -> E { E { id: 0, kind: 1 } }
            fn b() -> E { E { id: 0, kind: 2 } }
            fn c(base: E) -> E { E { id: 0, ..base } }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn pub_struct_skipped() {
        let src = r#"
            pub struct E { id: u32, kind: u32 }
            fn a() -> E { E { id: 0, kind: 1 } }
            fn b() -> E { E { id: 0, kind: 2 } }
            fn c() -> E { E { id: 0, kind: 3 } }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn shorthand_is_no_information_skipped() {
        let src = r#"
            pub(crate) struct E { id: u32, kind: u32 }
            fn a() -> E { let id = 0; E { id, kind: 1 } }
            fn b() -> E { let id = 0; E { id, kind: 2 } }
            fn c() -> E { let id = 0; E { id, kind: 3 } }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn trivial_default_skipped() {
        let src = r#"
            pub(crate) struct E { items: Vec<u32>, cfg: Cfg, kind: u32 }
            fn a() -> E { E { items: Vec::new(), cfg: Cfg::default(), kind: 1 } }
            fn b() -> E { E { items: Vec::new(), cfg: Cfg::default(), kind: 2 } }
            fn c() -> E { E { items: Vec::new(), cfg: Cfg::default(), kind: 3 } }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn phantom_data_skipped() {
        let src = r#"
            pub(crate) struct E<S> { _phase: PhantomData<S>, kind: u32 }
            fn a() -> E<A> { E { _phase: PhantomData, kind: 1 } }
            fn b() -> E<A> { E { _phase: PhantomData, kind: 2 } }
            fn c() -> E<A> { E { _phase: PhantomData, kind: 3 } }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn same_named_structs_keep_their_own_literal_sites() {
        let src = r#"
            mod first {
                struct Meter { value: u32 }
                fn a() -> Meter { Meter { value: 7 } }
                fn b() -> Meter { Meter { value: 7 } }
                fn c() -> Meter { Meter { value: 7 } }
            }
            mod second {
                struct Meter { value: u32 }
                fn a() -> Meter { Meter { value: 1 } }
                fn b() -> Meter { Meter { value: 2 } }
                fn c() -> Meter { Meter { value: 3 } }
            }
        "#;
        assert_eq!(count(src, 3), 1);
    }

    #[test]
    fn self_literals_belong_to_the_enclosing_impl() {
        let src = r#"
            struct Meter { value: u32 }
            impl Meter {
                fn a() -> Self { Self { value: 7 } }
                fn b() -> Self { Self { value: 7 } }
                fn c() -> Self { Self { value: 7 } }
            }
        "#;
        assert_eq!(count(src, 3), 1);
    }

    #[test]
    fn local_type_bindings_do_not_credit_a_module_declaration() {
        let src = r#"
            struct Meter { value: u32 }
            fn a() { struct Meter { value: u32 } let x = Meter { value: 7 }; }
            fn b() { struct Meter { value: u32 } let x = Meter { value: 7 }; }
            fn c() { struct Meter { value: u32 } let x = Meter { value: 7 }; }
        "#;
        assert_eq!(count(src, 3), 0);
    }

    #[test]
    fn explicit_paths_keep_identity_with_unknown_local_imports() {
        let src = r#"
            struct Meter { value: u32 }
            mod unknown { pub struct Other; }
            fn a() { use crate::unknown::*; let x = crate::Meter { value: 7 }; }
            fn b() { use crate::unknown::*; let x = crate::Meter { value: 7 }; }
            fn c() { use crate::unknown::*; let x = crate::Meter { value: 7 }; }
        "#;
        assert_eq!(count(src, 3), 1);
    }

    fn assert_opaque_literals_not_credited(source: &str) {
        let idx = build_index_from_source(source);
        assert!(idx.literals.values().all(Vec::is_empty));
        let mut findings = Vec::new();
        emit(&idx, 3, &mut findings);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn opaque_free_function_body_does_not_credit_literal_sites() {
        assert_opaque_literals_not_credited(
            r#"
            struct Meter { value: u32 }
            #[rewrite]
            fn three() {
                let _ = crate::Meter { value: 7 };
                let _ = crate::Meter { value: 7 };
                let _ = crate::Meter { value: 7 };
            }
        "#,
        );
    }

    #[test]
    fn opaque_impl_body_does_not_credit_literal_sites() {
        assert_opaque_literals_not_credited(
            r#"
            struct Meter { value: u32 }
            struct Owner;
            #[rewrite]
            impl Owner {
                fn three() {
                    let _ = crate::Meter { value: 7 };
                    let _ = crate::Meter { value: 7 };
                    let _ = crate::Meter { value: 7 };
                }
            }
        "#,
        );
    }

    #[test]
    fn opaque_method_body_does_not_credit_literal_sites() {
        assert_opaque_literals_not_credited(
            r#"
            struct Meter { value: u32 }
            struct Owner;
            impl Owner {
                #[rewrite]
                fn three() {
                    let _ = crate::Meter { value: 7 };
                    let _ = crate::Meter { value: 7 };
                    let _ = crate::Meter { value: 7 };
                }
            }
        "#,
        );
    }

    #[test]
    fn ordinary_cfg_function_impl_and_method_keep_literal_sites() {
        let src = r#"
            struct Meter { value: u32 }
            struct Owner;
            #[cfg(feature = "optional")]
            fn first() { let _ = crate::Meter { value: 7 }; }
            #[cfg(feature = "optional")]
            impl Owner {
                #[cfg(feature = "optional")]
                fn second() {
                    let _ = crate::Meter { value: 7 };
                    let _ = crate::Meter { value: 7 };
                }
            }
        "#;
        assert_eq!(count(src, 3), 1);
    }
}
