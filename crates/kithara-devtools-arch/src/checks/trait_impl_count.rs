use anyhow::Result;
use kithara_devtools_ratchet::{parse::self_ty_name, violation::Violation};
use syn::Item;

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "trait_impl_count";
}

pub(crate) struct TraitImplCount;

impl Check<crate::config::ArchConfig> for TraitImplCount {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.trait_impl_count;
        super::runner::run_file_count_threshold(
            ctx,
            super::runner::CountThreshold {
                id: consts::ID,
                warn: cfg.warn,
            },
            |items, counts| {
                super::runner::visit_items(items, &mut |item| {
                    let ident = match item {
                        Item::Struct(s) => &s.ident,
                        Item::Enum(e) => &e.ident,
                        Item::Type(t) => &t.ident,
                        _ => return,
                    };
                    counts.entry(ident.to_string()).or_default();
                });
                super::runner::visit_items(items, &mut |item| {
                    if let Item::Impl(im) = item
                        && im.trait_.is_some()
                        && let Some(name) = self_ty_name(&im.self_ty)
                        && let Some(count) = counts.get_mut(&name)
                    {
                        *count += 1;
                    }
                });
            },
            |name, n| {
                format!(
                    "{name}: {n} trait impls in this file (warn threshold {}); \
                     consider splitting roles via wrapper/embedded types",
                    cfg.warn
                )
            },
        )
    }
}
