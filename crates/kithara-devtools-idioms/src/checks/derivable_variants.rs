use std::fs;

use anyhow::Result;
use kithara_devtools_ratchet::violation::{Severity, Violation};

use super::{Check, Context, derivable_support::macro_vocabulary};

pub(crate) struct DerivableVariants;

impl Check<crate::config::IdiomsConfig> for DerivableVariants {
    fn id(&self) -> &'static str {
        "derivable_variants"
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let config = &ctx.config.thresholds.derivable_variants;
        if !config.enabled {
            return Ok(Vec::new());
        }
        ctx.scan.check_rust_files(ctx.scope, |path, relative, out| {
            let source = fs::read_to_string(path)?;
            let relative = relative.to_string_lossy();
            for (name, line) in check_source(&source) {
                let key = format!("{relative}:{line}:0");
                let message =
                    format!("enum/list macro {name}: use #[derive(kithara_derive::Variants)]");
                out.push(Severity::from(config.severity).violation(self.id(), key, message));
            }
            Ok(())
        })
    }
}

fn check_source(source: &str) -> Vec<(String, usize)> {
    macro_vocabulary(source, |tokens| {
        tokens.contains("enum") && tokens.contains("const ALL")
    })
}

#[cfg(test)]
mod tests {
    use super::check_source;

    #[test]
    fn reports_one_list_for_an_enum_and_all() {
        assert_eq!(check_source("macro_rules! values { ($($v:ident),*) => { enum Value { $($v),* } impl Value { const ALL: &'static [Self] = &[$(Self::$v),*]; } } }").len(), 1);
    }

    #[test]
    fn ignores_cross_schema_macros() {
        assert!(
            check_source(
                "macro_rules! values { ($($v:ident),*) => { struct Doc { $($v: String),* } } }"
            )
            .is_empty()
        );
    }

    #[test]
    fn reports_a_macro_in_a_test_module() {
        assert_eq!(check_source("#[cfg(test)] mod tests { macro_rules! values { ($($v:ident),*) => { enum Value { $($v),* } impl Value { const ALL: &'static [Self] = &[$(Self::$v),*]; } } } }").len(), 1);
    }
}
