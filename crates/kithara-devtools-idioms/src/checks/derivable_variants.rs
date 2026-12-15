use anyhow::Result;
use kithara_devtools_ratchet::violation::Violation;

use super::{Check, Context, derivable_support};

pub(crate) struct DerivableVariants;

impl Check<crate::config::IdiomsConfig> for DerivableVariants {
    fn id(&self) -> &'static str {
        "derivable_variants"
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let config = &ctx.config.thresholds.derivable_variants;
        super::runner::DerivableRule {
            id: self.id(),
            enabled: config.enabled,
            severity: config.severity,
        }
        .run(ctx, check_source, |name| {
            format!("enum/list macro {name}: use #[derive(kithara_derive::Variants)]")
        })
    }
}

fn check_source(source: &str) -> Vec<(String, usize)> {
    derivable_support::collect_named_macros(source, |tokens| {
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
