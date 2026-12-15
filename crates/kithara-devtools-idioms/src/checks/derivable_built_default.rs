use anyhow::Result;
use kithara_devtools_ratchet::violation::Violation;
use syn::{Expr, Stmt};

use super::{Check, Context};

pub(crate) struct DerivableBuiltDefault;

impl Check<crate::config::IdiomsConfig> for DerivableBuiltDefault {
    fn id(&self) -> &'static str {
        "derivable_built_default"
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let config = &ctx.config.thresholds.derivable_built_default;
        super::runner::DerivableRule {
            id: self.id(),
            enabled: config.enabled,
            severity: config.severity,
        }
        .run(ctx, check_source, |name| {
            format!(
                "builder-backed Default for {name}: use #[derive(kithara_derive::BuiltDefault)]"
            )
        })
    }
}

fn check_source(source: &str) -> Vec<(String, usize)> {
    super::derivable_support::default_impl_findings(source, builder_build)
}

fn builder_build(statements: &[Stmt]) -> bool {
    let [Stmt::Expr(Expr::MethodCall(build), None)] = statements else {
        return false;
    };
    build.method == "build"
        && build.args.is_empty()
        && matches!(&*build.receiver, Expr::Call(builder)
            if builder.args.is_empty()
                && matches!(&*builder.func, Expr::Path(path)
                    if path.path.segments.len() == 2
                        && path.path.segments.first().is_some_and(|segment| segment.ident == "Self")
                        && path.path.segments.last().is_some_and(|segment| segment.ident == "builder")))
}

#[cfg(test)]
mod tests {
    use super::check_source;

    #[test]
    fn reports_plain_builder_default() {
        assert_eq!(
            check_source(
                "impl Default for Config { fn default() -> Self { Self::builder().build() } }"
            )
            .len(),
            1
        );
    }

    #[test]
    fn ignores_builder_with_policy_calls() {
        assert!(check_source("impl<B: Default> Default for Config<B> { fn default() -> Self { Self::builder().backend(B::default()).build() } }").is_empty());
    }
}
