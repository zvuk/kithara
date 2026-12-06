use anyhow::Result;
use kithara_devtools_ratchet::{
    parse::{qualified, self_ty_name},
    violation::Violation,
    walker::relative_to,
};
use syn::{Generics, ImplItem, Item, ItemImpl};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "generic_param_count";
}

pub(crate) struct GenericParamCount;

impl Check<crate::config::ArchConfig> for GenericParamCount {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.generic_param_count;
        let mut violations = Vec::new();

        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(parsed) = ctx.parsed_file(path)? else {
                continue;
            };
            let file = &parsed;
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");

            let mut hits: Vec<Hit> = Vec::new();
            walk_items(&file.items, &mut Vec::new(), &mut hits);

            for h in hits {
                let key = format!("{rel}::{label}", label = h.label);
                if h.params >= cfg.warn_params {
                    violations.push(Violation::warn(
                        consts::ID,
                        key.clone(),
                        format!(
                            "{l}: {n} generic parameters (warn threshold {th}); narrow the \
                             abstraction or pick a concrete shape",
                            l = h.label,
                            n = h.params,
                            th = cfg.warn_params
                        ),
                    ));
                }
                if h.where_bounds >= cfg.warn_where {
                    violations.push(Violation::warn(
                        consts::ID,
                        key,
                        format!(
                            "{l}: {n} where-clause predicates (warn threshold {th}); \
                             collapse into a sealed/narrower trait",
                            l = h.label,
                            n = h.where_bounds,
                            th = cfg.warn_where
                        ),
                    ));
                }
            }
        }
        Ok(violations)
    }
}

struct Hit {
    label: String,
    params: usize,
    where_bounds: usize,
}

fn walk_items(items: &[Item], scope: &mut Vec<String>, out: &mut Vec<Hit>) {
    for item in items {
        match item {
            Item::Fn(f) => push(out, scope, &f.sig.ident.to_string(), &f.sig.generics),
            Item::Struct(s) => push(out, scope, &s.ident.to_string(), &s.generics),
            Item::Enum(e) => push(out, scope, &e.ident.to_string(), &e.generics),
            Item::Trait(t) => push(out, scope, &t.ident.to_string(), &t.generics),
            Item::Type(t) => push(out, scope, &t.ident.to_string(), &t.generics),
            Item::Impl(im) => walk_impl(im, scope, out),
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    scope.push(m.ident.to_string());
                    walk_items(inner, scope, out);
                    scope.pop();
                }
            }
            _ => {}
        }
    }
}

fn walk_impl(im: &ItemImpl, scope: &[String], out: &mut Vec<Hit>) {
    let owner = self_ty_name(&im.self_ty).unwrap_or_else(|| "?".to_string());
    for it in &im.items {
        if let ImplItem::Fn(f) = it {
            push(
                out,
                scope,
                &format!("{owner}::{}", f.sig.ident),
                &f.sig.generics,
            );
        }
    }
}

fn push(out: &mut Vec<Hit>, scope: &[String], name: &str, g: &Generics) {
    let params = g.params.len();
    let where_bounds = g.where_clause.as_ref().map_or(0, |w| w.predicates.len());
    if params == 0 && where_bounds == 0 {
        return;
    }
    out.push(Hit {
        params,
        where_bounds,
        label: qualified(scope, name),
    });
}
