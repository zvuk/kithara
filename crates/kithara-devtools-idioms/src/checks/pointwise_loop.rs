use anyhow::Result;
use kithara_devtools_ratchet::{suppress::Suppressions, violation::Violation};
use syn::{BinOp, Block, Expr, ExprForLoop, Stmt};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "pointwise_loop";
}

pub(crate) struct PointwiseLoop;

impl Check<crate::config::IdiomsConfig> for PointwiseLoop {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.pointwise_loop;
        super::runner::run_suppressed_files(ctx, &cfg.exempt_files, |source, file| {
            analyze_file(source.rel, source.sup, source.out, file);
        })
    }
}

fn analyze_file(rel: &str, sup: &Suppressions, out: &mut Vec<Violation>, file: &syn::File) {
    super::runner::visit_for_loops(file, |fl| {
        if is_pointwise_loop(fl) {
            let line = fl.for_token.span.start().line;
            if !sup.is_suppressed(line, consts::ID) {
                let key = format!("{rel}:{line}:pointwise_for");
                out.push(Violation::warn(
                    consts::ID,
                    key,
                    "for-loop is a pointwise binary op over zipped iterators; \
                     replace with `.for_each(|(a, &b)| *a OP= b)`. In hot paths \
                     consider a SIMD primitive. If the iterator chain ends in \
                     `.take(N)`, also slice the operands to `[..N]` first to \
                     enable bounds-check elision."
                        .to_string(),
                ));
            }
        }
    });
}

fn is_pointwise_loop(fl: &ExprForLoop) -> bool {
    if !iter_is_zip_like(&fl.expr) {
        return false;
    }
    is_pointwise_body(&fl.body)
}

/// True if the iterator's outermost method-call chain ends in `.zip(...)`
/// (possibly wrapped by `.take(...)` / `.enumerate()` / `.rev()` / `.skip(...)`).
fn iter_is_zip_like(expr: &Expr) -> bool {
    let mut cur = expr;
    loop {
        let Expr::MethodCall(m) = cur else {
            return false;
        };
        let name = m.method.to_string();
        if name == "zip" {
            return true;
        }
        if matches!(name.as_str(), "take" | "enumerate" | "rev" | "skip") {
            cur = &m.receiver;
            continue;
        }
        return false;
    }
}

fn is_pointwise_body(block: &Block) -> bool {
    if block.stmts.len() != 1 {
        return false;
    }
    let stmt = &block.stmts[0];
    let Stmt::Expr(expr, _) = stmt else {
        return false;
    };
    match expr {
        Expr::Assign(a) => is_deref_or_index(&a.left),
        _ => is_assign_op(expr),
    }
}

const fn is_deref_or_index(e: &Expr) -> bool {
    matches!(e, Expr::Unary(u) if matches!(u.op, syn::UnOp::Deref(_)))
        || matches!(e, Expr::Index(_))
}

fn is_assign_op(expr: &Expr) -> bool {
    let Expr::Binary(b) = expr else {
        return false;
    };
    matches!(
        b.op,
        BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
            | BinOp::BitXorAssign(_)
            | BinOp::BitAndAssign(_)
            | BinOp::BitOrAssign(_)
            | BinOp::ShlAssign(_)
            | BinOp::ShrAssign(_)
    ) && is_deref_or_index(&b.left)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(src: &str) -> usize {
        crate::checks::runner::suppress_fixture_count(src, |source, file| {
            analyze_file(source.rel, source.sup, source.out, file);
        })
    }

    #[test]
    fn pointwise_add_flagged() {
        let src = "fn x(o: &mut [f32], m: &[f32], n: usize) { \
                   for (o, &m) in o.iter_mut().zip(m.iter()).take(n) { *o += m; } }";
        assert_eq!(count(src), 1);
    }

    #[test]
    fn pointwise_assign_flagged() {
        let src = "fn x(o: &mut [u8], m: &[u8]) { \
                   for (o, &m) in o.iter_mut().zip(m.iter()) { *o = m; } }";
        assert_eq!(count(src), 1);
    }

    #[test]
    fn body_with_branch_not_flagged() {
        let src = "fn x(o: &mut [f32], m: &[f32]) { \
                   for (o, &m) in o.iter_mut().zip(m.iter()) { \
                       if m > 0.0 { *o += m; } } }";
        assert_eq!(count(src), 0);
    }

    #[test]
    fn body_two_stmts_not_flagged() {
        let src = "fn x(o: &mut [f32], m: &[f32]) { \
                   for (o, &m) in o.iter_mut().zip(m.iter()) { let t = m; *o += t; } }";
        assert_eq!(count(src), 0);
    }

    #[test]
    fn loop_without_zip_not_flagged() {
        let src = "fn x(o: &mut [f32]) { for v in o.iter_mut() { *v += 1.0; } }";
        assert_eq!(count(src), 0);
    }

    #[test]
    fn nested_loops_flag_only_inner() {
        let src = "fn x(out: &mut [Vec<f32>], mix: &[Vec<f32>], n: usize) { \
                   for (out_ch, mix_ch) in out.iter_mut().zip(mix.iter()) { \
                       for (o, &m) in out_ch.iter_mut().zip(mix_ch.iter()).take(n) { \
                           *o += m; \
                       } \
                   } }";
        assert_eq!(count(src), 1);
    }
}
