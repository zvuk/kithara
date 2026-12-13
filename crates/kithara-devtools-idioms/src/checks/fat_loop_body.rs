use anyhow::Result;
use kithara_devtools_ratchet::{
    suppress::Suppressions,
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};
use syn::{Block, Expr, ExprForLoop, ExprLoop, ExprWhile, Stmt, visit, visit::Visit};

use super::{Check, Context};
use crate::config::FatLoopBodyConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "fat_loop_body";
}

pub(crate) struct FatLoopBody;

impl Check<crate::config::IdiomsConfig> for FatLoopBody {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.fat_loop_body;
        let exempt = compile_globs(&cfg.exempt_files);
        let mut violations = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path);
            if matches_any(&exempt, rel) {
                continue;
            }
            let Ok(file) = ctx.scan.parse_file(path) else {
                continue;
            };
            let src = std::fs::read_to_string(path)?;
            let suppress = Suppressions::parse(&src);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            analyze_file(&rel_str, &file, cfg, &suppress, &mut violations);
        }
        violations.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(violations)
    }
}

fn analyze_file(
    rel: &str,
    file: &syn::File,
    cfg: &FatLoopBodyConfig,
    sup: &Suppressions,
    out: &mut Vec<Violation>,
) {
    struct V<'a> {
        rel: &'a str,
        cfg: &'a FatLoopBodyConfig,
        sup: &'a Suppressions,
        out: &'a mut Vec<Violation>,
    }

    impl<'ast> Visit<'ast> for V<'_> {
        fn visit_expr_for_loop(&mut self, fl: &'ast ExprForLoop) {
            self.check(&fl.body, fl.for_token.span.start().line, "for");
            visit::visit_expr_for_loop(self, fl);
        }

        fn visit_expr_while(&mut self, w: &'ast ExprWhile) {
            self.check(&w.body, w.while_token.span.start().line, "while");
            visit::visit_expr_while(self, w);
        }

        fn visit_expr_loop(&mut self, l: &'ast ExprLoop) {
            self.check(&l.body, l.loop_token.span.start().line, "loop");
            visit::visit_expr_loop(self, l);
        }
    }

    impl V<'_> {
        fn check(&mut self, body: &Block, line: usize, kind: &str) {
            let stmt_count = count_significant_stmts(body);
            let threshold = match kind {
                "while" => self.cfg.while_stmt_threshold,
                "loop" => self.cfg.loop_stmt_threshold,
                _ => self.cfg.for_stmt_threshold,
            };
            if stmt_count <= threshold {
                return;
            }
            let nested = count_nested_ctrl(body);
            if nested < self.cfg.nested_ctrl_threshold {
                return;
            }
            if self.sup.is_suppressed(line, consts::ID) {
                return;
            }
            let key = format!("{}:{}:{kind}_body", self.rel, line);
            self.out.push(Violation::warn(
                consts::ID,
                key,
                format!(
                    "`{kind}` body has {stmt_count} statements (threshold {threshold}) and \
                     {nested} nested control-flow expression(s); extract the body into named \
                     functions (`fn drain_xxx(...)`, `fn tick_xxx(...)`) and reduce the body \
                     to a sequence of those calls. Tick-driver `loop {{}}` bodies should be \
                     3–4 calls maximum."
                ),
            ));
        }
    }
    let mut v = V { rel, cfg, sup, out };
    v.visit_file(file);
}

/// Count statements that contribute to loop-body "fatness". A
/// `let x = <plain expr>;` binding is sequential data plumbing (build a
/// value, read a slice, clone a handle) — a readable pipeline step, not
/// interleaved complexity. Only control-flow-bearing bindings and
/// non-binding statements (calls, assignments, expression statements)
/// count. Mirrors the `loop_allocation` / `guard_cascade` philosophy:
/// measure the real problem (distinct actions + control flow), not
/// surface length.
fn count_significant_stmts(body: &Block) -> usize {
    body.stmts
        .iter()
        .filter(|stmt| match stmt {
            Stmt::Local(loc) => loc
                .init
                .as_ref()
                .is_some_and(|init| expr_has_control_flow(&init.expr)),
            _ => true,
        })
        .count()
}

const fn expr_has_control_flow(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::If(_)
            | Expr::Match(_)
            | Expr::While(_)
            | Expr::ForLoop(_)
            | Expr::Loop(_)
            | Expr::Block(_)
            | Expr::Unsafe(_)
            | Expr::TryBlock(_)
            | Expr::Closure(_)
    )
}

fn count_nested_ctrl(body: &Block) -> usize {
    let mut n = 0;
    for stmt in &body.stmts {
        let expr = match stmt {
            Stmt::Expr(e, _) => e,
            Stmt::Local(loc) => match &loc.init {
                Some(init) => &init.expr,
                None => continue,
            },
            _ => continue,
        };
        if matches!(
            expr,
            Expr::ForLoop(_) | Expr::While(_) | Expr::Loop(_) | Expr::If(_) | Expr::Match(_)
        ) {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> FatLoopBodyConfig {
        FatLoopBodyConfig {
            for_stmt_threshold: 5,
            while_stmt_threshold: 5,
            loop_stmt_threshold: 3,
            nested_ctrl_threshold: 1,
            exempt_files: Vec::new(),
        }
    }

    fn count(src: &str) -> usize {
        let cfg = cfg();
        let suppress = Suppressions::parse(src);
        let file: syn::File = syn::parse_str(src).expect("valid Rust source");
        let mut out = Vec::new();
        analyze_file("fixture.rs", &file, &cfg, &suppress, &mut out);
        out.len()
    }

    #[test]
    fn fat_body_with_nested_for_flagged() {
        let src = "fn x(xs: &mut [i32], ys: &[i32]) { \
                   for x in xs.iter_mut() { \
                       *x = 0; *x += 1; *x += 2; *x += 3; *x += 4; \
                       for y in ys { *x += *y; } \
                   } }";
        assert_eq!(count(src), 1);
    }

    #[test]
    fn fat_body_no_nested_ctrl_clean() {
        let src = "fn x(xs: &mut [i32]) { \
                   for x in xs.iter_mut() { \
                       *x = 0; *x += 1; *x += 2; *x += 3; *x += 4; *x += 5; *x += 6; \
                   } }";
        assert_eq!(count(src), 0);
    }

    #[test]
    fn short_body_with_nested_clean() {
        let src = "fn x(xs: &mut [i32]) { \
                   for x in xs.iter_mut() { \
                       if *x > 0 { *x -= 1; } \
                   } }";
        assert_eq!(count(src), 0);
    }

    #[test]
    fn while_loop_also_flagged() {
        let src = "fn x(c: &mut i32) { \
                   while *c < 10 { \
                       *c += 1; *c += 1; *c += 1; *c += 1; *c += 1; \
                       if *c == 5 { *c = 0; } \
                   } }";
        assert_eq!(count(src), 1);
    }

    #[test]
    fn unconditional_loop_uses_tighter_threshold() {
        let src = "fn x(state: &mut i32) { \
                   loop { \
                       *state += 1; *state += 1; *state += 1; \
                       if *state > 100 { break; } \
                   } }";
        assert_eq!(count(src), 1);
    }

    #[test]
    fn sequential_plumbing_lets_not_counted() {
        // A pipeline of data-plumbing `let` bindings + one guard is a
        // readable sequential loop, not a fat body.
        let src = "fn x(items: &[i32]) { \
                   for it in items { \
                       let a = compute_a(it); \
                       let b = compute_b(it); \
                       let c = combine(a, b); \
                       let d = wrap(c); \
                       let e = serialize(d); \
                       let f = e.len(); \
                       if f == 0 { continue; } \
                   } }";
        assert_eq!(count(src), 0, "plumbing-let pipeline must NOT flag");
    }

    #[test]
    fn many_call_statements_still_flagged() {
        // Distinct actions (calls / assignments) ARE fatness — a tick body
        // with too many of them plus control flow still flags.
        let src = "fn x(items: &[i32]) { \
                   for it in items { \
                       do_a(it); do_b(it); do_c(it); do_d(it); do_e(it); do_f(it); \
                       if done(it) { break; } \
                   } }";
        assert_eq!(count(src), 1, "many call-statements + control must flag");
    }

    #[test]
    fn control_bearing_let_counts() {
        // `let x = match {..}` carries control flow and counts.
        let src = "fn x(items: &[i32]) { \
                   for it in items { \
                       let a = match it { 0 => 1, _ => 2 }; \
                       let b = match it { 0 => 1, _ => 2 }; \
                       let c = match it { 0 => 1, _ => 2 }; \
                       let d = match it { 0 => 1, _ => 2 }; \
                       let e = match it { 0 => 1, _ => 2 }; \
                       let f = match it { 0 => 1, _ => 2 }; \
                       use_all(a, b, c, d, e, f); \
                   } }";
        assert_eq!(count(src), 1, "control-bearing let-bindings must count");
    }
}
