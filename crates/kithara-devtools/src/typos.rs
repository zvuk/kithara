use std::process::Command;

use anyhow::{Context as _, Result};
use clap::Args;
use serde_json::{Deserializer, Value};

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
    let mut cmd = command(args, ctx);
    if args.fix {
        cmd.arg("--write-changes");
    }
    let status = cmd.status()?;
    if !status.success() {
        if let Some(command) = autofix_hint(status.code(), args, ctx)? {
            eprintln!("{}", crate::common::report::autofix_note(command));
        }
        return Err(NotClean::reported("typos"));
    }
    Ok(())
}

fn command(args: &TyposArgs, ctx: &Ctx) -> Command {
    let mut cmd = Command::new(ctx.config.tools.program("typos"));
    cmd.arg("--config")
        .arg(consts::CONFIG_PATH)
        .arg("--isolated")
        .args(&args.paths);
    cmd
}

/// Ambiguous suggestions share exit code 2 with rewritable findings.
fn autofix_hint(
    exit_code: Option<i32>,
    args: &TyposArgs,
    ctx: &Ctx,
) -> Result<Option<&'static str>> {
    if exit_code != Some(2) {
        return Ok(None);
    }
    let diagnostics = command(args, ctx).args(["--format", "json"]).output()?;
    if !matches!(diagnostics.status.code(), Some(0 | 2)) {
        return Ok(None);
    }
    for finding in Deserializer::from_slice(&diagnostics.stdout).into_iter::<Value>() {
        let finding = finding.context("parse typos diagnostic")?;
        if finding.get("type").and_then(Value::as_str) == Some("typo")
            && finding
                .get("corrections")
                .and_then(Value::as_array)
                .is_some_and(|corrections| corrections.len() == 1)
        {
            return Ok(Some("just lint typos --fix"));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use tempfile::tempdir;

    use super::autofix_hint;

    #[test]
    fn autofix_requires_a_native_rewrite() {
        if let Ok(filename) = std::env::var("KITHARA_TYPOS_AUTOFIX_FIXTURE") {
            let ctx = crate::Ctx::new(
                std::env::current_dir().unwrap(),
                crate::common::project::ProjectConfig::default(),
            );
            let args = super::TyposArgs {
                paths: vec![filename.clone()],
                allow_dirty: false,
                fix: false,
            };
            let result = super::run(&args, &ctx);
            assert_eq!(
                result.is_err(),
                filename != "source.txt" || fs::read_to_string(&filename).unwrap() != "correct\n",
            );
            if let Err(error) = result {
                assert!(error.downcast_ref::<crate::verdict::NotClean>().is_some());
            }
            return;
        }
        let ambiguous = "address".replace('d', "c");
        let unique = "receive".replace("ei", "ie");
        for (filename, text, changes) in [
            ("source.txt".to_owned(), format!("{ambiguous}\n"), false),
            ("source.txt".to_owned(), format!("{unique}\n"), true),
            (
                "source.txt".to_owned(),
                format!("{ambiguous} {unique}\n"),
                true,
            ),
            ("source.txt".to_owned(), "correct\n".to_owned(), false),
            (format!("{unique}.txt"), "correct\n".to_owned(), true),
        ] {
            let root = tempdir().unwrap();
            fs::create_dir(root.path().join(".config")).unwrap();
            fs::write(root.path().join(crate::consts::CONFIG_PATH), "").unwrap();
            let path = root.path().join(&filename);
            fs::write(&path, &text).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "typos::tests::autofix_requires_a_native_rewrite",
                    "--nocapture",
                ])
                .env("KITHARA_TYPOS_AUTOFIX_FIXTURE", &filename)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            let rewrite = Command::new("typos")
                .args([
                    "--config",
                    crate::consts::CONFIG_PATH,
                    "--isolated",
                    "--write-changes",
                ])
                .arg(&filename)
                .current_dir(root.path())
                .output()
                .unwrap();
            assert!(matches!(rewrite.status.code(), Some(0 | 2)));
            let changed = !path.exists() || fs::read_to_string(&path).unwrap() != text;
            assert_eq!(changed, changes);
            if filename != "source.txt" {
                assert_eq!(
                    fs::read_to_string(root.path().join("receive.txt")).unwrap(),
                    text,
                );
            }
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(
                stderr.contains("just lint typos --fix"),
                changes,
                "{text}: {stderr}",
            );
        }
    }

    #[test]
    fn setup_errors_do_not_offer_autofix() {
        let ctx = crate::Ctx::new(
            std::env::current_dir().unwrap(),
            crate::common::project::ProjectConfig::default(),
        );
        let args = super::TyposArgs {
            paths: Vec::new(),
            allow_dirty: false,
            fix: false,
        };
        for code in [None, Some(0), Some(1), Some(78)] {
            assert!(autofix_hint(code, &args, &ctx).unwrap().is_none());
        }
    }
}
