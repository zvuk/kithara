use std::{fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Args;
use kithara_devtools::Ctx;
use serde_json::json;

use super::{
    catalog::Catalog,
    frontend, graph,
    request::{PlanRequest, PlanningPolicy},
    resolve::{bind_ready_narrow, resolve},
};
use crate::{ci::lane::select::Fleet, config::KitharaExt};

#[derive(Debug, Args)]
pub(crate) struct PlanArgs {
    #[arg(long, conflicts_with_all = ["request", "policy"])]
    catalog: bool,
    #[arg(long, required_unless_present = "catalog")]
    request: Option<PathBuf>,
    #[arg(long, required_unless_present = "catalog")]
    policy: Option<PathBuf>,
    /// Project the resolved plan into native provider admission and fan-out.
    #[arg(long, value_enum, requires_all = ["request", "policy"])]
    frontend: Option<Fleet>,
    /// Use priority runner labels in the GitHub projection outside `main`.
    #[arg(long, requires = "frontend")]
    priority: bool,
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
    /// Check caller-supplied GitLab frozen admission variables against the resolved plan.
    #[arg(long, requires = "frontend")]
    verify_gitlab_env: bool,
    /// Write checked GitLab admission flags as a dotenv file.
    #[arg(long, requires = "frontend")]
    write_gitlab_dotenv: Option<PathBuf>,
    /// Write a readable graph of the checked plan without admitting more jobs.
    #[arg(long, requires = "frontend")]
    write_graph: Option<PathBuf>,
}

pub(crate) fn run(args: &PlanArgs, ctx: &Ctx) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    let catalog = Catalog::load(&ctx.root, &ext.ci)?;
    let mut graph = None;
    let output = if args.catalog {
        json!({"catalog_digest":catalog.fingerprint()?,"catalog":catalog})
    } else {
        let request = args.request.as_ref().context("plan requires --request")?;
        let policy = args.policy.as_ref().context("plan requires --policy")?;
        let request: PlanRequest = serde_json::from_slice(&fs::read(request)?)?;
        let policy: PlanningPolicy = serde_json::from_slice(&fs::read(policy)?)?;
        let mut plan = resolve(&catalog, &ext.ci, request, &policy)?;
        bind_ready_narrow(&catalog, &ext.ci, &policy, &mut plan)?;
        ensure!(
            args.generation
                .as_ref()
                .is_none_or(|generation| generation == &plan.generation),
            "native admission belongs to another plan generation"
        );
        if args.write_graph.is_some() {
            graph = Some(graph::render(
                &catalog,
                &plan,
                args.frontend.context("graph requires a frontend")?,
            ));
        }
        if let Some(provider) = args.frontend {
            let projection = frontend::project(
                &catalog,
                &ext.ci,
                &plan,
                provider,
                args.entrypoint.as_deref(),
                args.role.as_deref(),
                args.priority,
            )?;
            if args.verify_gitlab_env {
                ensure!(
                    provider == Fleet::Gitlab,
                    "--verify-gitlab-env requires --frontend gitlab"
                );
                frontend::verify_gitlab_env(&projection, &plan, &catalog)?;
            }
            projection
        } else {
            serde_json::to_value(plan)?
        }
    };
    if let Some(path) = &args.verify_projection {
        let supplied = serde_json::from_slice(&fs::read(path)?)?;
        frontend::verify_projection(&output, &supplied)?;
    }
    if let Some(path) = &args.write_graph {
        fs::write(path, graph.context("graph requires a resolved plan")?)?;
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
