use anyhow::Result;
use kithara_devtools_ratchet::{parse::is_strict_pub, violation::Violation};
use syn::Item;

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "pub_struct_open_fields";
}

pub(crate) struct PubStructOpenFields;

impl Check<crate::config::ArchConfig> for PubStructOpenFields {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.pub_struct_open_fields;
        super::runner::run_file_count_threshold(
            ctx,
            super::runner::CountThreshold {
                id: consts::ID,
                warn: cfg.warn,
            },
            |items, counts| {
                super::runner::visit_items(items, &mut |item| {
                    if let Item::Struct(s) = item
                        && is_strict_pub(&s.vis)
                    {
                        let n = s.fields.iter().filter(|f| is_strict_pub(&f.vis)).count();
                        if n > 0 {
                            counts.insert(s.ident.to_string(), n);
                        }
                    }
                });
            },
            |name, n| {
                format!(
                    "{name}: {n} pub fields on a pub struct (warn threshold {}); \
                     consider a builder, encapsulated setters, or grouping into \
                     a typed value",
                    cfg.warn
                )
            },
        )
    }
}
