use std::{
    io::{self, Write as _},
    time::Duration,
};

use anyhow::{Result, bail};
use kithara_devtools_context::{
    Ctx,
    common::{project::ArchitectureFilterConfig, scope::Scope},
};
use kithara_devtools_ratchet::source_identity::{self, CaptureRequest, ClosingCheck};

use super::{
    cli::{Lod, RuntimeMode, SemanticMode, ViewName, VizArgs},
    filter::ArchitectureFilter,
    hierarchy,
    manifest::{self, ArtifactRequest},
    mermaid,
    metrics::MetricsAnalyzer,
    scenario::{self, RunRequest, RuntimeSummary, ScenarioSummary},
    semantic::{self, EnrichRequest, SemanticState, SemanticSummary},
    source,
    trace::TraceState,
    view::{DetailLevel, Projector, ViewKind, ViewRequest},
};

/// Build architecture projections and Mermaid/JSON views according to `args`.
///
/// # Errors
/// Returns an error if metadata loading, tracing, projection, or writing output fails.
pub fn run(args: &VizArgs, ctx: &Ctx) -> Result<()> {
    let excluded_outputs = source_identity::default_excluded_outputs(ctx);
    let capture_scope = Scope::default();
    let capture_request = CaptureRequest::new(&ctx.root, &capture_scope, &excluded_outputs);
    let start_source = source_identity::capture(&capture_request)?;

    let metadata = ctx.metadata()?;
    if let Some(package) = args.krate.as_deref()
        && !metadata
            .workspace_packages()
            .iter()
            .any(|candidate| candidate.name == package)
    {
        bail!("workspace package not found: {package}");
    }
    let complete_filters = ArchitectureFilterConfig::default();
    let configured_filters = if args.include_default_excluded {
        &complete_filters
    } else {
        &ctx.config.architecture.filters
    };
    let filter = ArchitectureFilter::new(
        configured_filters,
        &args.exclude_crates,
        &args.exclude_modules,
        metadata,
    )?;
    if let Some(package) = args.krate.as_deref()
        && filter.excludes_package(package)
    {
        bail!("selected workspace package is excluded: {package}");
    }
    let mut graph = source::collect(ctx)?;
    if graph.nodes().all(|node| filter.excludes(&node.id)) {
        bail!("architecture filters removed every node from the selected projection");
    }
    if let Some(module) = args.module.as_deref()
        && filter.scope_is_fully_excluded(&graph, args.krate.as_deref(), module)
    {
        bail!("selected module scope is excluded: {module}");
    }
    let output = manifest::output_directory(&ctx.root, &start_source);
    let _custody = manifest::begin_publication(&output)?;
    let runtime = scenario::run(
        &RunRequest {
            metadata,
            config: &ctx.config.architecture,
            root: &ctx.root,
            output: &output,
            selected: args.scenario.as_deref(),
            manual_trace: args.trace.as_deref(),
            run_configured: args.runtime == RuntimeMode::Auto,
        },
        &mut graph,
    )?;
    let semantic = if args.semantic == SemanticMode::Off {
        SemanticSummary::static_only("semantic resolution disabled")
    } else {
        semantic::enrich(
            &mut graph,
            &EnrichRequest {
                filter: &filter,
                root: &ctx.root,
                program: ctx.config.tools.program("rust-analyzer"),
                timeout: Duration::from_secs(ctx.config.architecture.runtime.semantic_timeout_secs),
                module: args.module.as_deref(),
                package: args.krate.as_deref(),
                scenario: args.scenario.as_deref(),
            },
        )
    };
    let request = ViewRequest {
        kind: view_kind(args.view),
        package: args.krate.clone(),
        module: args.module.clone(),
        scenario: projection_scenario(args.scenario.as_deref(), args.trace.is_some(), &runtime),
        lod: detail_level(args),
        filter: filter.clone(),
    };
    let projector = Projector::new(&graph);
    let model = projector.project(&request);
    if model.nodes.is_empty() {
        bail!("architecture filters removed every node from the selected projection");
    }
    let details = hierarchy::plan(&projector, &request, &model);
    let analyzer = MetricsAnalyzer::new(&graph, &filter, projector.contours());
    let mut metrics = analyzer.analyze(&model, args.krate.as_deref(), args.module.as_deref());
    for detail in &details {
        metrics.insert_contour(
            detail.path.clone(),
            analyzer.analyze(
                &detail.model,
                Some(&detail.package),
                detail.module.as_deref(),
            ),
        );
    }
    let diagrams = mermaid::render_set(&model, details)?;
    let filter_summary = filter.summary(&graph);
    let artifacts = finalize_artifacts(
        &capture_request,
        &ArtifactRequest {
            args,
            budgets: &ctx.config.architecture.render,
            root: &ctx.root,
            source_identity: &start_source,
            source_drift: None,
            project: &ctx.config.project.name,
            graph: &graph,
            model: &model,
            diagrams: &diagrams,
            metrics: &metrics,
            semantic: &semantic,
            runtime: &runtime,
            filter: &filter,
            filters: &filter_summary,
        },
    )?;
    writeln!(io::stdout().lock(), "==> {}", artifacts.document.display())?;
    let warnings = degradation_warnings(args.semantic, &semantic, &runtime);
    if !warnings.is_empty() {
        let mut stderr = io::stderr().lock();
        for warning in warnings {
            writeln!(stderr, "warning: {warning}")?;
        }
    }
    if requested_evidence_degraded(
        args.semantic,
        semantic.state,
        args.scenario.as_deref(),
        args.trace.is_some(),
        &runtime,
    ) {
        bail!("explicitly requested architecture evidence degraded; artifacts were preserved");
    }
    Ok(())
}

fn degradation_warnings(
    semantic_mode: SemanticMode,
    semantic: &SemanticSummary,
    runtime: &RuntimeSummary,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if semantic_mode != SemanticMode::Off
        && matches!(
            semantic.state,
            SemanticState::Unavailable | SemanticState::TimedOut | SemanticState::Failed
        )
    {
        let diagnostics = semantic.diagnostics.join("; ");
        let warning = format!("semantic overlay degraded (`{}`)", semantic.state.as_str());
        warnings.push(if diagnostics.is_empty() {
            warning
        } else {
            format!("{warning}: {diagnostics}")
        });
    }
    for scenario in runtime
        .scenarios
        .iter()
        .filter(|scenario| scenario.is_degraded())
    {
        let mut diagnostics = scenario.trace.diagnostics.clone();
        if let Some(exit_code) = scenario.exit_code {
            diagnostics.push(format!("exit code {exit_code}"));
        }
        if let Some(stderr) = &scenario.stderr {
            diagnostics.push(format!("stderr log: {stderr}"));
        }
        let warning = format!(
            "runtime overlay `{}` degraded (scenario `{}`, trace `{}`)",
            scenario.name,
            scenario.state.as_str(),
            trace_state_name(scenario.trace.state),
        );
        warnings.push(if diagnostics.is_empty() {
            warning
        } else {
            format!("{warning}: {}", diagnostics.join("; "))
        });
    }
    warnings
}

fn requested_evidence_degraded(
    semantic_mode: SemanticMode,
    semantic_state: SemanticState,
    selected_scenario: Option<&str>,
    manual_trace_selected: bool,
    runtime: &RuntimeSummary,
) -> bool {
    let semantic_degraded = semantic_mode == SemanticMode::Required
        && matches!(
            semantic_state,
            SemanticState::Unavailable | SemanticState::TimedOut | SemanticState::Failed
        );
    let selected_scenario_degraded = selected_scenario.is_some_and(|selected| {
        runtime
            .scenarios
            .iter()
            .any(|scenario| scenario.name == selected && scenario.is_degraded())
    });
    let manual_trace_degraded = manual_trace_selected
        && runtime
            .scenarios
            .last()
            .is_some_and(ScenarioSummary::is_degraded);
    semantic_degraded || selected_scenario_degraded || manual_trace_degraded
}

fn projection_scenario(
    selected_scenario: Option<&str>,
    manual_trace_selected: bool,
    runtime: &RuntimeSummary,
) -> Option<String> {
    if let Some(selected) = selected_scenario {
        return runtime
            .scenarios
            .iter()
            .find(|scenario| scenario.name == selected)
            .filter(|scenario| !scenario.is_degraded())
            .map(|_| selected.to_string());
    }
    if manual_trace_selected {
        return runtime
            .scenarios
            .last()
            .filter(|scenario| !scenario.is_degraded())
            .map(|_| "manual".to_string());
    }
    None
}

fn trace_state_name(state: TraceState) -> &'static str {
    match state {
        TraceState::Complete => "complete",
        TraceState::Empty => "empty",
        TraceState::Truncated => "truncated",
        TraceState::Failed => "failed",
    }
}

fn detail_level(args: &VizArgs) -> DetailLevel {
    match args.lod {
        Lod::Auto if args.module.is_some() => DetailLevel::Abstractions,
        Lod::Auto if args.krate.is_some() => DetailLevel::Modules,
        Lod::Level1 if args.krate.is_none() => DetailLevel::Crates,
        Lod::Auto | Lod::Level0 => DetailLevel::Crates,
        Lod::Level1 => DetailLevel::Modules,
        Lod::Level2 => DetailLevel::Abstractions,
        Lod::Level3 => DetailLevel::Methods,
        Lod::Level4 => DetailLevel::Full,
    }
}

const fn view_kind(view: ViewName) -> ViewKind {
    match view {
        ViewName::Overview => ViewKind::Overview,
        ViewName::Hierarchy => ViewKind::Hierarchy,
        ViewName::Ownership => ViewKind::Ownership,
    }
}

fn finalize_artifacts(
    capture_request: &CaptureRequest<'_>,
    request: &ArtifactRequest<'_>,
) -> Result<manifest::ArtifactSet> {
    manifest::write_payloads(request)?;
    match source_identity::verify_closing(capture_request, request.source_identity)? {
        ClosingCheck::Unchanged(_) => manifest::publish_manifest(request),
        ClosingCheck::Drifted(drift) => {
            let drifted = ArtifactRequest {
                source_drift: Some(&drift),
                ..*request
            };
            manifest::write_payloads(&drifted)?;
            manifest::publish_manifest(&drifted)?;
            bail!(
                "source identity drifted during architecture projection: {} -> {}",
                drift.before().directory(),
                drift.after().directory()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use super::*;
    use crate::{
        cli::{Lod, ViewName},
        scenario::ScenarioState,
        trace::TraceSummary,
    };

    fn init_viz_git_fixture() -> (tempfile::TempDir, String) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("crates/demo/src")).expect("create demo");
        fs::write(root.join(".gitignore"), "/target/\n").expect("write gitignore");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/demo\"]\nresolver = \"2\"\n",
        )
        .expect("write workspace");
        fs::write(
            root.join("crates/demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write demo cargo");
        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn answer() -> u32 { 1 }\n",
        )
        .expect("write demo lib");
        assert!(
            Command::new("cargo")
                .args(["metadata", "--quiet", "--manifest-path"])
                .arg(root.join("Cargo.toml"))
                .status()
                .expect("run cargo metadata")
                .success()
        );
        let head = kithara_devtools_context::common::init_git_repo(
            root,
            &[
                ".gitignore",
                "Cargo.toml",
                "Cargo.lock",
                "crates/demo/Cargo.toml",
                "crates/demo/src/lib.rs",
            ],
        );
        (temp, head)
    }

    fn static_viz_args() -> VizArgs {
        VizArgs {
            lod: Lod::Auto,
            krate: None,
            module: None,
            scenario: None,
            trace: None,
            runtime: RuntimeMode::Off,
            semantic: SemanticMode::Off,
            exclude_crates: Vec::new(),
            exclude_modules: Vec::new(),
            view: ViewName::Overview,
            include_default_excluded: false,
        }
    }

    #[test]
    fn dirty_same_head_edits_produce_distinct_architecture_directories() {
        let (temp, head) = init_viz_git_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let args = static_viz_args();

        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn answer() -> u32 { 2 }\n",
        )
        .expect("first dirty edit");
        run(&args, &ctx).expect("first viz run");

        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn answer() -> u32 { 3 }\n",
        )
        .expect("second dirty edit");
        run(&args, &ctx).expect("second viz run");

        let mut dirs: Vec<String> = fs::read_dir(root.join("target/architecture"))
            .expect("read target/architecture")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        dirs.sort();
        assert_eq!(dirs.len(), 2, "expected two distinct dirty dirs: {dirs:?}");
        for dir in &dirs {
            assert!(dir.starts_with(&format!("{}-dirty-", &head[..12])));
            let manifest: serde_json::Value = serde_json::from_slice(
                &fs::read(
                    root.join("target/architecture")
                        .join(dir)
                        .join("manifest.json"),
                )
                .expect("read manifest"),
            )
            .expect("parse manifest");
            assert_eq!(manifest["revision"], dir.as_str());
            assert_eq!(manifest["source_identity"]["provenance"], "git_dirty");
            assert_eq!(manifest["source_identity"]["git_head"], head);
            assert_eq!(manifest["source_identity"]["directory"], dir.as_str());
        }
    }

    #[test]
    fn closing_drift_marks_architecture_manifest_incomplete_and_errors() {
        let (temp, _) = init_viz_git_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let excluded = source_identity::default_excluded_outputs(&ctx);
        let scope = Scope::default();
        let capture_request = CaptureRequest::new(root, &scope, &excluded);
        let start_source = source_identity::capture(&capture_request).expect("starting stamp");

        let args = static_viz_args();
        let metadata = ctx.metadata().expect("metadata");
        let filter = ArchitectureFilter::new(&ctx.config.architecture.filters, &[], &[], metadata)
            .expect("filter");
        let graph = source::collect(&ctx).expect("graph");
        let runtime = RuntimeSummary::default();
        let semantic = SemanticSummary::static_only("semantic resolution disabled");
        let view_request = ViewRequest {
            kind: view_kind(args.view),
            package: None,
            module: None,
            scenario: None,
            lod: detail_level(&args),
            filter: filter.clone(),
        };
        let projector = Projector::new(&graph);
        let model = projector.project(&view_request);
        let details = hierarchy::plan(&projector, &view_request, &model);
        let analyzer = MetricsAnalyzer::new(&graph, &filter, projector.contours());
        let metrics = analyzer.analyze(&model, None, None);
        let diagrams = mermaid::render_set(&model, details).expect("diagrams");
        let filter_summary = filter.summary(&graph);

        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn answer() -> u32 { 99 }\n",
        )
        .expect("drift edit");

        let _custody =
            manifest::begin_publication(&manifest::output_directory(root, &start_source))
                .expect("admit publication");

        let error = finalize_artifacts(
            &capture_request,
            &ArtifactRequest {
                args: &args,
                budgets: &ctx.config.architecture.render,
                root,
                source_identity: &start_source,
                source_drift: None,
                project: &ctx.config.project.name,
                graph: &graph,
                model: &model,
                diagrams: &diagrams,
                metrics: &metrics,
                semantic: &semantic,
                runtime: &runtime,
                filter: &filter,
                filters: &filter_summary,
            },
        )
        .expect_err("drift must fail");

        assert!(error.to_string().contains("source identity drifted"));
        let output = root
            .join("target/architecture")
            .join(start_source.directory());
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("manifest.json")).expect("read manifest"))
                .expect("parse manifest");
        assert_eq!(manifest["status"], "incomplete");
        assert_eq!(manifest["revision"], start_source.directory());
        assert_eq!(
            manifest["source_identity"]["directory"],
            start_source.directory()
        );
        assert_eq!(
            manifest["source_drift"]["before"]["directory"],
            start_source.directory()
        );
        assert_ne!(
            manifest["source_drift"]["after"]["directory"],
            start_source.directory()
        );
        let document = fs::read_to_string(output.join("architecture.md")).expect("read md");
        assert!(document.contains("Source drift:"));
    }

    #[test]
    fn a_failed_payload_keeps_diagnostics_without_an_accepted_manifest() {
        let (temp, _) = init_viz_git_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let excluded = source_identity::default_excluded_outputs(&ctx);
        let scope = Scope::default();
        let capture_request = CaptureRequest::new(root, &scope, &excluded);
        let start_source = source_identity::capture(&capture_request).expect("starting stamp");

        let args = static_viz_args();
        let metadata = ctx.metadata().expect("metadata");
        let filter = ArchitectureFilter::new(&ctx.config.architecture.filters, &[], &[], metadata)
            .expect("filter");
        let graph = source::collect(&ctx).expect("graph");
        let runtime = RuntimeSummary::default();
        let semantic = SemanticSummary::static_only("semantic resolution disabled");
        let view_request = ViewRequest {
            kind: view_kind(args.view),
            package: None,
            module: None,
            scenario: None,
            lod: detail_level(&args),
            filter: filter.clone(),
        };
        let projector = Projector::new(&graph);
        let model = projector.project(&view_request);
        let details = hierarchy::plan(&projector, &view_request, &model);
        let analyzer = MetricsAnalyzer::new(&graph, &filter, projector.contours());
        let metrics = analyzer.analyze(&model, None, None);
        let diagrams = mermaid::render_set(&model, details).expect("diagrams");
        let filter_summary = filter.summary(&graph);

        let output = manifest::output_directory(root, &start_source);
        fs::create_dir_all(&output).expect("create output");
        fs::write(
            output.join("manifest.json"),
            "{\"status\":\"static-only\"}\n",
        )
        .expect("accepted manifest");
        fs::create_dir(output.join("architecture.md")).expect("block the final document");

        let _custody = manifest::begin_publication(&output).expect("admit publication");
        let error = manifest::write_payloads(&ArtifactRequest {
            args: &args,
            budgets: &ctx.config.architecture.render,
            root,
            source_identity: &start_source,
            source_drift: None,
            project: &ctx.config.project.name,
            graph: &graph,
            model: &model,
            diagrams: &diagrams,
            metrics: &metrics,
            semantic: &semantic,
            runtime: &runtime,
            filter: &filter,
            filters: &filter_summary,
        })
        .expect_err("blocked document must fail");

        assert!(error.to_string().contains("architecture.md"));
        assert!(!output.join("manifest.json").exists());
        assert!(output.join("architecture.mmd").is_file());
    }

    #[test]
    fn a_successful_publication_resolves_every_manifest_reference() {
        let (temp, _) = init_viz_git_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let excluded = source_identity::default_excluded_outputs(&ctx);
        let scope = Scope::default();
        let capture_request = CaptureRequest::new(root, &scope, &excluded);
        let start_source = source_identity::capture(&capture_request).expect("starting stamp");

        let args = static_viz_args();
        let metadata = ctx.metadata().expect("metadata");
        let filter = ArchitectureFilter::new(&ctx.config.architecture.filters, &[], &[], metadata)
            .expect("filter");
        let graph = source::collect(&ctx).expect("graph");
        let runtime = RuntimeSummary::default();
        let semantic = SemanticSummary::static_only("semantic resolution disabled");
        let view_request = ViewRequest {
            kind: view_kind(args.view),
            package: None,
            module: None,
            scenario: None,
            lod: detail_level(&args),
            filter: filter.clone(),
        };
        let projector = Projector::new(&graph);
        let model = projector.project(&view_request);
        let details = hierarchy::plan(&projector, &view_request, &model);
        let analyzer = MetricsAnalyzer::new(&graph, &filter, projector.contours());
        let metrics = analyzer.analyze(&model, None, None);
        let diagrams = mermaid::render_set(&model, details).expect("diagrams");
        let filter_summary = filter.summary(&graph);

        let output = manifest::output_directory(root, &start_source);
        let _custody = manifest::begin_publication(&output).expect("admit publication");
        let artifacts = finalize_artifacts(
            &capture_request,
            &ArtifactRequest {
                args: &args,
                budgets: &ctx.config.architecture.render,
                root,
                source_identity: &start_source,
                source_drift: None,
                project: &ctx.config.project.name,
                graph: &graph,
                model: &model,
                diagrams: &diagrams,
                metrics: &metrics,
                semantic: &semantic,
                runtime: &runtime,
                filter: &filter,
                filters: &filter_summary,
            },
        )
        .expect("finalize artifacts");

        assert_eq!(artifacts.document, output.join("architecture.md"));
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("manifest.json")).expect("read manifest"))
                .expect("parse manifest");
        for file in manifest["files"]
            .as_object()
            .expect("manifest files")
            .values()
        {
            let name = file.as_str().expect("manifest file name");
            assert!(output.join(name).is_file(), "missing {name}");
        }
        for page in manifest["partition"]["pages"]
            .as_array()
            .expect("partition pages")
        {
            for key in ["file", "mermaid"] {
                let name = page[key].as_str().expect("page file name");
                assert!(output.join(name).is_file(), "missing {name}");
            }
        }
    }

    #[test]
    fn warnings_name_every_degraded_overlay_and_its_diagnostic() {
        let runtime = runtime(vec![scenario(
            "queue-playback",
            ScenarioState::TimedOut,
            TraceState::Empty,
        )]);

        let warnings = degradation_warnings(
            SemanticMode::Auto,
            &semantic(
                SemanticState::TimedOut,
                "rust-analyzer timed out during workspace loading",
            ),
            &runtime,
        );

        assert_eq!(
            warnings,
            [
                "semantic overlay degraded (`timed_out`): rust-analyzer timed out during workspace loading",
                "runtime overlay `queue-playback` degraded (scenario `timed_out`, trace `empty`): diagnostic",
            ]
        );
    }

    #[test]
    fn semantic_off_does_not_warn_about_missing_semantic_evidence() {
        let warnings = degradation_warnings(
            SemanticMode::Off,
            &semantic(SemanticState::Unavailable, "semantic resolution disabled"),
            &RuntimeSummary::default(),
        );

        assert!(warnings.is_empty());
    }

    #[test]
    fn required_semantic_mode_fails_for_every_missing_state() {
        for state in [
            SemanticState::Unavailable,
            SemanticState::TimedOut,
            SemanticState::Failed,
        ] {
            assert!(requested_evidence_degraded(
                SemanticMode::Required,
                state,
                None,
                false,
                &RuntimeSummary::default(),
            ));
            assert!(!requested_evidence_degraded(
                SemanticMode::Auto,
                state,
                None,
                false,
                &RuntimeSummary::default(),
            ));
        }
    }

    #[test]
    fn only_an_explicitly_selected_degraded_scenario_is_fatal() {
        let runtime = runtime(vec![scenario(
            "queue-playback",
            ScenarioState::TimedOut,
            TraceState::Empty,
        )]);

        assert!(requested_evidence_degraded(
            SemanticMode::Auto,
            SemanticState::Complete,
            Some("queue-playback"),
            false,
            &runtime,
        ));
        assert!(!requested_evidence_degraded(
            SemanticMode::Auto,
            SemanticState::Complete,
            None,
            false,
            &runtime,
        ));
        assert_eq!(
            projection_scenario(Some("queue-playback"), false, &runtime),
            None
        );
    }

    #[test]
    fn an_explicitly_supplied_empty_trace_is_fatal() {
        let runtime = runtime(vec![scenario(
            "manual",
            ScenarioState::Manual,
            TraceState::Empty,
        )]);

        assert!(requested_evidence_degraded(
            SemanticMode::Auto,
            SemanticState::Complete,
            None,
            true,
            &runtime,
        ));
        assert!(!requested_evidence_degraded(
            SemanticMode::Auto,
            SemanticState::Complete,
            None,
            false,
            &runtime,
        ));
        assert_eq!(projection_scenario(None, true, &runtime), None);
    }

    #[test]
    fn a_configured_manual_scenario_does_not_alias_the_explicit_trace() {
        let runtime = runtime(vec![
            scenario("manual", ScenarioState::Failed, TraceState::Empty),
            scenario("manual", ScenarioState::Manual, TraceState::Complete),
        ]);

        assert!(!requested_evidence_degraded(
            SemanticMode::Auto,
            SemanticState::Complete,
            None,
            true,
            &runtime,
        ));
        assert_eq!(
            projection_scenario(None, true, &runtime).as_deref(),
            Some("manual")
        );
    }

    fn runtime(scenarios: Vec<ScenarioSummary>) -> RuntimeSummary {
        RuntimeSummary { scenarios }
    }

    fn semantic(state: SemanticState, diagnostic: &str) -> SemanticSummary {
        SemanticSummary {
            state,
            diagnostics: vec![diagnostic.to_string()],
            outgoing_calls: 0,
            prepared_symbols: 0,
            requested_symbols: 0,
            resolved_edges: 0,
            skipped_symbols: 0,
            unmatched_targets: 0,
        }
    }

    fn scenario(name: &str, state: ScenarioState, trace_state: TraceState) -> ScenarioSummary {
        ScenarioSummary {
            state,
            exit_code: None,
            stderr: None,
            stdout: None,
            name: name.to_string(),
            trace: TraceSummary {
                state: trace_state,
                diagnostics: vec!["diagnostic".to_string()],
                matched_records: 0,
                records: 0,
                unmatched_records: 0,
            },
        }
    }
}
