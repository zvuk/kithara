use anyhow::Result;
use kithara_devtools_ratchet::violation::Violation;
use syn::{
    Expr,
    visit::{self, Visit},
};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "arc_clone_hotspots";
}

pub(crate) struct ArcCloneHotspots;

impl Check<crate::config::ArchConfig> for ArcCloneHotspots {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.arc_clone_hotspots;
        super::runner::run_parsed_files(ctx, |_path, rel, file, violations| {
            let hits = super::metrics::walk_fn_items(&file.items, false, |label, _, block, out| {
                let mut v = CloneCounter::default();
                v.visit_block(block);
                if v.count > 0 {
                    out.push((label, v.count));
                }
            });

            for (label, count) in hits {
                if count < cfg.warn {
                    continue;
                }
                let key = format!("{rel}::{label}");
                let msg = format!(
                    "{label}: {count} Arc/Rc::clone(...) calls (warn threshold {})",
                    cfg.warn
                );
                violations.push(Violation::warn(consts::ID, key, msg));
            }
            Ok(())
        })
    }
}

#[derive(Default)]
struct CloneCounter {
    count: usize,
}

impl<'ast> Visit<'ast> for CloneCounter {
    fn visit_expr_call(&mut self, c: &'ast syn::ExprCall) {
        if let Expr::Path(p) = c.func.as_ref() {
            let segs: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let n = segs.len();
            if n >= 2 && segs[n - 1] == "clone" && (segs[n - 2] == "Arc" || segs[n - 2] == "Rc") {
                self.count += 1;
            }
        }
        visit::visit_expr_call(self, c);
    }
}
