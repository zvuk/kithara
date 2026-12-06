use std::collections::BTreeMap;

use anyhow::Result;
use kithara_devtools_ratchet::{parse::is_strict_pub, violation::Violation, walker::relative_to};
use syn::{Fields, Item, ItemStruct};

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
        let mut violations = Vec::new();

        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(parsed) = ctx.parsed_file(path)? else {
                continue;
            };
            let file = &parsed;
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");

            let mut hits: BTreeMap<String, usize> = BTreeMap::new();
            collect(&file.items, &mut hits);

            for (name, n) in &hits {
                if *n >= cfg.warn {
                    let key = format!("{rel}::{name}");
                    let msg = format!(
                        "{name}: {n} pub fields on a pub struct (warn threshold {}); \
                         consider a builder, encapsulated setters, or grouping into \
                         a typed value",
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
            Item::Struct(s) if is_strict_pub(&s.vis) => {
                let n = count_pub_fields(s);
                if n > 0 {
                    out.insert(s.ident.to_string(), n);
                }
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

fn count_pub_fields(s: &ItemStruct) -> usize {
    match &s.fields {
        Fields::Named(n) => n.named.iter().filter(|f| is_strict_pub(&f.vis)).count(),
        Fields::Unnamed(u) => u.unnamed.iter().filter(|f| is_strict_pub(&f.vis)).count(),
        Fields::Unit => 0,
    }
}
