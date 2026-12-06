use anyhow::Result;
use kithara_devtools_ratchet::{
    parse::{qualified, self_ty_name},
    violation::Violation,
    walker::relative_to,
};
use syn::{
    Expr, ImplItem, Item, ItemImpl,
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
        let mut violations = Vec::new();

        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(parsed) = ctx.parsed_file(path)? else {
                continue;
            };
            let file = &parsed;
            let rel = relative_to(ctx.workspace_root, path)
                .to_string_lossy()
                .replace('\\', "/");

            let mut hits: Vec<(String, usize)> = Vec::new();
            walk_items(&file.items, &mut Vec::new(), &mut hits);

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
        }
        Ok(violations)
    }
}

fn walk_items(items: &[Item], scope: &mut Vec<String>, out: &mut Vec<(String, usize)>) {
    for item in items {
        match item {
            Item::Fn(f) => {
                let label = qualified(scope, &f.sig.ident.to_string());
                let mut v = CloneCounter::default();
                v.visit_block(&f.block);
                if v.count > 0 {
                    out.push((label, v.count));
                }
            }
            Item::Impl(im) => walk_impl(im, scope, out),
            Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    scope.push(m.ident.to_string());
                    walk_items(inner, scope, out);
                    scope.pop();
                }
            }
            _ => {}
        }
    }
}

fn walk_impl(im: &ItemImpl, scope: &[String], out: &mut Vec<(String, usize)>) {
    let owner = self_ty_name(&im.self_ty).unwrap_or_else(|| "?".to_string());
    for it in &im.items {
        if let ImplItem::Fn(f) = it {
            let label = qualified(scope, &format!("{owner}::{}", f.sig.ident));
            let mut v = CloneCounter::default();
            v.visit_block(&f.block);
            if v.count > 0 {
                out.push((label, v.count));
            }
        }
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
