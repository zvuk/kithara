use std::collections::BTreeMap;

use anyhow::Result;
use kithara_devtools_ratchet::{violation::Violation, walker::relative_to};
use syn::{Item, ItemTrait, TraitItem};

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
        let mut violations = Vec::new();

        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(parsed) = ctx.parsed_file(path)? else {
                continue;
            };
            let file = &parsed;
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");

            let mut traits: BTreeMap<String, usize> = BTreeMap::new();
            collect(&file.items, &mut traits);

            for (name, count) in &traits {
                if *count >= cfg.warn {
                    let key = format!("{rel}::{name}");
                    let msg = format!(
                        "{name}: {count} methods (warn threshold {}); split into smaller \
                         single-purpose traits",
                        cfg.warn
                    );
                    violations.push(Violation::warn(consts::ID, key, msg));
                }
            }
        }
        Ok(violations)
    }
}

fn collect(items: &[Item], out: &mut BTreeMap<String, usize>) {
    for item in items {
        match item {
            Item::Trait(t) => {
                out.insert(t.ident.to_string(), count_methods(t));
            }
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect(inner, out);
                }
            }
            _ => {}
        }
    }
}

fn count_methods(t: &ItemTrait) -> usize {
    t.items
        .iter()
        .filter(|i| matches!(i, TraitItem::Fn(_)))
        .count()
}
