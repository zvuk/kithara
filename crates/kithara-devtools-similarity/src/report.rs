use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use kithara_devtools_context::{
    io::{atomic_write, remove_file_if_exists, write_text_file},
    lock::FileLock,
};
use kithara_devtools_ratchet::source_identity::{SourceDrift, SourceStamp};
use serde::Serialize;

use super::{
    Direction, Profile, Substitution,
    analysis::{AbstractionKind, AbstractionRef, AnalysisReport, Candidate, Recommendation},
    chains::{self, ChainReport, Split},
};
use crate::consts;

pub(super) struct ArtifactSet {
    pub(super) document: PathBuf,
}

#[derive(Serialize)]
struct Graph<'a> {
    edges: Vec<GraphEdge>,
    nodes: Vec<GraphNode<'a>>,
    schema_version: u32,
}

#[derive(Serialize)]
struct GraphNode<'a> {
    abstraction: &'a AbstractionRef,
    id: String,
}

#[derive(Serialize)]
struct GraphEdge {
    behavior_similarity: Option<f64>,
    recommendation: Recommendation,
    source: String,
    target: String,
    overall_similarity: f64,
    state_similarity: f64,
}

#[derive(Serialize)]
struct Manifest<'a> {
    roots: &'a [String],
    revision: &'a str,
    source_identity: &'a SourceStamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_drift: Option<&'a SourceDrift>,
    status: &'static str,
    files: BTreeMap<&'static str, &'static str>,
    profile: Profile,
    include_default_excluded: bool,
    schema_version: u32,
    abstractions: usize,
    cached_comparisons: usize,
    candidates: usize,
    chains: usize,
    interned_shapes: usize,
    scanned_files: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ProdScoreboard {
    pub(super) chains_containment_ge70: usize,
    pub(super) chains_dyn: usize,
    pub(super) chains_jaccard_ge50: usize,
    pub(super) chains_total: usize,
    pub(super) native_fn_ge90_pairs: usize,
    pub(super) struct_twins_ge90: usize,
}

impl ProdScoreboard {
    pub(super) fn summary_line(&self) -> String {
        format!(
            "prod: native_fn_ge90={} struct_twins_ge90={} chains={} \
             jaccard_ge50={} containment_ge70={} dyn={}",
            self.native_fn_ge90_pairs,
            self.struct_twins_ge90,
            self.chains_total,
            self.chains_jaccard_ge50,
            self.chains_containment_ge70,
            self.chains_dyn,
        )
    }
}

#[derive(Clone, Copy)]
pub(super) struct ReportRequest<'a> {
    pub(super) output: &'a Path,
    pub(super) source_identity: &'a SourceStamp,
    pub(super) source_drift: Option<&'a SourceDrift>,
    pub(super) profile: Profile,
    pub(super) roots: &'a [String],
    pub(super) include_default_excluded: bool,
    pub(super) report: &'a AnalysisReport,
    pub(super) chains: &'a ChainReport,
}

pub(super) fn prod_scoreboard(report: &AnalysisReport, chains: &ChainReport) -> ProdScoreboard {
    let prod_chains = chains
        .chains
        .iter()
        .filter(|chain| {
            chain
                .sides
                .iter()
                .all(|side| is_prod_relative_path(side_path(&side.location)))
        })
        .collect::<Vec<_>>();
    let prod_candidates = report.candidates.iter().filter(|candidate| {
        is_prod_relative_path(&candidate.left.path) && is_prod_relative_path(&candidate.right.path)
    });
    let mut native_fn_ge90_pairs = 0usize;
    let mut struct_twins_ge90 = 0usize;
    for candidate in prod_candidates {
        if candidate.left.kind == AbstractionKind::Function && candidate.overall_similarity >= 0.90
        {
            native_fn_ge90_pairs += 1;
        }
        if candidate.is_twin(0.9) {
            struct_twins_ge90 += 1;
        }
    }
    ProdScoreboard {
        chains_containment_ge70: prod_chains
            .iter()
            .filter(|chain| chain.containment >= 0.70)
            .count(),
        chains_dyn: prod_chains
            .iter()
            .filter(|chain| chain.split == Split::Dyn)
            .count(),
        chains_jaccard_ge50: prod_chains
            .iter()
            .filter(|chain| chain.jaccard >= 0.50)
            .count(),
        chains_total: prod_chains.len(),
        native_fn_ge90_pairs,
        struct_twins_ge90,
    }
}

fn side_path(location: &str) -> &str {
    location.rsplit_once(':').map_or(location, |(path, _)| path)
}

fn is_prod_relative_path(path: &str) -> bool {
    const EXCLUDED_DIRS: &[&str] = &[
        "tests", "benches", "fixtures", "fixture", "mock", "mocks", "examples", "perf",
    ];
    const EXCLUDED_FILES: &[&str] = &[
        "test.rs",
        "tests.rs",
        "bench.rs",
        "benches.rs",
        "mock.rs",
        "mocks.rs",
        "fixture.rs",
        "fixtures.rs",
        "corpus.rs",
        "drop_fixture.rs",
    ];
    let normalized = path.replace('\\', "/");
    let parts = normalized.split('/').collect::<Vec<_>>();
    let Some((file, dirs)) = parts.split_last() else {
        return false;
    };
    !dirs
        .iter()
        .any(|dir| EXCLUDED_DIRS.contains(dir) || is_fixture_test_crate_dir(dir))
        && !EXCLUDED_FILES.contains(file)
        && !file.ends_with("_tests.rs")
        && !file.ends_with("_test.rs")
}

fn is_fixture_test_crate_dir(dir: &str) -> bool {
    dir.starts_with("kithara-fixture-") || dir.starts_with("kithara-test-")
}

const MANIFEST_FILE: &str = "manifest.json";
const PUBLICATION_LOCK: &str = ".publication.lock";

/// Admits this run as the only writer of `output` and drops earlier acceptance.
pub(super) fn begin_publication(output: &Path) -> Result<FileLock> {
    fs::create_dir_all(output)
        .with_context(|| format!("create similarity output: {}", output.display()))?;
    let lock_path = output.join(PUBLICATION_LOCK);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open similarity publication lock {}", lock_path.display()))?;
    let custody = FileLock::try_exclusive(file).with_context(|| {
        format!(
            "another run holds similarity publication custody for {}",
            output.display()
        )
    })?;
    remove_file_if_exists(&output.join(MANIFEST_FILE))?;
    Ok(custody)
}

/// Writes every payload the final manifest requires.
pub(super) fn write_payloads(request: &ReportRequest<'_>) -> Result<()> {
    let output = request.output;
    write_json(&output.join("report.json"), request.report)?;
    write_json(&output.join("graph.json"), &graph(request.report))?;
    write_json(&output.join("chains.json"), request.chains)?;
    let mut text = markdown(request);
    text.push('\n');
    text.push_str(&chains::markdown(request.chains));
    write_text(&output.join("report.md"), &text)
}

/// Publishes the final manifest for payloads that are already written.
pub(super) fn publish_manifest(request: &ReportRequest<'_>) -> Result<ArtifactSet> {
    let output = request.output;
    let status = if request.source_drift.is_some() {
        "incomplete"
    } else if request.report.candidates.is_empty() && request.chains.chains.is_empty() {
        "clean"
    } else {
        "findings"
    };
    let manifest = Manifest {
        revision: request.source_identity.directory(),
        source_identity: request.source_identity,
        source_drift: request.source_drift,
        profile: request.profile,
        roots: request.roots,
        include_default_excluded: request.include_default_excluded,
        schema_version: consts::SIMILARITY_SCHEMA_VERSION,
        status,
        scanned_files: request.report.scanned_files,
        abstractions: request.report.abstractions,
        candidates: request.report.candidates.len(),
        chains: request.chains.chains.len(),
        interned_shapes: request.report.interned_shapes,
        cached_comparisons: request.report.cached_comparisons,
        files: BTreeMap::from([
            ("chains", "chains.json"),
            ("document", "report.md"),
            ("graph", "graph.json"),
            ("manifest", MANIFEST_FILE),
            ("report", "report.json"),
        ]),
    };
    let json = serde_json::to_string_pretty(&manifest).context("serialize similarity artifact")?;
    atomic_write(&output.join(MANIFEST_FILE), format!("{json}\n").as_bytes())?;
    Ok(ArtifactSet {
        document: output.join("report.md"),
    })
}

fn graph(report: &AnalysisReport) -> Graph<'_> {
    let mut nodes = BTreeMap::new();
    for candidate in &report.candidates {
        for abstraction in [&candidate.left, &candidate.right] {
            nodes
                .entry(node_id(abstraction))
                .or_insert_with(|| abstraction);
        }
    }
    Graph {
        schema_version: consts::SIMILARITY_SCHEMA_VERSION,
        nodes: nodes
            .into_iter()
            .map(|(id, abstraction)| GraphNode { abstraction, id })
            .collect(),
        edges: report
            .candidates
            .iter()
            .map(|candidate| GraphEdge {
                source: node_id(&candidate.left),
                target: node_id(&candidate.right),
                state_similarity: candidate.state_similarity,
                behavior_similarity: candidate.behavior_similarity,
                overall_similarity: candidate.overall_similarity,
                recommendation: candidate.recommendation,
            })
            .collect(),
    }
}

fn markdown(request: &ReportRequest<'_>) -> String {
    let revision = request.source_identity.directory();
    let report = request.report;
    let scoreboard = prod_scoreboard(report, request.chains);
    let drift_line = request.source_drift.map_or_else(String::new, |drift| {
        format!(
            "- Source drift: `{}` -> `{}` (`incomplete`)\n",
            drift.before().directory(),
            drift.after().directory()
        )
    });
    let mut output = format!(
        "# Behavioral similarity\n\n\
         - Revision: `{revision}`\n\
         {drift_line}\
         - Profile: `{}`\n\
         - Rust files: {}\n\
         - Abstractions: {}\n\
         - Candidates: {}\n\
         - Interned type shapes: {}\n\
         - Cached type comparisons: {}\n\n\
         ## Prod Scoreboard\n\n\
         - native_fn_ge90_pairs: {}\n\
         - struct_twins_ge90: {}\n\
         - chains_total: {}\n\
         - chains_jaccard_ge50: {}\n\
         - chains_containment_ge70: {}\n\
         - chains_dyn: {}\n\n\
         ## Candidate map\n\n\
         ```mermaid\n\
         flowchart LR\n",
        request.profile.as_str(),
        report.scanned_files,
        report.abstractions,
        report.candidates.len(),
        report.interned_shapes,
        report.cached_comparisons,
        scoreboard.native_fn_ge90_pairs,
        scoreboard.struct_twins_ge90,
        scoreboard.chains_total,
        scoreboard.chains_jaccard_ge50,
        scoreboard.chains_containment_ge70,
        scoreboard.chains_dyn,
    );
    let aggregates = crate_aggregates(report);
    let crates = aggregates
        .keys()
        .flat_map(|(left, right)| [left.clone(), right.clone()])
        .collect::<std::collections::BTreeSet<_>>();
    let crate_ids = crates
        .into_iter()
        .enumerate()
        .map(|(index, name)| (name, format!("c{index}")))
        .collect::<BTreeMap<_, _>>();
    for (name, id) in &crate_ids {
        output.push_str(&format!("    {id}[\"{}\"]\n", mermaid_text(name)));
    }
    for ((left, right), aggregate) in aggregates {
        output.push_str(&format!(
            "    {} -->|\"{} candidates, max {:.0}%\"| {}\n",
            crate_ids[&left],
            aggregate.count,
            aggregate.maximum * 100.0,
            crate_ids[&right],
        ));
    }
    output.push_str("```\n\n## Candidates\n\n");
    if report.candidates.is_empty() {
        output.push_str("No structural or behavioral similarity candidates were found.\n");
        return output;
    }
    for (index, candidate) in report.candidates.iter().enumerate() {
        output.push_str(&candidate_markdown(index + 1, candidate));
    }
    output.push_str(
        "## Interpretation\n\n\
         Scores are candidate evidence, not proof of substitutability. Type caveats and behavior \
         differences must be checked before refactoring. Source derives are ignored as decoration; \
         generated proc-macro output is not expanded.\n",
    );
    output
}

struct CrateAggregate {
    maximum: f64,
    count: usize,
}

fn crate_aggregates(report: &AnalysisReport) -> BTreeMap<(String, String), CrateAggregate> {
    let mut aggregates: BTreeMap<(String, String), CrateAggregate> = BTreeMap::new();
    for candidate in &report.candidates {
        let left = crate_name(&candidate.left.path);
        let right = crate_name(&candidate.right.path);
        let key = if left <= right {
            (left, right)
        } else {
            (right, left)
        };
        let aggregate = aggregates.entry(key).or_insert(CrateAggregate {
            count: 0,
            maximum: 0.0,
        });
        aggregate.count += 1;
        aggregate.maximum = aggregate.maximum.max(candidate.overall_similarity);
    }
    aggregates
}

fn crate_name(path: &str) -> String {
    let mut components = path.split('/');
    if components.next() == Some("crates") {
        return components.next().unwrap_or("workspace").to_string();
    }
    path.split('/').next().unwrap_or("workspace").to_string()
}

fn candidate_markdown(index: usize, candidate: &Candidate) -> String {
    let behavior = candidate.behavior_similarity.map_or_else(
        || "n/a".to_string(),
        |score| format!("{:.1}%", score * 100.0),
    );
    let mut output = format!(
        "### {index}. `{}` and `{}`\n\n\
         - Locations: `{}:{}` and `{}:{}`\n\
         - Recommendation: **{}**\n\
         - State: {:.1}%; behavior: {behavior}; combined: {:.1}%\n",
        candidate.left.name,
        candidate.right.name,
        candidate.left.path,
        candidate.left.line,
        candidate.right.path,
        candidate.right.line,
        recommendation_name(candidate.recommendation),
        candidate.state_similarity * 100.0,
        candidate.overall_similarity * 100.0,
    );
    if !candidate.field_matches.is_empty() {
        output.push_str("- Matched fields: ");
        output.push_str(
            &candidate
                .field_matches
                .iter()
                .map(|field| {
                    format!(
                        "`{} <-> {}` (type {:.0}%, name {:.0}%, field {:.0}%)",
                        field.left,
                        field.right,
                        field.type_similarity * 100.0,
                        field.name_similarity * 100.0,
                        field.match_similarity * 100.0,
                    )
                })
                .collect::<Vec<_>>()
                .join(", "),
        );
        output.push_str(".\n");
    }
    output.push_str("\n#### Type substitutions\n\n");
    if candidate.substitutions.is_empty() {
        output.push_str("No container or ownership substitution is required.\n\n");
    } else {
        for substitution in &candidate.substitutions {
            let caveats = if substitution.caveats.is_empty() {
                "none".to_string()
            } else {
                substitution.caveats.join(", ")
            };
            output.push_str(&format!(
                "- `{}` <-> `{}`: {}, {}, source `{}`; caveats: {}.\n",
                substitution.left,
                substitution.right,
                substitution_name(substitution.substitution),
                direction_name(substitution.direction),
                substitution.source,
                caveats,
            ));
        }
        output.push('\n');
    }
    if !candidate.shared_behavior.is_empty() {
        output.push_str("#### Shared behavior evidence\n\n");
        output.push_str(
            &candidate
                .shared_behavior
                .iter()
                .map(|label| format!("`{label}`"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        output.push_str(".\n\n");
    }
    output
}

const fn recommendation_name(recommendation: Recommendation) -> &'static str {
    match recommendation {
        Recommendation::ExtractComponent => "extract component",
        Recommendation::ExtractGenericFunction => "extract generic function",
        Recommendation::GenericParameter => "consider generic parameter",
        Recommendation::Merge => "consider merge",
        Recommendation::ReviewPartialState => "review partial state overlap",
        Recommendation::ReviewStructuralOverlap => "review structural overlap",
    }
}

const fn substitution_name(substitution: Substitution) -> &'static str {
    match substitution {
        Substitution::Safe => "safe substitution",
        Substitution::Conditional => "conditional substitution",
        Substitution::Incompatible => "structurally related but incompatible",
    }
}

const fn direction_name(direction: Direction) -> &'static str {
    match direction {
        Direction::Bidirectional => "bidirectional",
        Direction::LeftToRight => "left-to-right",
        Direction::RightToLeft => "right-to-left",
    }
}

fn node_id(abstraction: &AbstractionRef) -> String {
    format!(
        "{}:{}:{}",
        abstraction.path, abstraction.line, abstraction.name
    )
}

fn mermaid_text(value: &str) -> String {
    value.replace('"', "'")
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let json = serde_json::to_string_pretty(value).context("serialize similarity artifact")?;
    write_text(path, &format!("{json}\n"))
}

fn write_text(path: &Path, value: &str) -> Result<()> {
    write_text_file(path, value.as_bytes(), "write similarity artifact:")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use kithara_devtools_context::common::scope::Scope;
    use kithara_devtools_ratchet::source_identity::{self, CaptureRequest};

    use super::*;
    use crate::{
        analysis::analyze_source,
        chains::{Chain, ChainConfig, Coverage, Origin, Side},
    };

    #[test]
    fn is_prod_relative_path_excludes_fixture_and_test_crates() {
        assert!(!is_prod_relative_path(
            "crates/kithara-fixture-gen/src/lib.rs"
        ));
        assert!(!is_prod_relative_path(
            "crates/kithara-test-fixtures/src/corpus.rs"
        ));
        assert!(is_prod_relative_path("crates/kithara-signal/src/lib.rs"));
    }

    #[test]
    fn writes_revision_scoped_explainable_artifacts() {
        let (temp, report, chains, source_identity) = report_fixture();
        let roots = vec!["crates/demo/src".to_owned()];
        let request = ReportRequest {
            output: temp.path(),
            source_identity: &source_identity,
            source_drift: None,
            profile: Profile::Advisory,
            roots: &roots,
            include_default_excluded: false,
            report: &report,
            chains: &chains,
        };
        let _custody = begin_publication(temp.path()).expect("admit publication");
        write_payloads(&request).expect("write payloads");
        let artifacts = publish_manifest(&request).expect("publish manifest");

        assert_eq!(artifacts.document, temp.path().join("report.md"));
        for file in [
            "report.md",
            "report.json",
            "graph.json",
            "chains.json",
            "manifest.json",
        ] {
            assert!(temp.path().join(file).is_file(), "missing {file}");
        }
        let markdown = fs::read_to_string(&artifacts.document).expect("read Markdown report");
        assert!(markdown.contains("Left"));
        assert!(markdown.contains("Right"));
        assert!(markdown.contains("Type substitutions"));
        assert!(markdown.contains("```mermaid"));
        assert!(markdown.contains("## Prod Scoreboard"));
        assert!(markdown.contains(&format!(
            "\n{}\n",
            kithara_devtools_context::consts::PARALLEL_CHAINS
        )));
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(temp.path().join("manifest.json")).expect("read manifest"),
        )
        .expect("manifest JSON");
        assert_eq!(manifest["schema_version"], 3);
        assert_eq!(manifest["roots"][0], "crates/demo/src");
        assert_eq!(manifest["include_default_excluded"], false);
        assert_eq!(manifest["revision"], source_identity.directory());
        assert_eq!(manifest["source_identity"]["provenance"], "unversioned");
    }

    #[test]
    fn a_failed_payload_keeps_diagnostics_without_an_accepted_manifest() {
        let (temp, report, chains, source_identity) = report_fixture();
        let roots = vec!["crates/demo/src".to_owned()];
        let output = temp.path().join("accepted");
        fs::create_dir_all(&output).expect("create output");
        fs::write(output.join(MANIFEST_FILE), "{\"status\":\"clean\"}\n")
            .expect("accepted manifest");
        fs::create_dir(output.join("report.md")).expect("block the final document");
        let request = ReportRequest {
            output: &output,
            source_identity: &source_identity,
            source_drift: None,
            profile: Profile::Advisory,
            roots: &roots,
            include_default_excluded: false,
            report: &report,
            chains: &chains,
        };

        let _custody = begin_publication(&output).expect("admit publication");
        let error = write_payloads(&request).expect_err("blocked document must fail");

        assert!(error.to_string().contains("report.md"));
        assert!(!output.join(MANIFEST_FILE).exists());
        for file in ["report.json", "graph.json", "chains.json"] {
            assert!(output.join(file).is_file(), "missing diagnostic {file}");
        }
    }

    #[test]
    fn a_contending_writer_is_refused_before_the_holder_changes() {
        let (temp, _, _, _) = report_fixture();
        let output = temp.path().join("held");
        let other = temp.path().join("free");
        fs::create_dir_all(&output).expect("create output");
        fs::write(output.join(MANIFEST_FILE), "accepted\n").expect("accepted manifest");
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(output.join(PUBLICATION_LOCK))
            .expect("open publication lock");
        let holder = FileLock::try_exclusive(lock_file).expect("hold publication custody");

        let error = begin_publication(&output).expect_err("contention must be refused");
        assert!(error.to_string().contains("publication custody"));
        assert_eq!(
            fs::read_to_string(output.join(MANIFEST_FILE)).expect("read holder manifest"),
            "accepted\n"
        );
        begin_publication(&other).expect("a different output stays admissible");

        drop(holder);
        let _custody = begin_publication(&output).expect("released custody admits a later attempt");
        assert!(!output.join(MANIFEST_FILE).exists());
    }

    #[test]
    fn the_final_manifest_appears_only_after_every_payload() {
        let (temp, report, chains, source_identity) = report_fixture();
        let roots = vec!["crates/demo/src".to_owned()];
        let output = temp.path().join("fresh");
        let request = ReportRequest {
            output: &output,
            source_identity: &source_identity,
            source_drift: None,
            profile: Profile::Advisory,
            roots: &roots,
            include_default_excluded: false,
            report: &report,
            chains: &chains,
        };

        let _custody = begin_publication(&output).expect("admit publication");
        write_payloads(&request).expect("write payloads");
        assert!(!output.join(MANIFEST_FILE).exists());

        let artifacts = publish_manifest(&request).expect("publish manifest");
        assert_eq!(artifacts.document, output.join("report.md"));
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join(MANIFEST_FILE)).expect("read manifest"))
                .expect("manifest JSON");
        for file in manifest["files"]
            .as_object()
            .expect("manifest files")
            .values()
        {
            let name = file.as_str().expect("manifest file name");
            assert!(output.join(name).is_file(), "missing {name}");
        }
    }

    fn report_fixture() -> (tempfile::TempDir, AnalysisReport, ChainReport, SourceStamp) {
        let source = r#"
                struct Left<T> { values: Vec<T> }
                struct Right<U> { values: VecDeque<U> }
            "#;
        let report = analyze_source("src/lib.rs", source).expect("analysis report");
        let sources = [("crates/demo/src/lib.rs".to_owned(), source.to_owned())];
        let chains = chains::detect(&sources, &ChainConfig::default()).expect("chain report");
        let temp = tempfile::tempdir().expect("tempdir");
        let scope = Scope::default();
        let source_identity =
            source_identity::capture(&CaptureRequest::new(temp.path(), &scope, &[]))
                .expect("capture source identity");
        (temp, report, chains, source_identity)
    }

    #[test]
    fn prod_scoreboard_counts_native_and_chain_thresholds() {
        let prod_left = AbstractionRef {
            kind: AbstractionKind::Function,
            name: "alpha".to_owned(),
            path: "crates/demo/src/a.rs".to_owned(),
            line: 10,
        };
        let prod_right = AbstractionRef {
            kind: AbstractionKind::Function,
            name: "beta".to_owned(),
            path: "crates/demo/src/b.rs".to_owned(),
            line: 20,
        };
        let test_ref = AbstractionRef {
            kind: AbstractionKind::Function,
            name: "fixture_helper".to_owned(),
            path: "crates/demo/src/fixtures/helper.rs".to_owned(),
            line: 5,
        };
        let struct_left = AbstractionRef {
            kind: AbstractionKind::Struct,
            name: "Left".to_owned(),
            path: "crates/demo/src/a.rs".to_owned(),
            line: 30,
        };
        let struct_right = AbstractionRef {
            kind: AbstractionKind::Struct,
            name: "Right".to_owned(),
            path: "crates/demo/src/b.rs".to_owned(),
            line: 40,
        };
        let candidate = |left, right, recommendation, overall, behavior| Candidate {
            left,
            right,
            behavior_similarity: behavior,
            recommendation,
            field_matches: Vec::new(),
            shared_behavior: Vec::new(),
            substitutions: Vec::new(),
            overall_similarity: overall,
            state_similarity: overall,
        };
        let report = AnalysisReport {
            candidates: vec![
                candidate(
                    prod_left,
                    prod_right.clone(),
                    Recommendation::ExtractGenericFunction,
                    0.92,
                    None,
                ),
                candidate(
                    test_ref,
                    prod_right,
                    Recommendation::ExtractGenericFunction,
                    0.99,
                    None,
                ),
                candidate(
                    struct_left,
                    struct_right,
                    Recommendation::Merge,
                    0.91,
                    Some(0.93),
                ),
            ],
            ..AnalysisReport::default()
        };
        let side = |location: &str| Side {
            entry: "fn_a".to_owned(),
            location: location.to_owned(),
            members: Vec::new(),
            inline: false,
            depth: 1,
            functions: 2,
            lines: 12,
        };
        let chains = ChainReport {
            coverage: Coverage {
                unreached_private: Vec::new(),
                functions: 0,
            },
            chains: vec![
                Chain {
                    alike: None,
                    built: None,
                    fork: None,
                    origin: Origin::Dyn,
                    split: Split::Dyn,
                    sides: [
                        side("crates/demo/src/a.rs:1"),
                        side("crates/demo/src/b.rs:2"),
                    ],
                    platform: false,
                    containment: 0.80,
                    jaccard: 0.60,
                    fns: BTreeSet::new(),
                },
                Chain {
                    alike: None,
                    built: None,
                    fork: None,
                    origin: Origin::Pair,
                    split: Split::Sequence,
                    sides: [
                        side("crates/demo/tests/case.rs:1"),
                        side("crates/demo/src/b.rs:2"),
                    ],
                    platform: false,
                    containment: 0.90,
                    jaccard: 0.90,
                    fns: BTreeSet::new(),
                },
            ],
        };
        let board = prod_scoreboard(&report, &chains);
        assert_eq!(board.native_fn_ge90_pairs, 1);
        assert_eq!(board.struct_twins_ge90, 1);
        assert_eq!(board.chains_total, 1);
        assert_eq!(board.chains_jaccard_ge50, 1);
        assert_eq!(board.chains_containment_ge70, 1);
        assert_eq!(board.chains_dyn, 1);
        assert!(board.summary_line().starts_with("prod: native_fn_ge90=1 "));
    }
}
