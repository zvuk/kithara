use std::fs;

use anyhow::Result;
use kithara_devtools_ratchet::violation::{Severity, Violation};
use syn::{Expr, ImplItem, ItemImpl, Lit, Stmt};

use super::{Check, Context, derivable_support::check_impls};

pub(crate) struct DerivableControl;

impl Check<crate::config::IdiomsConfig> for DerivableControl {
    fn id(&self) -> &'static str {
        "derivable_control"
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let config = &ctx.config.thresholds.derivable_control;
        if !config.enabled {
            return Ok(Vec::new());
        }
        ctx.scan.check_rust_files(ctx.scope, |path, relative, out| {
            let source = fs::read_to_string(path)?;
            let relative = relative.to_string_lossy();
            for (name, line) in check_source(&source) {
                let key = format!("{relative}:{line}:0");
                let message = format!(
                    "structural Control implementation for {name}: use #[derive(kithara_derive::Control)]"
                );
                out.push(Severity::from(config.severity).violation(self.id(), key, message));
            }
            Ok(())
        })
    }
}

fn check_source(source: &str) -> Vec<(String, usize)> {
    check_impls(source, "Control", |implementation| {
        implementation.attrs.is_empty() && structural_control(implementation)
    })
}

fn structural_control(implementation: &ItemImpl) -> bool {
    let mut saw_size = false;
    for item in &implementation.items {
        let ImplItem::Fn(method) = item else {
            return false;
        };
        let [Stmt::Expr(expr, None)] = method.block.stmts.as_slice() else {
            return false;
        };
        match method.sig.ident.to_string().as_str() {
            "size" if !saw_size && structural_size(expr) => saw_size = true,
            "composes_size" if matches!(expr, Expr::Lit(lit) if matches!(lit.lit, Lit::Bool(_))) => {
            }
            _ => return false,
        }
    }
    saw_size
}

fn structural_size(expr: &Expr) -> bool {
    match expr {
        Expr::Field(field) => structural_size(&field.base),
        Expr::Path(path) => !path.path.is_ident("self"),
        Expr::Call(call) => {
            matches!(&*call.func, Expr::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "new" || segment.ident == "Fixed"))
                && call.args.iter().all(structural_size)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::check_source;

    #[test]
    fn reports_field_fixed_and_composition_forms() {
        let source = r#"
impl Control for Cell { fn size(&self, skin: &SkinDoc) -> SizeSpec { skin.cell.size } }
impl Control for Divider { fn size(&self, skin: &SkinDoc) -> SizeSpec { SizeSpec::new(Dim::Fixed(skin.divider.width), Dim::Fill) } }
impl Control for Tab {
    fn composes_size(&self) -> bool { false }
    fn size(&self, skin: &SkinDoc) -> SizeSpec { skin.tab.size }
}
"#;
        assert_eq!(check_source(source).len(), 3);
    }

    #[test]
    fn ignores_behavior_extra_methods_and_cfg_specific_impls() {
        let source = r#"
impl Control for Dynamic { fn size(&self, skin: &SkinDoc) -> SizeSpec { self.pick(skin) } }
impl Control for Extra {
    fn size(&self, skin: &SkinDoc) -> SizeSpec { skin.cell.size }
    fn other(&self) {}
}
#[cfg(feature = "render")]
impl Control for BackendOnly { fn size(&self, skin: &SkinDoc) -> SizeSpec { skin.cell.size } }
"#;
        assert!(check_source(source).is_empty());
    }
}
