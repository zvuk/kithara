use std::fs;

use anyhow::Result;
use kithara_devtools_ratchet::violation::{Severity, Violation};
use syn::{Expr, ImplItem, Lit, Stmt};

use super::{Check, Context, derivable_support::check_impls};

pub(crate) struct DerivableDebug;

impl Check<crate::config::IdiomsConfig> for DerivableDebug {
    fn id(&self) -> &'static str {
        "derivable_debug"
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let config = &ctx.config.thresholds.derivable_debug;
        if !config.enabled {
            return Ok(Vec::new());
        }
        ctx.scan.check_rust_files(ctx.scope, |path, relative, out| {
            let source = fs::read_to_string(path)?;
            let relative = relative.to_string_lossy();
            for (name, line) in check_source(&source) {
                let key = format!("{relative}:{line}:0");
                let message =
                    format!("mechanical Debug for {name}: use std or derive_more::Debug instead");
                out.push(Severity::from(config.severity).violation(self.id(), key, message));
            }
            Ok(())
        })
    }
}

fn check_source(source: &str) -> Vec<(String, usize)> {
    check_impls(source, "Debug", |implementation| {
        implementation.items.len() == 1
            && implementation.items.iter().any(|item| {
                matches!(item, ImplItem::Fn(function) if function.sig.ident == "fmt" && mechanical(&function.block.stmts))
            })
    })
}

fn mechanical(statements: &[Stmt]) -> bool {
    let [Stmt::Expr(expression, None)] = statements else {
        return false;
    };
    match expression {
        Expr::MethodCall(call) if call.args.len() == 1 => {
            (call.method == "fmt" && rooted_in_self(&call.receiver))
                || (call.method == "write_str"
                    && matches!(call.args.first(), Some(Expr::Lit(lit)) if matches!(lit.lit, Lit::Str(_))))
        }
        _ => false,
    }
}

fn rooted_in_self(expression: &Expr) -> bool {
    match expression {
        Expr::Field(field) => rooted_in_self(&field.base),
        Expr::MethodCall(call) => rooted_in_self(&call.receiver),
        Expr::Path(path) => path.path.is_ident("self"),
        Expr::Paren(paren) => rooted_in_self(&paren.expr),
        Expr::Reference(reference) => rooted_in_self(&reference.expr),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::check_source;

    #[test]
    fn reports_transparent_debug() {
        let findings = check_source(
            "impl<T: Debug> Debug for Wrapper<T> { fn fmt(&self, f: &mut Formatter<'_>) -> Result { self.inner.fmt(f) } }",
        );
        assert_eq!(findings.len(), 1);
    }

    #[test]
    fn ignores_algorithmic_debug() {
        let findings = check_source(
            "impl Debug for State { fn fmt(&self, f: &mut Formatter<'_>) -> Result { if self.ready() { f.write_str(\"ready\") } else { f.write_str(\"waiting\") } } }",
        );
        assert!(findings.is_empty());
    }
}
