use std::collections::BTreeSet;

use anyhow::Result;
use kithara_devtools_ratchet::{parse::canonical_subject, violation::Violation};
use syn::{BinOp, Expr, ExprBinary, ExprForLoop, ExprMethodCall, Stmt};

use super::{Check, Context, jump::body_has_jump};
use crate::config::MultiAccumulatorLoopConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "multi_accumulator_loop";
}

pub(crate) struct MultiAccumulatorLoop;

impl Check<crate::config::IdiomsConfig> for MultiAccumulatorLoop {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.multi_accumulator_loop;
        super::runner::run_accumulator_loops(ctx, &cfg.exempt_files, consts::ID, |expr| {
            let targets = classify_loop(cfg, expr)?;
            let summary = targets.iter().cloned().collect::<Vec<_>>().join(", ");
            Some(format!(
                "M1: for-loop accumulates into {} distinct targets (`{summary}`) — \
                 consider splitting into separate iterator chains, or use \
                 `fold((init1, init2), ...)` if the accumulators are coupled",
                targets.len(),
            ))
        })
    }
}

fn classify_loop(cfg: &MultiAccumulatorLoopConfig, e: &ExprForLoop) -> Option<BTreeSet<String>> {
    if cfg.ignore_with_break && body_has_jump(&e.body) {
        return None;
    }
    let stmts = &e.body.stmts;
    if stmts.len() < 2 {
        return None;
    }
    let mut targets: BTreeSet<String> = BTreeSet::new();
    for s in stmts {
        let target = stmt_accumulator_target(s)?;
        targets.insert(target);
    }
    if targets.len() >= 2 {
        Some(targets)
    } else {
        None
    }
}

fn stmt_accumulator_target(s: &Stmt) -> Option<String> {
    let Stmt::Expr(expr, _) = s else {
        return None;
    };
    if let Expr::MethodCall(ExprMethodCall {
        receiver,
        method,
        args,
        ..
    }) = expr
        && (method == "push" || method == "extend")
        && args.len() == 1
    {
        return canonical_subject(receiver);
    }
    if let Expr::Binary(ExprBinary { left, op, .. }) = expr
        && matches!(
            op,
            BinOp::AddAssign(_) | BinOp::SubAssign(_) | BinOp::MulAssign(_) | BinOp::DivAssign(_)
        )
    {
        return canonical_subject(left);
    }
    None
}
