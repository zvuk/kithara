use std::{
    collections::{BTreeMap, BTreeSet},
    env::{
        self,
        consts::{ARCH, OS},
    },
    fs,
    io::{Seek as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use kithara_devtools::{
    Ctx,
    common::{
        git::workspace_command,
        project::{ProjectConfig, TestRunner},
    },
    test::{GraphTarget, UnitGraph, pinned_cargo},
    verdict::ChildFailure,
};
use serde::Serialize;
use tempfile::TempDir;

use super::{
    attribution::{self, Attribution, Inputs, NamedInput, Workspace},
    catalog::{self, Entry, Invocation, configurations},
    graphs,
    revisions::{self, BaseSource, Comparison},
};
use crate::{
    ci::{PipelineKind, planned_pins, required_pin},
    config::{CiProjectConfig, KitharaExt, orchestration_only},
    consts,
};

#[derive(Debug, Args)]
pub(crate) struct AffectedArgs {
    /// Pipeline to plan. Local is the default outside CI.
    #[arg(long)]
    pipeline: Option<String>,
    /// Comparison base. Overrides `KITHARA_AFFECTED_BASE`.
    #[arg(long)]
    base: Option<String>,
    /// Render each configuration's portable command for this revision as JSON.
    #[arg(long, conflicts_with_all = ["base", "base_renderer"])]
    pub(crate) render: bool,
    /// Prebuilt base-revision xtask binary used to render the base checkout.
    #[arg(long, conflicts_with = "render")]
    base_renderer: Option<PathBuf>,
}

#[derive(Serialize)]
struct Plan {
    head: String,
    base: Option<String>,
    pipeline: String,
    host_os: &'static str,
    host_arch: &'static str,
    entries: Vec<Planned>,
}

#[derive(Serialize)]
pub(super) struct Planned {
    pub(super) configuration: String,
    pub(super) decision: Decision,
    pub(super) reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Invocation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    targets: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_target_count: Option<usize>,
    #[serde(skip)]
    pub(super) filter: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Decision {
    Full,
    Selected,
    Skip,
}

impl Planned {
    fn full(entry: Entry, reason: impl Into<String>) -> Self {
        Self {
            configuration: entry.name,
            decision: Decision::Full,
            reason: reason.into(),
            command: Some(entry.runner),
            targets: Vec::new(),
            full_target_count: None,
            filter: None,
        }
    }
}

pub(super) struct PlanContext<'a> {
    pub(super) root: &'a Path,
    pub(super) pins: &'a toml::Value,
    pub(super) base: &'a str,
    pub(super) requested: &'a str,
    pub(super) kind: PipelineKind,
    pub(super) base_renderer: Option<&'a Path>,
}

#[derive(Clone, Copy)]
pub(super) struct CatalogSpec<'a> {
    pub(super) requested: &'a str,
    pub(super) kind: PipelineKind,
    pub(super) needs_graphs: bool,
}

struct RenderComparison {
    head: BTreeMap<String, Invocation>,
    base: BTreeMap<String, Invocation>,
    just_environment: Option<(serde_json::Value, serde_json::Value)>,
}

pub(super) fn catalog_entries(
    root: &Path,
    project: &ProjectConfig,
    ci: &CiProjectConfig,
    pins: &toml::Value,
    spec: CatalogSpec<'_>,
) -> Result<BTreeMap<String, Entry>> {
    if spec.requested == "stress" {
        catalog::stress(root, project)
    } else {
        configurations(
            root,
            project,
            ci,
            pins,
            (spec.requested != "on-demand").then_some(spec.kind),
            spec.needs_graphs,
        )
    }
}

pub(crate) fn run(args: &AffectedArgs, ctx: &Ctx) -> Result<()> {
    let root = &ctx.root;
    let requested = args
        .pipeline
        .clone()
        .or_else(|| env::var("KITHARA_PIPELINE_KIND").ok())
        .unwrap_or_else(|| inferred_pipeline().to_owned());
    let kind = match requested.as_str() {
        "local" | "stress" => PipelineKind::Main,
        "github-branch" | "gitlab-branch" => PipelineKind::Branch,
        "on-demand" => PipelineKind::Platforms,
        other => PipelineKind::from_str(other, false).map_err(anyhow::Error::msg)?,
    };
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    let pins = planned_pins(&root.join(&ext.ci.pins))?;
    if args.render {
        let catalog = catalog_entries(
            root,
            &ctx.config,
            &ext.ci,
            &pins,
            CatalogSpec {
                requested: &requested,
                kind,
                needs_graphs: true,
            },
        )?;
        let rendered = render_local(root, &catalog)?;
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &rendered)?;
        stdout.write_all(b"\n")?;
        return Ok(());
    }
    let head = revisions::required_git(root, &["rev-parse", "HEAD"])?
        .trim_end()
        .to_owned();
    let comparison = comparison(root, args, &requested, kind)?;
    let needs_graphs = matches!(comparison, Comparison::Changes { .. });
    let catalog = catalog_entries(
        root,
        &ctx.config,
        &ext.ci,
        &pins,
        CatalogSpec {
            requested: &requested,
            kind,
            needs_graphs,
        },
    )?;
    let base_renderer = args
        .base_renderer
        .as_deref()
        .map(|path| {
            if path.is_relative() {
                env::current_dir().map(|cwd| cwd.join(path))
            } else {
                Ok(path.to_path_buf())
            }
        })
        .transpose()?;
    let (base, entries) = match comparison {
        Comparison::Full(reason) => (
            None,
            catalog
                .into_values()
                .map(|entry| Planned::full(entry, reason.clone()))
                .collect(),
        ),
        Comparison::Changes { base, paths } => {
            let named: BTreeMap<String, NamedInput> =
                toml::Value::Table(ctx.config.affected.clone()).try_into()?;
            for (pattern, input) in &named {
                for id in &input.configurations {
                    let known = if let Some((lane, step)) = id.split_once('/') {
                        ext.ci.lanes.get(lane).is_some_and(|lane| {
                            step.parse::<usize>()
                                .is_ok_and(|step| (1..=lane.steps.len()).contains(&step))
                        })
                    } else {
                        ext.ci.lanes.contains_key(id)
                    };
                    ensure!(
                        known,
                        "affected input {pattern} references unknown configuration {id}"
                    );
                }
            }
            let entries = plan_changes(
                &PlanContext {
                    root,
                    pins: &pins,
                    base: &base,
                    requested: &requested,
                    kind,
                    base_renderer: base_renderer.as_deref(),
                },
                &paths,
                catalog,
                &named,
            )?;
            (Some(base), entries)
        }
    };
    publish(
        root,
        &Plan {
            head,
            base,
            pipeline: requested,
            host_os: OS,
            host_arch: ARCH,
            entries,
        },
    )
}

fn inferred_pipeline() -> &'static str {
    let present = |key| env::var_os(key).is_some_and(|value| !value.is_empty());
    if present("GITLAB_CI") {
        if present("KITHARA_QUARANTINE_BASE_SHA") {
            "quarantine"
        } else if present("CI_MERGE_REQUEST_DIFF_BASE_SHA") {
            "merge-request"
        } else {
            "gitlab-branch"
        }
    } else if crate::job::is_github() {
        "github-branch"
    } else {
        "local"
    }
}

fn comparison(
    root: &Path,
    args: &AffectedArgs,
    requested: &str,
    kind: PipelineKind,
) -> Result<Comparison> {
    let mode = env::var("KITHARA_AFFECTED").unwrap_or_default();
    ensure!(
        mode.is_empty() || mode == "all",
        "unknown KITHARA_AFFECTED setting: {mode}"
    );
    if mode == "all" {
        return Ok(Comparison::Full("KITHARA_AFFECTED=all".to_owned()));
    }
    if requested != "local" && (kind.is_full() || kind == PipelineKind::Bench) {
        return Ok(Comparison::Full(format!(
            "{requested} is a full pipeline kind"
        )));
    }
    let merge_request = env::var("CI_MERGE_REQUEST_DIFF_BASE_SHA").ok();
    let quarantine = env::var("KITHARA_QUARANTINE_BASE_SHA").ok();
    let overridden = env::var("KITHARA_AFFECTED_BASE").ok();
    let source = match requested {
        "local" => BaseSource::Local,
        "merge-request" => BaseSource::GitlabMergeRequest(merge_request.as_deref()),
        "quarantine" => BaseSource::GitlabQuarantine(quarantine.as_deref()),
        "gitlab-branch" => BaseSource::GitlabBranch,
        "branch" if env::var_os("GITLAB_CI").is_some_and(|value| !value.is_empty()) => {
            BaseSource::GitlabBranch
        }
        _ => BaseSource::GithubBranch,
    };
    revisions::changes(root, source, args.base.as_deref().or(overridden.as_deref()))
}

struct GraphBase<'a> {
    path: &'a str,
    root: PathBuf,
    workspace: Workspace,
    runner_changed: bool,
}

struct EntryContext<'a> {
    root: &'a Path,
    cargo: &'a Path,
    workspace: &'a Workspace,
    inputs: &'a Inputs,
    paths: &'a BTreeSet<String>,
    snapshot: Option<&'a TempDir>,
    render_reason: Option<&'a str>,
    render_comparison: Option<&'a RenderComparison>,
    graph_base: Option<&'a GraphBase<'a>>,
    base_catalog: Option<&'a BTreeMap<String, Entry>>,
}

pub(super) fn plan_changes(
    context: &PlanContext<'_>,
    paths: &BTreeSet<String>,
    catalog: BTreeMap<String, Entry>,
    named: &BTreeMap<String, NamedInput>,
) -> Result<Vec<Planned>> {
    if let Some(path) = paths.iter().find(|path| attribution::global(path)) {
        return Ok(full_plan(catalog, &format!("global input changed: {path}")));
    }
    let changed_graph = paths.iter().find(|path| attribution::graph_input(path));
    let changed_just = paths.iter().any(|path| attribution::just_input(path));
    let toolchain = required_pin(context.pins, "nightly_toolchain")?;
    let cargo = pinned_cargo(toolchain, &BTreeMap::new())?;
    let mut workspace = graphs::workspace(context.root, &cargo, toolchain)?;
    let runner = graphs::runner(context.root, &cargo, toolchain)?;
    workspace.index_graph(&runner, &BTreeMap::new())?;
    let mut snapshot = changed_graph
        .is_some()
        .then(|| extract(context.root, context.base))
        .transpose()?;
    let graph_base = if let (Some(path), Some(dir)) = (changed_graph, snapshot.as_ref()) {
        let base_root = dir.path();
        let base_workspace = graphs::workspace(base_root, &cargo, toolchain)?;
        let base_runner = graphs::runner(base_root, &cargo, toolchain)?;
        base_workspace.validate_graph(&base_runner)?;
        let runner_changed = !runner
            .changed_targets(workspace.root(), &base_runner, base_workspace.root())?
            .is_empty();
        if runner_changed && context.base_renderer.is_none() {
            return Ok(full_plan(
                catalog,
                &format!("runner build graph changed: {path}"),
            ));
        }
        Some(GraphBase {
            path,
            root: base_root.to_path_buf(),
            workspace: base_workspace,
            runner_changed,
        })
    } else {
        None
    };
    let runner_graph_changed = graph_base
        .as_ref()
        .and_then(|base| base.runner_changed.then(|| base.path.to_owned()));
    let mut graphs = graphs::configurations(context.root, &cargo, &catalog, &mut workspace)?;
    let attribution = workspace.attribute(paths, named)?;
    let inputs = match attribution {
        Attribution::Full(reason) => {
            return Ok(full_plan(catalog, &reason));
        }
        Attribution::Changes(inputs) => inputs,
    };
    let runner_source_changed = graphs::runner_source(&runner, &inputs)
        .filter(|_| !orchestration_only(paths.iter().map(String::as_str)));
    if let Some(path) = &runner_source_changed
        && context.base_renderer.is_none()
    {
        return Ok(full_plan(
            catalog,
            &format!("runner source changed: {path}"),
        ));
    }
    let render_reason = inputs
        .rendered
        .clone()
        .or(runner_graph_changed)
        .or(runner_source_changed);
    if render_reason.is_some() && snapshot.is_none() {
        snapshot = Some(extract(context.root, context.base)?);
    }
    let base_catalog = snapshot
        .as_ref()
        .filter(|_| {
            changed_graph.is_some() || (render_reason.is_some() && context.base_renderer.is_none())
        })
        .map(|dir| load_base_catalog(dir.path(), context.pins, context.requested, context.kind))
        .transpose()?;
    let render_comparison = if let (Some(_), Some(dir)) = (&render_reason, &snapshot) {
        Some(build_render_comparison(
            context,
            dir.path(),
            &catalog,
            base_catalog.as_ref(),
            changed_just,
        )?)
    } else {
        None
    };

    let entry_context = EntryContext {
        root: context.root,
        cargo: &cargo,
        workspace: &workspace,
        inputs: &inputs,
        paths,
        snapshot: snapshot.as_ref(),
        render_reason: render_reason.as_deref(),
        render_comparison: render_comparison.as_ref(),
        graph_base: graph_base.as_ref(),
        base_catalog: base_catalog.as_ref(),
    };
    catalog
        .into_iter()
        .map(|(id, entry)| {
            let graph = graphs.remove(&id);
            plan_entry(&entry_context, id, entry, graph)
        })
        .collect()
}

fn plan_entry(
    context: &EntryContext<'_>,
    id: String,
    mut entry: Entry,
    graph: Option<UnitGraph>,
) -> Result<Planned> {
    if let Some(reason) = entry.native_graph_reason.take() {
        return Ok(Planned::full(entry, reason));
    }
    if let (Some(path), Some(dir), Some(comparison)) = (
        context.render_reason,
        context.snapshot,
        context.render_comparison,
    ) && render_changed(context.root, dir.path(), &entry, comparison)?
    {
        return Ok(Planned::full(
            entry,
            format!("rendered command changed: {path}"),
        ));
    }
    if let Some(path) = context.inputs.configuration(&id).or_else(|| {
        id.split_once('/')
            .and_then(|(lane, _)| context.inputs.configuration(lane))
    }) {
        return Ok(Planned::full(
            entry,
            format!("declared runtime input changed: {path}"),
        ));
    }
    let Some((query, graph)) = entry.test.as_ref().zip(graph) else {
        return Ok(Planned::full(entry, "native test entrypoint"));
    };
    let (mut selected, mut reason) =
        graphs::affected_tests(&graph, context.workspace, context.inputs, &query.lane().env);
    if let Some(base) = context.graph_base {
        let Some(base_query) = context
            .base_catalog
            .and_then(|catalog| catalog.get(&id))
            .and_then(|baseline| baseline.test.as_ref())
        else {
            return Ok(Planned::full(
                entry,
                format!("base has no test configuration: {}", base.path),
            ));
        };
        let base_graph = base_query.graph(&base.root, context.cargo, &[])?;
        base.workspace.validate_graph(&base_graph)?;
        let changed =
            graph.changed_targets(context.workspace.root(), &base_graph, base.workspace.root())?;
        if !changed.is_empty() {
            reason.get_or_insert_with(|| base.path.to_owned());
            selected.extend(changed);
        }
    }
    if selected.is_empty() {
        return Ok(Planned {
            configuration: id,
            decision: Decision::Skip,
            reason: match context.paths.first() {
                Some(path) if context.paths.len() == 1 => format!("no build root reaches {path}"),
                Some(_) => format!(
                    "no build root reaches any of {} changed inputs",
                    context.paths.len()
                ),
                None => "no input changed".to_owned(),
            },
            command: None,
            targets: Vec::new(),
            full_target_count: Some(graph.targets().len()),
            filter: None,
        });
    }
    let reason = reason.context("selected targets must have an input witness")?;
    plan_selected(
        context.root,
        context.workspace,
        entry,
        &graph,
        context.cargo,
        &selected,
        reason,
    )
}

fn full_plan(catalog: BTreeMap<String, Entry>, reason: &str) -> Vec<Planned> {
    catalog
        .into_values()
        .map(|entry| Planned::full(entry, reason))
        .collect()
}

fn plan_selected(
    root: &Path,
    workspace: &Workspace,
    entry: Entry,
    graph: &UnitGraph,
    cargo: &Path,
    selected: &BTreeSet<GraphTarget>,
    reason: String,
) -> Result<Planned> {
    let query = entry
        .test
        .as_ref()
        .context("selected targets need a test configuration")?;
    if !matches!(query.lane().runner, TestRunner::Nextest(_))
        || selected.iter().any(|target| !target.is_test)
    {
        return Ok(Planned::full(
            entry,
            format!("affected native build target: {reason}"),
        ));
    }
    let (flags, filter) = narrowing(workspace, selected)?;
    let narrowed = query.graph(root, cargo, &flags)?;
    workspace.validate_graph(&narrowed)?;
    if narrowed.targets() != *selected
        || !narrowed
            .changed_targets(workspace.root(), graph, workspace.root())?
            .is_empty()
    {
        return Ok(Planned::full(
            entry,
            format!("target flags would change the build: {reason}"),
        ));
    }
    let command = query.command(Some((&flags, &filter)), root)?;
    let targets = selected
        .iter()
        .map(|target| {
            let package = workspace
                .name(&target.package)
                .context("graph root is not a workspace package")?;
            Ok(format!("{package}::{}::{}", target.kind, target.name))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Planned {
        configuration: entry.name,
        decision: Decision::Selected,
        reason,
        command: Some(Invocation::from_command(&command)),
        targets,
        full_target_count: Some(graph.targets().len()),
        filter: Some(filter),
    })
}

fn narrowing(
    workspace: &Workspace,
    targets: &BTreeSet<GraphTarget>,
) -> Result<(Vec<String>, String)> {
    let mut flags = BTreeSet::new();
    let mut tests = Vec::new();
    for target in targets {
        let package = workspace
            .name(&target.package)
            .context("graph root is not a workspace package")?;
        match target.kind.as_str() {
            "lib" | "rlib" | "dylib" | "proc-macro" | "cdylib" | "staticlib" => {
                flags.insert(("--lib", None));
                let kind = if target.kind == "proc-macro" {
                    "proc-macro"
                } else {
                    "lib"
                };
                tests.push(format!("package(={package}) & kind(={kind})"));
            }
            kind @ ("bin" | "test" | "bench" | "example") => {
                let flag = match kind {
                    "bin" => "--bin",
                    "test" => "--test",
                    "bench" => "--bench",
                    _ => "--example",
                };
                flags.insert((flag, Some(target.name.as_str())));
                tests.push(format!(
                    "package(={package}) & kind(={kind}) & binary(={})",
                    target.name
                ));
            }
            kind => bail!("cannot select Cargo target kind {kind}"),
        }
    }
    let flags = flags
        .into_iter()
        .flat_map(|(flag, name)| [Some(flag), name].into_iter().flatten())
        .map(str::to_owned)
        .collect();
    Ok((flags, tests.join(" | ")))
}

fn just_environment(root: &Path) -> Result<serde_json::Value> {
    serde_json::from_slice(&checked(
        Command::new("just")
            .current_dir(root)
            .args(["--dump", "--dump-format=json"]),
        "read affected Just environment",
    )?)
    .context("parse affected Just environment")
}

fn just_environment_changed(
    head: &serde_json::Value,
    base: &serde_json::Value,
    entry: &Entry,
) -> bool {
    if entry.runner.program != "just" {
        return false;
    }
    let changed = |head: &serde_json::Value, base: &serde_json::Value| {
        ["assignments", "settings", "unexports"]
            .into_iter()
            .any(|key| head[key] != base[key])
    };
    changed(head, base)
        || entry
            .runner
            .args
            .first()
            .is_some_and(|module| changed(&head["modules"][module], &base["modules"][module]))
}

fn recipe_changed(root: &Path, base: &Path, entry: &Entry) -> Result<bool> {
    if entry.runner.program != "just" {
        return Ok(false);
    }
    let args = &entry.runner.args;
    let recipe = match args.as_slice() {
        [module, name, ..] if ["test", "platform", "quality"].contains(&module.as_str()) => {
            format!("{module}::{name}")
        }
        [name, ..] => name.clone(),
        [] => return Ok(false),
    };
    for name in [
        recipe.as_str(),
        "_xtask",
        "_xtask-unleased",
        "_xtask-ready",
        "_xtask-bootstrap",
    ] {
        let at = |path: &Path| {
            checked(
                Command::new("just")
                    .current_dir(path)
                    .args(["--show", name]),
                "render affected Just recipe",
            )
        };
        if at(root)? != at(base)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn logical_command(entry: &Entry, root: &Path) -> Result<Invocation> {
    let command = if let Some(test) = &entry.test {
        Invocation::from_command(&test.command(None, root)?)
    } else {
        let mut runner = entry.runner.clone();
        if env::current_exe()
            .ok()
            .is_some_and(|exe| Path::new(&runner.program) == exe)
        {
            consts::SELF_PROGRAM.clone_into(&mut runner.program);
        }
        runner
    };
    Ok(command.portable(root))
}

fn load_base_catalog(
    base_root: &Path,
    pins: &toml::Value,
    requested: &str,
    kind: PipelineKind,
) -> Result<BTreeMap<String, Entry>> {
    let project = ProjectConfig::load(base_root)?;
    let ext = KitharaExt::from_project_config(&project)?;
    catalog_entries(
        base_root,
        &project,
        &ext.ci,
        pins,
        CatalogSpec {
            requested,
            kind,
            needs_graphs: true,
        },
    )
}

fn render_local(
    root: &Path,
    catalog: &BTreeMap<String, Entry>,
) -> Result<BTreeMap<String, Invocation>> {
    catalog
        .iter()
        .map(|(id, entry)| Ok((id.clone(), logical_command(entry, root)?)))
        .collect()
}

fn render_with_binary(
    binary: &Path,
    checkout: &Path,
    requested: &str,
) -> Result<BTreeMap<String, Invocation>> {
    let mut command = Command::new(binary);
    command
        .current_dir(checkout)
        .env_remove("CARGO_TARGET_DIR")
        .args(["affected", "--render", "--pipeline", requested]);
    let output = checked(&mut command, "render base revision commands")?;
    serde_json::from_slice(&output).context("parse base revision rendered commands")
}

fn build_render_comparison(
    context: &PlanContext<'_>,
    base_root: &Path,
    catalog: &BTreeMap<String, Entry>,
    base_catalog: Option<&BTreeMap<String, Entry>>,
    changed_just: bool,
) -> Result<RenderComparison> {
    let head = render_local(context.root, catalog)?;
    let base = if let Some(binary) = context.base_renderer {
        render_with_binary(binary, base_root, context.requested)?
    } else {
        let base_catalog =
            base_catalog.context("base catalog must be loaded without a base renderer")?;
        render_local(base_root, base_catalog)?
    };
    let just_environment = changed_just
        .then(|| {
            Ok::<_, anyhow::Error>((
                just_environment(context.root)?,
                just_environment(base_root)?,
            ))
        })
        .transpose()?;
    Ok(RenderComparison {
        head,
        base,
        just_environment,
    })
}

fn render_changed(
    root: &Path,
    base_root: &Path,
    entry: &Entry,
    comparison: &RenderComparison,
) -> Result<bool> {
    let Some(base_render) = comparison.base.get(&entry.name) else {
        return Ok(true);
    };
    let head_render = comparison
        .head
        .get(&entry.name)
        .context("head render missing entry")?;
    if head_render != base_render {
        return Ok(true);
    }
    let Some((head, base)) = &comparison.just_environment else {
        return Ok(false);
    };
    Ok(just_environment_changed(head, base, entry) || recipe_changed(root, base_root, entry)?)
}

fn extract(root: &Path, base: &str) -> Result<TempDir> {
    let directory = tempfile::tempdir().context("create base source snapshot")?;
    let archive = tempfile::tempfile().context("create base archive")?;
    let output = workspace_command()?
        .args(["archive", "--format=tar", base])
        .current_dir(root)
        .stdout(archive.try_clone()?)
        .output()
        .context("archive comparison base")?;
    ensure!(
        output.status.success(),
        "archive comparison base: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut archive = archive;
    archive.rewind()?;
    checked(
        Command::new("tar")
            .args(["-xf", "-"])
            .current_dir(directory.path())
            .stdin(Stdio::from(archive)),
        "extract comparison base",
    )?;
    Ok(directory)
}

fn checked(command: &mut Command, label: &str) -> Result<Vec<u8>> {
    let output = command.output().with_context(|| format!("start {label}"))?;
    if !output.status.success() {
        return Err(ChildFailure::captured(
            label.to_owned(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(output.stdout)
}

fn publish(root: &Path, plan: &Plan) -> Result<()> {
    let target = root.join("target");
    fs::create_dir_all(&target)?;
    let mut temporary = tempfile::NamedTempFile::new_in(&target)?;
    serde_json::to_writer_pretty(&mut temporary, plan)?;
    temporary.write_all(b"\n")?;
    let output = target.join("affected-plan.json");
    temporary.persist(&output)?;
    for entry in &plan.entries {
        tracing::info!(configuration = %entry.configuration, decision = match entry.decision {Decision::Full => "full", Decision::Selected => "selected", Decision::Skip => "skip"}, reason = %entry.reason);
    }
    tracing::info!(path = %output.display(), "Wrote affected test plan");
    Ok(())
}

#[cfg(test)]
#[path = "command_plan_tests.rs"]
mod plan_tests;

#[cfg(test)]
mod tests {

    use super::*;

    fn all_platforms(root: &Path) -> Result<KitharaExt> {
        let mut ext = KitharaExt::load(root)?;
        for lane in ext.ci.lanes.values_mut() {
            lane.os.clear();
            if let Some(semantics) = &mut lane.semantics {
                semantics
                    .capabilities
                    .retain(|capability| !capability.starts_with("arch:"));
            }
        }
        Ok(ext)
    }

    #[test]
    fn every_configuration_graph_preserves_its_typed_build_and_environment() -> Result<()> {
        let root = crate::testing::workspace::root();
        let ext = all_platforms(&root)?;
        let planned = planned_pins(&root.join(&ext.ci.pins))?;
        let project = ProjectConfig::load(&root)?;
        let cargo = Path::new("graph-cargo");
        let mut checked = BTreeSet::new();
        for kind in PipelineKind::value_variants() {
            for entry in
                configurations(&root, &project, &ext.ci, &planned, Some(*kind), true)?.into_values()
            {
                let Some(query) = entry.test else { continue };
                let graph = Invocation::from_command(&query.graph_command(&root, cargo, &[]));
                let native = Invocation::from_command(&query.command(None, &root)?);
                let nextest = matches!(query.lane().runner, TestRunner::Nextest(_));
                let mut arguments = native.args.iter().skip(if nextest { 2 } else { 1 });
                let mut expected = vec![
                    "test".to_owned(),
                    "--no-run".to_owned(),
                    "--locked".to_owned(),
                ];
                while let Some(argument) = arguments.next() {
                    let (name, value) = argument
                        .split_once('=')
                        .map_or((argument.as_str(), None), |(name, value)| {
                            (name, Some(value))
                        });
                    match name {
                        "--cargo-profile" => {
                            expected.push("--profile".to_owned());
                            expected.push(
                                value.map_or_else(
                                    || arguments.next().unwrap().clone(),
                                    str::to_owned,
                                ),
                            );
                        }
                        "-E" | "--filterset" | "--test-threads" | "--retries" => {
                            if value.is_none() {
                                arguments.next();
                            }
                        }
                        "--profile" | "-P" if nextest => {
                            if value.is_none() {
                                arguments.next();
                            }
                        }
                        "--ignore-default-filter" | "--timings" | "--locked" | "--no-run" => {}
                        "--" => break,
                        _ => expected.push(argument.clone()),
                    }
                }
                expected.extend([
                    "--unit-graph".to_owned(),
                    "-Z".to_owned(),
                    "unstable-options".to_owned(),
                ]);
                assert_eq!(graph.args, expected, "{} / {}", kind.name(), entry.name);
                assert_eq!(graph.program, cargo.to_string_lossy());
                assert_eq!(graph.cwd, root.to_string_lossy());
                let mut environment = query.lane().env.clone();
                environment.insert("RUSTC_WRAPPER".to_owned(), String::new());
                environment.insert("RUSTC_WORKSPACE_WRAPPER".to_owned(), String::new());
                assert_eq!(graph.env, environment, "{} / {}", kind.name(), entry.name);
                checked.insert(entry.name);
            }
        }
        assert!(
            checked.len() > 1,
            "the matrix must contain distinct configurations"
        );
        Ok(())
    }

    #[test]
    fn changing_one_test_lane_profile_changes_only_its_rendered_configuration() {
        let root = crate::testing::workspace::root();
        let mut ext = KitharaExt::load(&root).unwrap();
        ext.ci.lanes.get_mut("linux-harness").unwrap().os.clear();
        let planned = planned_pins(&root.join(&ext.ci.pins)).unwrap();
        let project = ProjectConfig::load(&root).unwrap();
        let mut edited = project.clone();
        edited.test.lanes.get_mut("harness").unwrap().cargo.profile = Some("dev".to_owned());
        let render = |project: &ProjectConfig| {
            configurations(
                &root,
                project,
                &ext.ci,
                &planned,
                Some(PipelineKind::Main),
                true,
            )
            .unwrap()
        };
        let before = render(&project);
        let after = render(&edited);
        let changed = before
            .iter()
            .filter_map(|(name, entry)| {
                (logical_command(entry, &root).unwrap()
                    != logical_command(&after[name], &root).unwrap())
                .then_some(name.as_str())
            })
            .collect::<Vec<_>>();
        assert_eq!(changed, ["linux-harness/1"]);
    }

    #[test]
    fn editing_a_recipe_changes_only_the_configuration_that_runs_it() -> Result<()> {
        let base = tempfile::tempdir()?;
        let head = tempfile::tempdir()?;
        for directory in [&base, &head] {
            fs::write(
                directory.path().join("justfile"),
                concat!(
                    "mod test 'test.just'\n",
                    "_xtask:\n    @true\n",
                    "_xtask-unleased:\n    @true\n",
                    "_xtask-ready:\n    @true\n",
                    "_xtask-bootstrap:\n    @true\n",
                ),
            )?;
        }
        fs::write(
            base.path().join("test.just"),
            "one:\n    @true\ntwo:\n    @true\n",
        )?;
        fs::write(
            head.path().join("test.just"),
            "one:\n    @false\ntwo:\n    @true\n",
        )?;
        for (recipe, expected) in [("one", true), ("two", false)] {
            let id = format!("{recipe}/1");
            let entry = Entry {
                name: id,
                runner: Invocation {
                    program: "just".to_owned(),
                    args: vec!["test".to_owned(), recipe.to_owned()],
                    env: BTreeMap::new(),
                    cwd: head.path().display().to_string(),
                },
                test: None,
                native_graph_reason: None,
            };
            assert_eq!(
                recipe_changed(head.path(), base.path(), &entry)?,
                expected,
                "{recipe}"
            );
            assert!(!just_environment_changed(
                &just_environment(head.path())?,
                &just_environment(base.path())?,
                &entry,
            ));
            let original = fs::read_to_string(head.path().join("justfile"))?;
            fs::write(
                head.path().join("justfile"),
                format!("export MODE := 'new'\n{original}"),
            )?;
            assert!(just_environment_changed(
                &just_environment(head.path())?,
                &just_environment(base.path())?,
                &entry,
            ));
            fs::write(head.path().join("justfile"), original)?;
        }
        Ok(())
    }

    #[test]
    fn narrowing_keeps_the_native_command_except_for_target_selection() -> Result<()> {
        fn build_options(args: &[String]) -> Vec<&str> {
            let mut kept = Vec::new();
            let mut args = args.iter();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "-E" | "--filterset" | "--test" | "--bench" | "--example" | "--bin" => {
                        args.next();
                    }
                    "--lib" | "--no-tests=fail" => {}
                    _ => kept.push(arg.as_str()),
                }
            }
            kept
        }

        let root = crate::testing::workspace::root();
        let ext = KitharaExt::load(&root)?;
        let planned = planned_pins(&root.join(&ext.ci.pins))?;
        let project = ProjectConfig::load(&root)?;
        let mut checked = 0;
        for kind in PipelineKind::value_variants() {
            let catalog = configurations(&root, &project, &ext.ci, &planned, Some(*kind), true)?;
            for (id, entry) in catalog {
                let Some(test) = entry.test else { continue };
                if !matches!(test.lane().runner, TestRunner::Nextest(_)) {
                    continue;
                }
                let original = Invocation::from_command(&test.command(None, &root)?);
                let flags = ["--test".to_owned(), "selected-target".to_owned()];
                let narrowed =
                    Invocation::from_command(&test.command(Some((&flags, "all()")), &root)?);
                assert_eq!(narrowed.program, original.program, "{id}");
                assert_eq!(narrowed.cwd, original.cwd, "{id}");
                assert_eq!(narrowed.env, original.env, "{id}");
                assert_eq!(
                    build_options(&narrowed.args),
                    build_options(&original.args),
                    "{id}"
                );
                assert_eq!(
                    narrowed.args.iter().filter(|arg| *arg == "-E").count(),
                    1,
                    "{id}"
                );
                assert_eq!(
                    narrowed
                        .args
                        .iter()
                        .filter(|arg| *arg == "--no-tests=fail")
                        .count(),
                    1,
                    "{id}"
                );
                assert!(
                    narrowed
                        .args
                        .windows(2)
                        .any(|args| args == flags.as_slice()),
                    "{id}"
                );
                checked += 1;
            }
        }
        assert!(checked > 0);
        Ok(())
    }

    fn save_native_artifact_evidence(path: &Path, output: &[u8]) -> Result<()> {
        let mut artifacts = Vec::new();
        for line in output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let message: serde_json::Value = serde_json::from_slice(line)?;
            if message["reason"] == "compiler-artifact" {
                artifacts.extend_from_slice(line);
                artifacts.push(b'\n');
            }
        }
        fs::write(path, artifacts)?;
        Ok(())
    }

    #[test]
    fn native_artifact_evidence_excludes_build_script_environment_and_diagnostics() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("artifacts.jsonl");
        let artifact = r#"{ "reason": "compiler-artifact", "package_id": "subject" }"#;
        let input = [
            r#"{"reason":"build-script-executed","env":[["PRIVATE","private"]]}"#,
            artifact,
            r#"{"reason":"compiler-message","message":{"rendered":"private"}}"#,
        ]
        .join("\n");
        save_native_artifact_evidence(&path, input.as_bytes())?;
        assert_eq!(fs::read_to_string(path)?, format!("{artifact}\n"));
        Ok(())
    }

    struct NativeComparison {
        query: kithara_devtools::test::Configuration,
        names: Vec<String>,
    }

    fn native_comparisons(
        root: &Path,
        project: &ProjectConfig,
        ci: &CiProjectConfig,
        pins: &toml::Value,
    ) -> Result<Vec<NativeComparison>> {
        let mut comparisons: Vec<NativeComparison> = Vec::new();
        for kind in PipelineKind::value_variants() {
            let catalog = configurations(root, project, ci, pins, Some(*kind), true)?;
            let mut entries = catalog.into_values().collect::<Vec<_>>();
            entries.sort_by_key(|entry| {
                entry
                    .test
                    .as_ref()
                    .is_some_and(|query| query.lane().cargo.workspace)
            });
            for entry in entries {
                let Some(query) = entry.test else { continue };
                let name = format!("{} / {}", kind.name(), entry.name);
                if let Some(cell) = comparisons.iter_mut().find(|cell| cell.query == query) {
                    cell.names.push(name);
                    continue;
                }
                comparisons.push(NativeComparison {
                    query,
                    names: vec![name],
                });
            }
        }
        Ok(comparisons)
    }

    #[test]
    fn native_parity_covers_every_eligible_configuration_on_the_stable_pin() -> Result<()> {
        let root = crate::testing::workspace::root();
        let ext = all_platforms(&root)?;
        let pins = planned_pins(&root.join(&ext.ci.pins))?;
        let project = ProjectConfig::load(&root)?;
        let stable = required_pin(&pins, "stable_toolchain")?;
        let comparisons = native_comparisons(&root, &project, &ext.ci, &pins)?;
        let mut covered = BTreeMap::new();
        for (index, cell) in comparisons.iter().enumerate() {
            assert!(
                !comparisons[..index]
                    .iter()
                    .any(|other| other.query == cell.query)
            );
            assert_eq!(
                cell.query
                    .lane()
                    .env
                    .get("RUSTUP_TOOLCHAIN")
                    .map(String::as_str),
                Some(stable),
                "{:?}",
                cell.names
            );
            for name in &cell.names {
                assert!(
                    covered.insert(name.as_str(), &cell.query).is_none(),
                    "{name}"
                );
            }
        }
        assert!(!covered.is_empty());
        for kind in PipelineKind::value_variants() {
            let catalog = configurations(&root, &project, &ext.ci, &pins, Some(*kind), true)?;
            for (id, entry) in catalog {
                let Some(query) = entry.test else { continue };
                let name = format!("{} / {id}", kind.name());
                assert!(covered.remove(name.as_str()) == Some(&query), "{name}");
            }
        }
        assert!(covered.is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "run: just test run --lane=affected-native-parity -- --ignored --exact affected::command::tests::native_configurations_match_stable_artifacts"]
    fn native_configurations_match_stable_artifacts() -> Result<()> {
        let root = crate::testing::workspace::root();
        let ext = KitharaExt::load(&root)?;
        let planned = planned_pins(&root.join(&ext.ci.pins))?;
        let project = ProjectConfig::load(&root)?;
        let started = std::time::Instant::now();
        let directory = root.join(".ci-artifacts/affected");
        fs::create_dir_all(&directory)?;
        let mut results = Vec::new();
        let mut failures = Vec::new();
        let comparisons = native_comparisons(&root, &project, &ext.ci, &planned)?;
        for NativeComparison { query, names } in &comparisons {
            let name = names.first().context("unnamed native comparison")?;
            let compare = || -> Result<()> {
                let nightly = pinned_cargo(
                    required_pin(&planned, "nightly_toolchain")?,
                    &query.lane().env,
                )?;
                let graph = query.graph(&root, &nightly, &[])?;
                let pin = query
                    .lane()
                    .env
                    .get("RUSTUP_TOOLCHAIN")
                    .context("native Cargo pin is missing")?;
                ensure!(
                    pin == required_pin(&planned, "stable_toolchain")?,
                    "native Cargo pin {pin} differs from stable"
                );
                let stable = pinned_cargo(pin, &query.lane().env)?;
                let artifact = checked(
                    query
                        .cargo_build(&root, &stable, &[])
                        .arg("--message-format=json"),
                    "compile native Cargo test artifacts",
                )?;
                if let Err(error) = graph.verify_artifacts(&artifact) {
                    return Err(
                        match save_native_artifact_evidence(
                            &directory.join("mismatch-artifacts.jsonl"),
                            &artifact,
                        ) {
                            Ok(()) => error,
                            Err(failure) => error
                                .context(format!("save native artifact diagnostics: {failure}")),
                        },
                    );
                }
                Ok(())
            };
            let configuration_started = std::time::Instant::now();
            let result = compare();
            let seconds = configuration_started.elapsed().as_secs_f64();
            let error = result.err().map(|error| format!("{error:#}"));
            eprintln!(
                "{name}: {seconds:.3}s, {}",
                error.as_deref().unwrap_or("passed")
            );
            results.push(
                serde_json::json!({"configuration": name, "covered": names, "seconds": seconds, "error": error}),
            );
            if let Some(error) = error {
                failures.push(format!("{name}: {error}"));
                break;
            }
        }
        let identity = ["GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "CI_JOB_ID"]
            .map(|name| (name, env::var(name).ok()))
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        let mut tools = BTreeMap::new();
        for (role, pin, program) in [
            (
                "graph_cargo",
                required_pin(&planned, "nightly_toolchain")?,
                "cargo",
            ),
            (
                "native_cargo",
                required_pin(&planned, "stable_toolchain")?,
                "cargo",
            ),
            (
                "native_rustc",
                required_pin(&planned, "stable_toolchain")?,
                "rustc",
            ),
        ] {
            let path = checked(
                Command::new("rustup").args(["which", "--toolchain", pin, program]),
                "locate qualification tool",
            )?;
            let path = String::from_utf8(path)?;
            let path = Path::new(path.trim());
            let version = checked(
                Command::new(path).arg("-vV").env("RUSTUP_TOOLCHAIN", pin),
                "identify qualification tool",
            )?;
            tools.insert(
                role,
                serde_json::json!({
                    "toolchain": pin,
                    "version": String::from_utf8(version)?,
                    "sha256": hex::encode(<sha2::Sha256 as sha2::Digest>::digest(fs::read(path)?)),
                }),
            );
        }
        fs::write(
            directory.join("native.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "head": revisions::required_git(&root, &["rev-parse", "HEAD"])?.trim(),
                "os": OS, "arch": ARCH,
                "stable_toolchain": required_pin(&planned, "stable_toolchain")?,
                "nightly_toolchain": required_pin(&planned, "nightly_toolchain")?,
                "identity": identity,
                "tools": tools,
                "seconds": started.elapsed().as_secs_f64(),
                "configurations": results,
                "failures": failures,
            }))?,
        )?;
        ensure!(
            !comparisons.is_empty(),
            "no native Cargo configurations were checked"
        );
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        ensure!(
            results.len() == comparisons.len(),
            "incomplete native parity matrix"
        );
        Ok(())
    }

    #[test]
    fn stress_catalogue_uses_the_default_reproduction_and_command_units() {
        let root = crate::testing::workspace::root();
        let project = ProjectConfig::load(&root).unwrap();
        let entries = catalog::stress(&root, &project).unwrap();
        assert!(entries.contains_key("reproduction-flash-on/player"));
        assert!(entries.contains_key("rtsan-file"));
        assert!(!entries.contains_key("diagnostic/player"));
        assert_eq!(
            entries["reproduction-flash-on/player"].runner.args,
            [
                "ci",
                "stress",
                "--mode",
                "reproduction-flash-on",
                "--lane",
                "player"
            ]
        );
    }

    /// Each selected CI affected or sandbox route for the encoded-media fuzz
    /// campaign must declare its inputs and keys. That includes target source,
    /// `tests/fuzz/Cargo.toml`, prepared seeds, sealed invocation record, and
    /// prepared and working corpus paths. A pass cached from static source
    /// alone is never a fresh campaign.
    ///
    /// Profiles declare fuzz evidence custody beside their owners. A route
    /// outside campaign paths can declare nothing. A route covering any
    /// campaign path must cover every input class and bind its trust key.
    /// The generic `**/Cargo.toml` profile carries no campaign. This test
    /// watches execution inputs and fuzz-carrying lanes.
    #[test]
    fn no_affected_route_carries_the_encoded_media_campaign_without_its_input_declarations()
    -> Result<()> {
        type DeclaredGroup<'a> = (&'a str, &'a BTreeSet<String>, &'a [&'a str]);
        let root = crate::testing::workspace::root();
        let project = ProjectConfig::load(&root)?;
        let profiles: BTreeMap<String, NamedInput> = toml::Value::Table(project.affected.clone())
            .try_into()
            .context("parse affected profiles")?;
        let lanes = KitharaExt::load(&root)?.ci.lanes;
        let campaign_paths = [
            "tests/fuzz/fuzz_targets/encoded_media_decode.rs",
            "tests/fuzz/fuzz_targets",
            "crates/kithara-test-fixtures/seeds/encoded-media",
            "crates/kithara-test-fixtures/seeds/encoded-media/wav_pcm16_valid.wav",
            "tests/fuzz/artifacts",
            "tests/fuzz/artifacts/encoded_media_decode/receipts/custody.json",
        ];
        for (glob, input) in &profiles {
            let pattern =
                glob::Pattern::new(glob).with_context(|| format!("parse affected input {glob}"))?;
            if let Some(custody) = &input.custody {
                if campaign_paths.iter().any(|path| pattern.matches(path)) {
                    let declared: [DeclaredGroup<'_>; 4] = [
                        (
                            "config",
                            &custody.config,
                            &[
                                "tests/fuzz/fuzz_targets/encoded_media_decode.rs",
                                "tests/fuzz/Cargo.toml",
                            ],
                        ),
                        (
                            "corpus",
                            &custody.corpus,
                            &[
                                "crates/kithara-test-fixtures/seeds/encoded-media",
                                "crates/kithara-test-fixtures/seeds/encoded-media/wav_pcm16_valid.wav",
                                "tests/fuzz/artifacts/encoded_media_decode/corpus-1/wav_pcm16_valid.wav",
                            ],
                        ),
                        (
                            "invocation",
                            &custody.invocation,
                            &[
                                "tests/fuzz/artifacts/encoded_media_decode/receipts/invocation-1.json",
                            ],
                        ),
                        (
                            "retrieval",
                            &custody.retrieval,
                            &["tests/fuzz/artifacts/encoded_media_decode/receipts/custody-1.json"],
                        ),
                    ];
                    for (class, inputs, paths) in declared {
                        for path in paths {
                            assert!(
                                inputs.iter().any(|spec| {
                                    glob::Pattern::new(spec)
                                        .is_ok_and(|parsed| parsed.matches(path))
                                }),
                                "affected profile {glob} carries the encoded-media campaign but \
                                 declares no {class} input covering {path}"
                            );
                        }
                    }
                    for key in ["manifest_checksum", "record_checksum", "policy_checksum"] {
                        assert!(
                            custody.trust.contains(key),
                            "affected profile {glob} carries the encoded-media campaign but \
                             declares no {key} for its inputs"
                        );
                    }
                }
            } else {
                for path in campaign_paths {
                    assert!(
                        !pattern.matches(path),
                        "affected profile {glob} covers {path}; a route that covers it must declare \
                         the target metadata (the target source and its tests/fuzz/Cargo.toml policy \
                         manifest), the prepared seeds, the sealed invocation record, and the \
                         prepared and working corpus paths as inputs and keys"
                    );
                }
            }
            for id in &input.configurations {
                let lane_name = match id.split_once('/') {
                    Some((name, _)) => name,
                    None => id.as_str(),
                };
                let lane = lanes.get(lane_name).with_context(|| {
                    format!("affected profile {glob} references unknown configuration {id}")
                })?;
                let runs_campaign = lane.steps.iter().any(|step| {
                    step.args
                        .iter()
                        .any(|arg| arg == "fuzz" || arg == "fuzz-custody")
                        || step.args_by_kind.values().any(|args| {
                            args.iter()
                                .any(|arg| arg == "fuzz" || arg == "fuzz-custody")
                        })
                });
                assert!(
                    !runs_campaign,
                    "affected profile {glob} configuration {id} names lane {lane_name}, which \
                     runs the fuzz campaign"
                );
            }
        }
        Ok(())
    }
}
