use std::collections::BTreeSet;

use anyhow::Result;
use kithara_devtools_ratchet::{
    exclude::{attrs_are_test_only, item_is_test_only},
    violation::Violation,
    walker::relative_to,
};
use syn::{Item, ItemMacro, Type};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "no_lib_statics";
}

pub(crate) struct NoLibStatics;

impl Check<crate::config::ArchConfig> for NoLibStatics {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.no_lib_statics;
        let exempt: BTreeSet<&str> = cfg.exempt_crates.iter().map(String::as_str).collect();
        let mut violations = Vec::new();

        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path);
            let key = rel.to_string_lossy().replace('\\', "/");
            if is_main_or_bin(rel) || crate_is_exempt(rel, &exempt) {
                continue;
            }
            let Some(parsed) = ctx.parsed_file(path)? else {
                continue;
            };
            let file = &parsed;
            if attrs_are_test_only(&file.attrs) {
                continue;
            }
            let mut hits: Vec<String> = Vec::new();
            walk(&file.items, &mut hits);

            for label in hits {
                violations.push(Violation::warn(
                    consts::ID,
                    format!("{key}::{label}"),
                    format!(
                        "{label}: hidden global in library code; pass the singleton \
                         from the top of the app via config / constructor"
                    ),
                ));
            }
        }
        Ok(violations)
    }
}

fn walk(items: &[Item], out: &mut Vec<String>) {
    for item in items {
        if item_is_test_only(item) {
            continue;
        }
        match item {
            Item::Static(s) => {
                out.push(format!("static {}", s.ident));
            }
            Item::Const(c) if type_is_global_holder(&c.ty) => {
                out.push(format!("const {}", c.ident));
            }
            Item::Macro(m) if is_lazy_static_macro(m) => {
                out.push(macro_label(m));
            }
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    walk(inner, out);
                }
            }
            _ => {}
        }
    }
}

fn is_main_or_bin(rel: &std::path::Path) -> bool {
    rel.file_name().and_then(|f| f.to_str()) == Some("main.rs")
}

fn crate_is_exempt(rel: &std::path::Path, exempt: &BTreeSet<&str>) -> bool {
    let mut comps = rel.components();
    if comps.next().and_then(|c| c.as_os_str().to_str()) != Some("crates") {
        return true;
    }
    let Some(crate_name) = comps
        .next()
        .and_then(|c| c.as_os_str().to_str().map(String::from))
    else {
        return true;
    };
    exempt.contains(crate_name.as_str())
}

fn type_is_global_holder(ty: &Type) -> bool {
    let Type::Path(p) = ty else { return false };
    p.path.segments.iter().any(|s| {
        matches!(
            s.ident.to_string().as_str(),
            "OnceLock" | "OnceCell" | "LazyLock" | "Lazy"
        )
    })
}

fn is_lazy_static_macro(m: &ItemMacro) -> bool {
    let path = &m.mac.path;
    path.segments
        .last()
        .is_some_and(|s| s.ident == "lazy_static")
}

fn macro_label(m: &ItemMacro) -> String {
    let name = m
        .mac
        .path
        .segments
        .last()
        .map_or_else(|| "?".to_string(), |s| s.ident.to_string());
    format!("{name}!{{...}}")
}

#[cfg(test)]
mod tests {
    use super::walk;

    #[test]
    fn global_findings_follow_production_reachability() {
        let file = syn::parse_file(
            r#"
static PRODUCTION: u8 = 0;
#[cfg(all(
    test,
    feature = "fixtures",
))]
mod fixtures {
    static FIXTURE: u8 = 0;
    mod nested { static NESTED: u8 = 0; }
}
#[cfg(test)]
static FIXTURE: u8 = 0;
#[cfg(all(test, feature = "fixtures"))]
const HELPER: OnceLock<u8> = OnceLock::new();
#[cfg(test)]
lazy_static! { static ref LAZY_FIXTURE: u8 = 0; }
#[cfg(any(test, feature = "runtime"))]
static RUNTIME: u8 = 0;
#[cfg(not(test))]
static PRODUCTION_BRANCH: u8 = 0;
"#,
        )
        .expect("fixture parses");
        let mut findings = Vec::new();
        walk(&file.items, &mut findings);

        assert_eq!(
            findings,
            [
                "static PRODUCTION",
                "static RUNTIME",
                "static PRODUCTION_BRANCH"
            ]
        );
    }
}
