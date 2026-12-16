use std::{fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Args;
use kithara_devtools::Ctx;
use serde_json::json;

use super::{
    catalog::Catalog,
    frontend, legacy,
    request::{PlanRequest, PlanningPolicy},
    resolve::resolve,
};
use crate::{ci::lane::select::Fleet, config::KitharaExt};

#[derive(Debug, Args)]
pub(crate) struct PlanArgs {
    #[arg(long, conflicts_with_all = ["request", "policy", "legacy"])]
    catalog: bool,
    #[arg(long, conflicts_with_all = ["request", "policy", "catalog"])]
    legacy: bool,
    #[arg(long, required_unless_present_any = ["catalog", "legacy"])]
    request: Option<PathBuf>,
    #[arg(long, required_unless_present_any = ["catalog", "legacy"])]
    policy: Option<PathBuf>,
    /// Project the resolved plan into native provider admission and fan-out.
    #[arg(long, value_enum, requires_all = ["request", "policy"])]
    frontend: Option<Fleet>,
    /// Limit a native projection to one inventoried entrypoint.
    #[arg(long, requires = "frontend")]
    entrypoint: Option<String>,
    #[arg(long, requires = "frontend")]
    role: Option<String>,
    #[arg(long, requires = "frontend")]
    generation: Option<String>,
    /// Require the supplied native projection to equal this resolved plan.
    #[arg(long, requires = "frontend")]
    verify_projection: Option<PathBuf>,
    /// Emit the compact admission projection sized for workflow dispatch inputs.
    #[arg(long, requires = "frontend")]
    compact: bool,
    /// Write the compact admission projection to a file while emitting the full projection.
    #[arg(long, requires = "frontend")]
    write_compact: Option<PathBuf>,
    /// Verify caller-supplied GitLab frozen admission variables against the resolved plan.
    #[arg(long, requires = "frontend")]
    verify_gitlab_env: bool,
    /// Write verified GitLab admission flags as a dotenv file.
    #[arg(long, requires = "frontend")]
    write_gitlab_dotenv: Option<PathBuf>,
}

pub(crate) fn run(args: &PlanArgs, ctx: &Ctx) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    if args.legacy {
        println!(
            "{}",
            serde_json::to_string(&legacy::fingerprints(&ext.ci)?)?
        );
        return Ok(());
    }
    let catalog = Catalog::load(&ctx.root, &ext.ci)?;
    let output = if args.catalog {
        json!({"catalog_digest":catalog.fingerprint()?,"catalog":catalog})
    } else {
        let request = args.request.as_ref().context("plan requires --request")?;
        let policy = args.policy.as_ref().context("plan requires --policy")?;
        let request: PlanRequest = serde_json::from_slice(&fs::read(request)?)?;
        let policy: PlanningPolicy = serde_json::from_slice(&fs::read(policy)?)?;
        let plan = resolve(&catalog, &ext.ci, request, &policy)?;
        ensure!(
            args.generation
                .as_ref()
                .is_none_or(|generation| generation == &plan.generation),
            "native admission belongs to another plan generation"
        );
        match args.frontend {
            Some(provider) => frontend::project(
                &catalog,
                &ext.ci,
                &plan,
                provider,
                args.entrypoint.as_deref(),
                args.role.as_deref(),
            )?,
            None => serde_json::to_value(plan)?,
        }
    };
    if let Some(path) = &args.verify_projection {
        let supplied = serde_json::from_slice(&fs::read(path)?)?;
        frontend::verify_projection(&output, &supplied)?;
    }
    if args.verify_gitlab_env {
        ensure!(
            args.frontend == Some(Fleet::Gitlab),
            "--verify-gitlab-env requires --frontend gitlab"
        );
        frontend::verify_gitlab_env(&output)?;
    }
    if let Some(path) = &args.write_gitlab_dotenv {
        ensure!(
            args.frontend == Some(Fleet::Gitlab),
            "--write-gitlab-dotenv requires --frontend gitlab"
        );
        fs::write(path, frontend::gitlab_dotenv(&output)?)?;
    }
    if let Some(path) = &args.write_compact {
        let compact = frontend::compact_projection(&output)?;
        fs::write(path, serde_json::to_string(&compact)?)?;
    }
    let printed = if args.compact {
        frontend::compact_projection(&output)?
    } else {
        output
    };
    println!("{}", serde_json::to_string(&printed)?);
    Ok(())
}
