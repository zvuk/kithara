use std::process::Command;

use anyhow::Result;
use clap::Args;

use crate::{
    Ctx, consts,
    util::{check_tool, ensure_clean_tree},
    verdict::NotClean,
};

#[derive(Debug, Args)]
pub struct TyposArgs {
    /// Optional paths to scan. Empty = whole workspace (typos default).
    pub paths: Vec<String>,
    /// Skip the dirty-tree gate that protects `--fix` from mixing with
    /// uncommitted user edits. Mirrors `cargo fmt`/`cargo fix` UX.
    #[arg(long = "allow-dirty")]
    pub allow_dirty: bool,
    /// Apply suggested fixes by passing `--write-changes` to typos.
    /// Refuses to run on a dirty working tree unless `--allow-dirty`.
    #[arg(long)]
    pub fix: bool,
}

pub(crate) fn run(args: &TyposArgs, ctx: &Ctx) -> Result<()> {
    let program = ctx.config.tools.program("typos");
    check_tool(
        program,
        &["--version"],
        ctx.config
            .tools
            .install_hint("typos", consts::TYPOS_INSTALL_HINT),
    )?;
    if args.fix {
        ensure_clean_tree(&ctx.root, args.allow_dirty, "typos")?;
    }
    let mut cmd = Command::new(program);
    cmd.arg("--config")
        .arg(consts::CONFIG_PATH)
        .arg("--isolated");
    if args.fix {
        cmd.arg("--write-changes");
    }
    for p in &args.paths {
        cmd.arg(p);
    }
    let status = cmd.status()?;
    if !status.success() {
        if let Some(command) = autofix_hint(status.code()) {
            eprintln!("{}", crate::common::report::autofix_note(command));
        }
        return Err(NotClean::reported("typos"));
    }
    Ok(())
}

fn autofix_hint(exit_code: Option<i32>) -> Option<&'static str> {
    (exit_code == Some(2)).then_some("just lint typos --fix")
}

#[cfg(test)]
mod tests {
    use super::autofix_hint;

    #[test]
    fn autofix_is_offered_only_for_misspelling_findings() {
        assert!(autofix_hint(Some(2)).is_some());
        for code in [None, Some(0), Some(1), Some(78)] {
            assert!(autofix_hint(code).is_none());
        }
    }
}
