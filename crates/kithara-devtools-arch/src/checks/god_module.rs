use anyhow::Result;
use kithara_devtools_context::common::scope::package_for_path;
use kithara_devtools_ratchet::{parse::is_pub_visibility, violation::Violation};
use syn::{File, Item};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "god_module";
}

pub(crate) struct GodModule;

impl Check<crate::config::ArchConfig> for GodModule {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.god_module;
        super::runner::run_parsed_files(ctx, |path, rel, file, violations| {
            let warn = package_for_path(ctx.metadata, path)
                .and_then(|package| cfg.overrides.get(package.name.as_str()))
                .copied()
                .unwrap_or(cfg.warn);

            let count = count_pub_items_top_level(file);
            if count >= warn {
                violations.push(Violation::warn(
                    consts::ID,
                    rel.to_owned(),
                    format!("{count} pub/pub(crate) items in one module (warn threshold {warn})"),
                ));
            }
            Ok(())
        })
    }
}

fn count_pub_items_top_level(file: &File) -> usize {
    file.items.iter().filter(|i| is_pub_item(i)).count()
}

const fn is_pub_item(item: &Item) -> bool {
    match item {
        Item::Struct(s) => is_pub_visibility(&s.vis),
        Item::Enum(e) => is_pub_visibility(&e.vis),
        Item::Trait(t) => is_pub_visibility(&t.vis),
        Item::Fn(f) => is_pub_visibility(&f.vis),
        Item::Type(t) => is_pub_visibility(&t.vis),
        Item::Const(c) => is_pub_visibility(&c.vis),
        Item::Static(s) => is_pub_visibility(&s.vis),
        Item::Macro(m) => m.ident.is_some(),
        _ => false,
    }
}
