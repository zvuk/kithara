use anyhow::Result;
use kithara_devtools_ratchet::violation::Violation;
use syn::{Item, TraitItem};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "god_trait";
}

pub(crate) struct GodTrait;

impl Check<crate::config::ArchConfig> for GodTrait {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.god_trait;
        super::runner::run_file_count_threshold(
            ctx,
            super::runner::CountThreshold {
                id: consts::ID,
                warn: cfg.warn,
            },
            |items, counts| {
                super::runner::visit_items(items, &mut |item| {
                    if let Item::Trait(t) = item {
                        let count = t
                            .items
                            .iter()
                            .filter(|i| matches!(i, TraitItem::Fn(_)))
                            .count();
                        counts.insert(t.ident.to_string(), count);
                    }
                });
            },
            |name, count| {
                format!(
                    "{name}: {count} methods (warn threshold {}); split into smaller \
                     single-purpose traits",
                    cfg.warn
                )
            },
        )
    }
}
