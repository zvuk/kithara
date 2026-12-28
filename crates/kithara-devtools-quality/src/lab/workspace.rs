use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use kithara_devtools_context::{
    Ctx,
    common::process::{ProcessRequest, run_process},
    git,
};

pub(super) fn prepare_clean_clone(
    ctx: &Ctx,
    tool_dir: &Path,
    revision: &str,
    started: Instant,
    budget: Duration,
    run_root: &mut PathBuf,
) -> Result<()> {
    let status = git_text(
        ctx,
        &ctx.root,
        &["status", "--porcelain"],
        "verify clean worktree for Cha",
    )?;
    if !status.is_empty() {
        bail!("Cha requires a clean worktree so its history and source snapshot agree");
    }
    let shallow = git_text(
        ctx,
        &ctx.root,
        &["rev-parse", "--is-shallow-repository"],
        "verify complete Git history for Cha",
    )?;
    if shallow != "false" {
        bail!("Cha requires a non-shallow Git history");
    }
    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        bail!("tool time budget exhausted before clean clone");
    }
    let scratch = tool_dir.join("worktree");
    let args = vec![
        "clone".to_owned(),
        "--shared".to_owned(),
        "--quiet".to_owned(),
        ctx.root.to_string_lossy().into_owned(),
        scratch.to_string_lossy().into_owned(),
    ];
    let git_program = git::program(&ctx.root, &ctx.config.tools);
    let git_program = git_program
        .to_str()
        .context("Git program path must be UTF-8")?;
    let outcome = run_process(&ProcessRequest {
        program: git_program,
        args: &args,
        cwd: &ctx.root,
        stdout_path: &tool_dir.join("clone.stdout.log"),
        stderr_path: &tool_dir.join("clone.stderr.log"),
        timeout: remaining,
    })
    .map_err(|error| anyhow!("create isolated Cha clone: {error}"))?;
    if outcome.timed_out {
        bail!("create isolated Cha clone: timed out");
    }
    if !outcome.status.success() {
        bail!(
            "create isolated Cha clone: git exited with {:?}",
            outcome.status.code()
        );
    }
    let cloned_revision = git_text(
        ctx,
        &scratch,
        &["rev-parse", "HEAD"],
        "verify Cha clone revision",
    )?;
    if cloned_revision != revision {
        bail!("isolated Cha clone revision mismatch: expected {revision}, got {cloned_revision}");
    }
    *run_root = scratch;
    Ok(())
}

pub(super) fn remove_scratch_if_present(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)
            .with_context(|| format!("remove Quality Lab scratch clone: {}", path.display()))?;
    }
    Ok(())
}

pub(super) fn reset_directory(path: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || metadata.is_file() {
            fs::remove_file(path)
                .with_context(|| format!("remove stale Quality Lab output: {}", path.display()))?;
        } else {
            fs::remove_dir_all(path)
                .with_context(|| format!("remove stale Quality Lab output: {}", path.display()))?;
        }
    }
    fs::create_dir_all(path)
        .with_context(|| format!("create Quality Lab tool output: {}", path.display()))
}

pub(super) fn git_text(ctx: &Ctx, cwd: &Path, args: &[&str], context: &str) -> Result<String> {
    let output = git::command(&ctx.root, &ctx.config.tools)
        .args(args)
        .current_dir(cwd)
        .output()
        .with_context(|| context.to_owned())?;
    if !output.status.success() {
        bail!("{context}: git exited with {:?}", output.status.code());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };

    use anyhow::Result;
    use kithara_devtools_context::{Ctx, common::project::ProjectConfig};

    use super::prepare_clean_clone;

    #[test]
    fn clone_uses_workspace_git_to_check_the_scratch_revision() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut ctx = Ctx::new(temp.path().to_owned(), ProjectConfig::default());
        ctx.config.tools = serde_json::from_value(serde_json::json!({
            "git": { "program": "bin/custom git" }
        }))?;
        let tool_dir = ctx.root.join("bin");
        fs::create_dir(&tool_dir)?;
        let program = tool_dir.join("custom git");
        fs::write(
            &program,
            r#"#!/bin/sh
case "$*" in
    "status --porcelain") exit 0 ;;
    "rev-parse --is-shallow-repository") echo false ;;
    "clone --shared --quiet "*) mkdir "$5" ;;
    "rev-parse HEAD") test "${PWD##*/}" = worktree && echo abc123 ;;
    *) exit 1 ;;
esac
"#,
        )?;
        fs::set_permissions(program, fs::Permissions::from_mode(0o755))?;
        let mut run_root = ctx.root.clone();
        prepare_clean_clone(
            &ctx,
            &tool_dir,
            "abc123",
            Instant::now(),
            Duration::from_secs(30),
            &mut run_root,
        )?;
        assert_eq!(run_root, tool_dir.join("worktree"));
        Ok(())
    }
}
