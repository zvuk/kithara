use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use regex::Regex;
use serde_yaml_ng::{Mapping, Value};

mod changes;
mod deps_deny;
mod throughput;

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

const MERGE_REQUEST_KIND: &str = "merge-request";
/// How a job on a host that carries `just` runs a lane.
const JUST_LANE: &str = "just ci run ";
/// How the Windows guest, which carries no `just`, runs one.
const CARGO_LANE: &str = "cargo run --locked -p xtask -- ci run ";
/// The tags of the Mac registrations that build.
const MAC_BUILD_TAGS: [&str; 4] = [
    "kithara-macos",
    "kithara-macos-1",
    "kithara-macos-2",
    "kithara-apple-device",
];
/// How a Linux pool job runs one: the command GitHub's `lane.yml` runs.
const POOL_LANE: &str = "just ci lane ";
/// The tag every Linux pool worker registers under.
const POOL_TAG: &str = "kithara-cloud-linux";
const VERDICT_REPORT_DIR: &str = ".ci-artifacts/junit/";

struct GitlabConfig {
    documents: Vec<Value>,
}

impl GitlabConfig {
    fn load(root: &Path) -> Self {
        let mut paths: Vec<_> = fs::read_dir(root.join(".gitlab/ci"))
            .expect("the pipeline directory is readable")
            .map(|entry| entry.expect("a pipeline entry is readable").path())
            .collect();
        paths.sort();
        Self {
            documents: paths.into_iter().map(yaml).collect(),
        }
    }

    fn definition(&self, name: &str) -> &Mapping {
        self.documents
            .iter()
            .find_map(|document| document.as_mapping()?.get(name)?.as_mapping())
            .unwrap_or_else(|| panic!("GitLab configuration has no `{name}` definition"))
    }

    /// Every top-level name the pipeline files declare. Job names are unique
    /// across the directory, so which file a name came from says nothing.
    fn job_names(&self) -> impl Iterator<Item = &str> {
        self.documents
            .iter()
            .flat_map(|document| mapping(document, "a GitLab pipeline file").keys())
            .filter_map(Value::as_str)
    }

    /// Top-level names whose value is a job or a template. `include` is a list.
    fn mapping_names(&self) -> impl Iterator<Item = &str> {
        self.documents.iter().flat_map(|document| {
            mapping(document, "a GitLab pipeline file")
                .iter()
                .filter(|(_, value)| value.is_mapping())
                .filter_map(|(name, _)| name.as_str())
        })
    }

    /// Every job that runs a declared lane, as (job name, lane name). The
    /// Windows host carries no `just`, so it reaches xtask through cargo, and
    /// the Linux pool runs the command GitHub runs; every spelling names the
    /// same lane, and the lane name is the first word after the subcommand.
    fn lane_jobs(&self) -> Vec<(String, String)> {
        const INVOCATIONS: [&str; 3] = [JUST_LANE, CARGO_LANE, POOL_LANE];

        let mut jobs = Vec::new();
        for document in &self.documents {
            for (name, job) in mapping(document, "a GitLab pipeline file") {
                let (Some(name), Some(job)) = (name.as_str(), job.as_mapping()) else {
                    continue;
                };
                let Some(script) = job.get("script").and_then(Value::as_sequence) else {
                    continue;
                };
                for line in script.iter().filter_map(Value::as_str) {
                    let line = line.trim();
                    let Some(lane) = INVOCATIONS
                        .iter()
                        .find_map(|invocation| line.strip_prefix(invocation))
                    else {
                        continue;
                    };
                    let lane = lane
                        .split_whitespace()
                        .next()
                        .unwrap_or_else(|| panic!("`{name}` runs a lane with no name"));
                    jobs.push((name.to_owned(), lane.to_owned()));
                }
            }
        }
        jobs
    }

    /// The pipeline kinds a job's rules admit, following `extends` and
    /// `!reference` to wherever the rules actually live.
    fn admitted_kinds(&self, job: &str) -> BTreeSet<String> {
        self.rules_owner(job).map_or_else(BTreeSet::new, |owner| {
            self.admitted_kinds_inner(&owner, false, &mut Vec::new())
        })
    }

    /// The kinds a job admits when `KITHARA_CI_PROFILE` gives GitLab the
    /// whole catalog.
    fn admitted_kinds_alone(&self, job: &str) -> BTreeSet<String> {
        self.rules_owner(job).map_or_else(BTreeSet::new, |owner| {
            self.admitted_kinds_inner(&owner, true, &mut Vec::new())
        })
    }

    fn admitted_kinds_inner(
        &self,
        owner: &str,
        alone: bool,
        stack: &mut Vec<String>,
    ) -> BTreeSet<String> {
        assert!(
            !stack.iter().any(|seen| seen == owner),
            "GitLab rule cycle through `{owner}`"
        );
        stack.push(owner.to_owned());

        let mut kinds = BTreeSet::new();
        let rules = self
            .definition(owner)
            .get("rules")
            .unwrap_or_else(|| panic!("`{owner}` owns no rules"))
            .as_sequence()
            .unwrap_or_else(|| panic!("`{owner}` rules are not a sequence"));
        for rule in rules {
            match rule {
                // A rule that guards on anything other than the pipeline kind -
                // a platform filter, the release-lane switch - admits no kind of
                // its own. It only ever refuses one the referenced sets admit.
                Value::Mapping(rule) => {
                    if rule.get("when").and_then(Value::as_str) == Some("never") {
                        continue;
                    }
                    let condition = rule.get("if").and_then(Value::as_str).unwrap_or_default();
                    kinds.extend(rule_kinds(condition, alone).into_iter().map(str::to_owned));
                }
                Value::Tagged(reference) => {
                    assert!(reference.tag == "reference", "unknown GitLab YAML tag");
                    let target = reference
                        .value
                        .as_sequence()
                        .expect("GitLab reference target is a sequence");
                    assert_eq!(target.len(), 2, "GitLab reference has two components");
                    assert_eq!(target[1].as_str(), Some("rules"));
                    let target = target[0]
                        .as_str()
                        .expect("GitLab reference owner is a string");
                    kinds.extend(self.admitted_kinds_inner(target, alone, stack));
                }
                _ => panic!("`{owner}` has an invalid rule"),
            }
        }

        stack.pop();
        kinds
    }

    fn extends(&self, name: &str) -> Vec<&str> {
        match self.definition(name).get("extends") {
            None => Vec::new(),
            Some(Value::String(parent)) => vec![parent],
            Some(Value::Sequence(parents)) => parents
                .iter()
                .map(|parent| {
                    parent
                        .as_str()
                        .unwrap_or_else(|| panic!("`{name}` has a non-string parent"))
                })
                .collect(),
            Some(_) => panic!("`{name}` has invalid parents"),
        }
    }

    fn rules_owner(&self, name: &str) -> Option<String> {
        self.rules_owner_inner(name, &mut Vec::new())
    }

    fn rules_owner_inner(&self, name: &str, stack: &mut Vec<String>) -> Option<String> {
        assert!(
            !stack.iter().any(|parent| parent == name),
            "GitLab inheritance cycle through `{name}`"
        );
        stack.push(name.to_owned());

        let mut owner = None;
        for parent in self.extends(name) {
            if let Some(parent_owner) = self.rules_owner_inner(parent, stack) {
                owner = Some(parent_owner);
            }
        }
        if self.definition(name).contains_key("rules") {
            owner = Some(name.to_owned());
        }

        stack.pop();
        owner
    }

    /// A job's variables as the runner hands them to it: the pipeline's, then
    /// each parent's over them, then the job's own. GitLab merges `variables`
    /// key by key across `extends`, where every other key is replaced whole.
    fn variables(&self, name: &str) -> Mapping {
        let mut merged = self.definition("variables").clone();
        self.merge_variables(name, &mut merged, &mut Vec::new());
        merged
    }

    fn merge_variables(&self, name: &str, merged: &mut Mapping, stack: &mut Vec<String>) {
        assert!(
            !stack.iter().any(|parent| parent == name),
            "GitLab inheritance cycle through `{name}`"
        );
        stack.push(name.to_owned());
        for parent in self.extends(name) {
            self.merge_variables(parent, merged, stack);
        }
        if let Some(own) = self
            .definition(name)
            .get("variables")
            .and_then(Value::as_mapping)
        {
            for (key, value) in own {
                merged.insert(key.clone(), value.clone());
            }
        }
        stack.pop();
    }

    fn effective_value(&self, name: &str, key: &str) -> Option<Value> {
        self.effective_value_inner(name, key, &mut Vec::new())
    }

    fn effective_value_inner(
        &self,
        name: &str,
        key: &str,
        stack: &mut Vec<String>,
    ) -> Option<Value> {
        assert!(
            !stack.iter().any(|parent| parent == name),
            "GitLab inheritance cycle through `{name}`"
        );
        stack.push(name.to_owned());

        let mut value = None;
        for parent in self.extends(name) {
            if let Some(parent_value) = self.effective_value_inner(parent, key, stack) {
                value = Some(parent_value);
            }
        }
        if let Some(own_value) = self.definition(name).get(key) {
            value = Some(own_value.clone());
        }

        stack.pop();
        value
    }

    fn decision_for_kind(&self, rules_owner: &str, kind: &str) -> Option<RuleDecision> {
        let rules = self
            .definition(rules_owner)
            .get("rules")
            .unwrap_or_else(|| panic!("`{rules_owner}` owns no rules"))
            .as_sequence()
            .unwrap_or_else(|| panic!("`{rules_owner}` rules are not a sequence"));

        for rule in rules {
            match rule {
                Value::Mapping(rule) => {
                    for key in rule.keys() {
                        let key = key
                            .as_str()
                            .unwrap_or_else(|| panic!("`{rules_owner}` has a non-string rule key"));
                        assert!(
                            matches!(key, "if" | "when" | "allow_failure" | "interruptible"),
                            "`{rules_owner}` uses unsupported rule key `{key}`"
                        );
                    }
                    let condition = rule
                        .get("if")
                        .unwrap_or_else(|| panic!("`{rules_owner}` has an unconditional rule"));
                    // A refusal guarded on another variable - the pool switch,
                    // a reused draft - decides no kind; it only takes a job out.
                    if rule.get("when").and_then(Value::as_str) == Some("never")
                        && condition.as_str().and_then(declared_kind).is_none()
                    {
                        continue;
                    }
                    let matches = pipeline_kind(condition, rules_owner) == kind;
                    if matches {
                        return Some(RuleDecision {
                            when: rule.get("when").map(|when| {
                                when.as_str()
                                    .unwrap_or_else(|| {
                                        panic!("`{rules_owner}` has a non-string `when`")
                                    })
                                    .to_owned()
                            }),
                            allow_failure: rule.get("allow_failure").map(|allowed| {
                                allowed.as_bool().unwrap_or_else(|| {
                                    panic!("`{rules_owner}` has a non-boolean `allow_failure`")
                                })
                            }),
                        });
                    }
                }
                Value::Tagged(reference) => {
                    assert!(reference.tag == "reference", "unknown GitLab YAML tag");
                    let target = reference
                        .value
                        .as_sequence()
                        .expect("GitLab reference target is a sequence");
                    assert_eq!(target.len(), 2, "GitLab reference has two components");
                    assert_eq!(target[1].as_str(), Some("rules"));
                    let target = target[0]
                        .as_str()
                        .expect("GitLab reference owner is a string");
                    if let Some(decision) = self.decision_for_kind(target, kind) {
                        return Some(decision);
                    }
                }
                _ => panic!("`{rules_owner}` has an invalid rule"),
            }
        }
        None
    }

    /// Whether a job's rules let a pipeline of `kind` in: the first rule that
    /// names this kind, or names none and guards on nothing, decides. A rule
    /// that guards on another variable is a filter that only refuses, so it is
    /// passed over.
    fn admits_kind(&self, rules_owner: &str, kind: &str) -> Option<bool> {
        let rules = self.definition(rules_owner)["rules"]
            .as_sequence()
            .unwrap_or_else(|| panic!("`{rules_owner}` rules are not a sequence"));
        for rule in rules {
            match rule {
                Value::Mapping(rule) => {
                    let decides = rule
                        .get("if")
                        .and_then(Value::as_str)
                        .is_none_or(|condition| declared_kind(condition) == Some(kind));
                    if decides {
                        return Some(rule.get("when").and_then(Value::as_str) != Some("never"));
                    }
                }
                Value::Tagged(reference) => {
                    let target = reference.value[0]
                        .as_str()
                        .expect("GitLab reference owner is a string");
                    if let Some(admitted) = self.admits_kind(target, kind) {
                        return Some(admitted);
                    }
                }
                _ => panic!("`{rules_owner}` has an invalid rule"),
            }
        }
        None
    }
}

struct RuleDecision {
    when: Option<String>,
    allow_failure: Option<bool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EffectiveRuleDecision {
    when: Option<String>,
    allow_failure: Option<bool>,
    interruptible: Option<bool>,
}

fn yaml(path: impl AsRef<Path>) -> Value {
    let path = path.as_ref();
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    serde_yaml_ng::from_str(&text)
        .unwrap_or_else(|error| panic!("{} is not valid YAML: {error}", path.display()))
}

fn mapping<'a>(value: &'a Value, context: &str) -> &'a Mapping {
    value
        .as_mapping()
        .unwrap_or_else(|| panic!("{context} is not a mapping"))
}

fn pipeline_kind<'a>(condition: &'a Value, owner: &str) -> &'a str {
    condition
        .as_str()
        .and_then(declared_kind)
        .unwrap_or_else(|| panic!("`{owner}` has an unknown rule condition"))
}

/// The kinds a rule condition admits. A rule guarded by the GitLab-only
/// profile admits its kinds only when that profile is asked about.
fn rule_kinds(condition: &str, alone: bool) -> Vec<&str> {
    if let Some(kind) = declared_kind(condition).or_else(|| path_gated_kind(condition)) {
        return vec![kind];
    }
    let Some(rest) = condition
        .strip_prefix("$KITHARA_CI_PROFILE == \"gitlab-only\" && ")
        .filter(|_| alone)
    else {
        return Vec::new();
    };
    declared_kind(rest).map_or_else(
        || {
            rest.strip_prefix("$KITHARA_PIPELINE_KIND =~ /^(")
                .and_then(|kinds| kinds.strip_suffix(")$/"))
                .map_or_else(Vec::new, |kinds| kinds.split('|').collect())
        },
        |kind| vec![kind],
    )
}

/// The pipeline kind a path-gated review rule names when paired with its base SHA.
fn path_gated_kind(condition: &str) -> Option<&str> {
    let (kind, rest) = condition.split_once(" && ")?;
    let kind = declared_kind(kind)?;
    let expected = match kind {
        "merge-request" => "$KITHARA_MERGE_REQUEST_BASE_SHA",
        "branch" | "quarantine" => "$KITHARA_QUARANTINE_BASE_SHA",
        _ => return None,
    };
    (rest == expected).then_some(kind)
}

/// The pipeline kind a rule condition names, when it names one at all.
fn declared_kind(condition: &str) -> Option<&str> {
    condition
        .strip_prefix("$KITHARA_PIPELINE_KIND == \"")?
        .strip_suffix('"')
}

/// The lane catalog both CI providers read.
fn lane_catalog(root: &Path) -> toml::Table {
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("CI lanes are a table")
        .clone()
}

fn declared_kinds(lane: &toml::Value) -> BTreeSet<String> {
    lane.get("kinds_gitlab")
        .and_then(toml::Value::as_array)
        .map(|kinds| {
            kinds
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn assert_active_review_job(config: &GitlabConfig, job: &str, expected_owner: &str, judged: bool) {
    let owner = config
        .rules_owner(job)
        .unwrap_or_else(|| panic!("`{job}` has no effective rules"));
    assert_eq!(owner, expected_owner, "`{job}` uses the wrong rules");

    let decision = config
        .decision_for_kind(&owner, MERGE_REQUEST_KIND)
        .unwrap_or_else(|| panic!("`{job}` does not run for merge requests"));
    assert_automatic_when(decision.when.as_deref(), job);

    let effective_when = config.effective_value(job, "when");
    let effective_when = effective_when.as_ref().map(|when| {
        when.as_str()
            .unwrap_or_else(|| panic!("`{job}` has a non-string effective `when`"))
    });
    assert_automatic_when(effective_when, job);
    let allow_failure = config.effective_value(job, "allow_failure");
    if judged {
        assert_eq!(
            allow_failure,
            Some(Value::Bool(true)),
            "`{job}` must report through the blocking verdict"
        );
    } else {
        assert!(allow_failure.is_none(), "`{job}` must remain blocking");
    }
}

fn assert_automatic_when(when: Option<&str>, context: &str) {
    assert!(
        matches!(when, None | Some("on_success")),
        "`{context}` is not an automatic success-gated job"
    );
}

fn assert_exact_rule(rule: &Mapping, condition: &str, when: Option<&str>) {
    let expected_keys = if when.is_some() {
        BTreeSet::from(["if", "when"])
    } else {
        BTreeSet::from(["if"])
    };
    let actual_keys: BTreeSet<&str> = rule
        .keys()
        .map(|key| key.as_str().expect("GitLab rule key is a string"))
        .collect();
    assert_eq!(actual_keys, expected_keys);
    assert_eq!(rule.get("if").and_then(Value::as_str), Some(condition));
    assert_eq!(rule.get("when").and_then(Value::as_str), when);
}

#[test]
fn merge_request_dispatch_is_admitted_without_duplicate_push_pipelines() {
    let dispatch = yaml(workspace_root().join(".gitlab-ci.yml"));
    let dispatch = mapping(&dispatch, "the dispatch pipeline");
    let workflow = mapping(
        dispatch.get("workflow").expect("dispatch has a workflow"),
        "the dispatch workflow",
    );
    let workflow_rules = workflow
        .get("rules")
        .and_then(Value::as_sequence)
        .expect("dispatch workflow rules are a sequence");
    assert_exact_rule(
        mapping(&workflow_rules[0], "the merge-request admission rule"),
        "$CI_PIPELINE_SOURCE == \"merge_request_event\"",
        None,
    );
    // A pull request's quarantine ref, a merge request's branch and every
    // other branch are verified by the pipeline made for them; a push of the
    // same commit would start a second one.
    let pushes: Vec<_> = workflow_rules
        .iter()
        .map(|rule| mapping(rule, "a workflow rule"))
        .filter(|rule| {
            rule.get("if")
                .and_then(Value::as_str)
                .is_some_and(|condition| condition.contains("\"push\""))
        })
        .collect();
    assert_eq!(pushes.len(), 1, "{pushes:?}");
    assert_exact_rule(
        pushes[0],
        "$CI_PIPELINE_SOURCE == \"push\" && $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH",
        None,
    );

    let review = mapping(
        dispatch
            .get("dispatch:merge-request")
            .expect("dispatch has a merge-request job"),
        "the merge-request dispatch",
    );
    assert_eq!(
        review.get("extends").and_then(Value::as_str),
        Some(".dispatch")
    );
    let variables = mapping(
        review
            .get("variables")
            .expect("review dispatch has variables"),
        "the review dispatch variables",
    );
    assert_eq!(
        variables
            .get("KITHARA_PIPELINE_KIND")
            .and_then(Value::as_str),
        Some(MERGE_REQUEST_KIND)
    );
    let review_rules = review
        .get("rules")
        .and_then(Value::as_sequence)
        .expect("review dispatch rules are a sequence");
    assert_eq!(review_rules.len(), 1);
    let review_rule = mapping(&review_rules[0], "the review dispatch rule");
    assert_exact_rule(
        review_rule,
        "$CI_PIPELINE_SOURCE == \"merge_request_event\"",
        None,
    );
    assert!(!review.contains_key("trigger"));
    assert_automatic_when(
        review
            .get("when")
            .map(|when| when.as_str().expect("review dispatch `when` is a string")),
        "dispatch:merge-request",
    );
    assert!(!review.contains_key("allow_failure"));

    let template = mapping(
        dispatch
            .get(".dispatch")
            .expect("dispatch has a shared template"),
        "the dispatch template",
    );
    assert_automatic_when(
        template
            .get("when")
            .map(|when| when.as_str().expect("dispatch template `when` is a string")),
        ".dispatch",
    );
    assert!(!template.contains_key("allow_failure"));
    let trigger = mapping(
        template
            .get("trigger")
            .expect("dispatch template has a trigger"),
        "the template trigger",
    );
    assert_eq!(
        trigger.get("strategy").and_then(Value::as_str),
        Some("depend")
    );
    let includes = trigger
        .get("include")
        .and_then(Value::as_sequence)
        .expect("template trigger includes child configuration");
    assert!(includes.iter().any(|include| {
        include
            .as_mapping()
            .and_then(|include| include.get("local"))
            .and_then(Value::as_str)
            == Some(".gitlab/ci/pipeline.yml")
    }));
}

#[test]
fn bench_preview_is_optional_and_outside_the_verdict() {
    let config = GitlabConfig::load(&workspace_root());
    for name in ["deep:rtsan", "deep:bench", "deep:bench-macos"] {
        let rules = config
            .definition(name)
            .get("rules")
            .and_then(Value::as_sequence)
            .unwrap();
        for kind in ["branch", "merge-request", "quarantine"] {
            let condition = format!("$KITHARA_PIPELINE_KIND == \"{kind}\"");
            let rule = rules
                .iter()
                .filter_map(Value::as_mapping)
                .find(|rule| rule.get("if").and_then(Value::as_str) == Some(condition.as_str()))
                .unwrap();
            assert_eq!(rule.get("when").and_then(Value::as_str), Some("manual"));
            assert_eq!(
                rule.get("allow_failure").and_then(Value::as_bool),
                Some(true)
            );
            assert_eq!(
                rule.get("interruptible").and_then(Value::as_bool),
                Some(true)
            );
        }
    }
    let needs = config
        .definition("verdict")
        .get("needs")
        .and_then(Value::as_sequence)
        .unwrap();
    for name in ["deep:bench", "deep:bench-macos"] {
        assert!(
            !needs
                .iter()
                .any(|need| need.get("job").and_then(Value::as_str) == Some(name))
        );
    }
}

#[test]
fn bench_pipeline_is_admitted_only_on_the_native_default_branch() {
    let dispatch = yaml(workspace_root().join(".gitlab-ci.yml"));
    let expected = "($CI_PIPELINE_SOURCE == \"web\" || $CI_PIPELINE_SOURCE == \"api\") && $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH && $BENCH_TARGET && $RUN_BENCHMARKS == \"1\"";
    let rules = dispatch["dispatch:bench"]["rules"].as_sequence().unwrap();
    assert_eq!(rules.len(), 1);
    assert_exact_rule(rules[0].as_mapping().unwrap(), expected, None);
    let workflow = &dispatch["workflow"];
    let admission = workflow["rules"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|rule| rule.get("if").and_then(Value::as_str) == Some(expected))
        .expect("the workflow admits benchmark requests");
    assert_eq!(
        workflow["auto_cancel"]["on_new_commit"].as_str(),
        Some("interruptible")
    );
    assert_eq!(
        admission["auto_cancel"]["on_new_commit"].as_str(),
        Some("none"),
        "a queued benchmark must survive unrelated controller commits"
    );
    assert_eq!(
        dispatch["dispatch:bench"]["variables"]["KITHARA_PIPELINE_KIND"].as_str(),
        Some("bench")
    );
    assert_eq!(
        dispatch["dispatch:bench"]["interruptible"].as_bool(),
        Some(false)
    );
}

#[test]
fn child_pipeline_includes_apple_lanes_and_the_blocking_verdict() {
    let pipeline = yaml(workspace_root().join(".gitlab/ci/pipeline.yml"));
    let pipeline = mapping(&pipeline, "the child pipeline");
    let includes: BTreeSet<&str> = pipeline
        .get("include")
        .and_then(Value::as_sequence)
        .expect("child pipeline includes lane definitions")
        .iter()
        .map(|include| {
            include
                .as_mapping()
                .and_then(|include| include.get("local"))
                .and_then(Value::as_str)
                .expect("child include has a local path")
        })
        .collect();
    assert!(includes.contains(".gitlab/ci/common.yml"));
    assert!(includes.contains(".gitlab/ci/apple.yml"));
    assert!(includes.contains(".gitlab/ci/verdict.yml"));

    let verdict = yaml(workspace_root().join(".gitlab/ci/verdict.yml"));
    let verdict = mapping(&verdict, "the verdict pipeline");
    let verdict = mapping(
        verdict
            .get("verdict")
            .expect("the verdict pipeline has a job"),
        "the verdict job",
    );
    assert_eq!(verdict.get("when").and_then(Value::as_str), Some("always"));
    assert!(!verdict.contains_key("allow_failure"));
}

#[test]
fn the_branch_verdict_downloads_both_apple_test_producers() {
    let config = GitlabConfig::load(&workspace_root());
    let jobs = config.lane_jobs();
    let producers: BTreeSet<&str> = config.definition("verdict")["needs"]
        .as_sequence()
        .expect("verdict needs producers")
        .iter()
        .map(|need| need["job"].as_str().expect("a verdict need names a job"))
        .filter(|job| config.admitted_kinds(job).contains("branch"))
        .map(|job| {
            jobs.iter()
                .find(|(name, _)| name == job)
                .map(|(_, lane)| lane.as_str())
                .expect("a verdict producer runs a lane")
        })
        .collect();
    assert_eq!(producers, BTreeSet::from(["apple-net-units", "apple-test"]));
}

#[test]
fn judged_jobs_stage_only_checkout_cleaned_verdict_evidence() {
    let root = workspace_root();
    for file in ["apple.yml", "android.yml", "verdict.yml"] {
        let document = yaml(root.join(".gitlab/ci").join(file));
        let jobs = mapping(&document, "a CI lane document");
        for (name, definition) in jobs {
            let Some(name) = name.as_str() else {
                continue;
            };
            let Some(paths) = definition
                .as_mapping()
                .and_then(|definition| definition.get("artifacts"))
                .and_then(Value::as_mapping)
                .and_then(|artifacts| artifacts.get("paths"))
                .and_then(Value::as_sequence)
            else {
                continue;
            };
            let verdict_paths = paths
                .iter()
                .filter_map(Value::as_str)
                .filter(|path| path.ends_with("junit/"))
                .collect::<Vec<_>>();
            assert!(
                verdict_paths.iter().all(|path| *path == VERDICT_REPORT_DIR),
                "`{name}` stages verdict evidence outside the checkout-cleaned owner"
            );
        }
    }

    let pipeline = yaml(root.join(".gitlab/ci/pipeline.yml"));
    let variables = mapping(
        mapping(&pipeline, "the child pipeline")
            .get("variables")
            .expect("child pipeline has variables"),
        "the child pipeline variables",
    );
    let clean = variables
        .get("GIT_CLEAN_FLAGS")
        .and_then(Value::as_str)
        .expect("child pipeline defines checkout cleanup");
    assert!(!clean.contains(".ci-artifacts"));
}

/// A suite run on a native host writes its hang dumps where the job uploads
/// them. Left unnamed, the harness falls back to the host's scratch root,
/// which every job of the same trust shares and no job uploads; `target` is
/// no better here, since it links to the lane's build and outlives the job.
/// The checkout-cleaned evidence directory holds only this job's dumps.
#[test]
fn every_gitlab_suite_run_uploads_its_own_hang_dumps() {
    const DUMP_DIR: &str = "KITHARA_HANG_DUMP_DIR";
    const ROOT: &str = "{root}/";
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);

    let mut checked = 0;
    for (job, lane_name) in config.lane_jobs() {
        let Some(lane) = lanes.get(&lane_name) else {
            continue;
        };
        let suites = lane
            .get("steps")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|step| {
                step.get("args")
                    .and_then(toml::Value::as_array)
                    .is_some_and(|args| {
                        let args = args
                            .iter()
                            .filter_map(toml::Value::as_str)
                            .collect::<Vec<_>>();
                        matches!(args.as_slice(), ["test", "run", ..])
                            && !args.contains(&"--no-run")
                    })
            });
        for step in suites {
            let dir = step
                .get("env")
                .and_then(|env| env.get(DUMP_DIR))
                .and_then(toml::Value::as_str)
                .unwrap_or_else(|| panic!("lane `{lane_name}` runs a suite without {DUMP_DIR}"));
            let relative = dir
                .strip_prefix(ROOT)
                .filter(|relative| relative.starts_with(".ci-artifacts/"))
                .unwrap_or_else(|| {
                    panic!(
                        "lane `{lane_name}` writes hang dumps outside the cleaned checkout: {dir}"
                    )
                });
            let artifacts = config
                .effective_value(&job, "artifacts")
                .unwrap_or_else(|| panic!("job `{job}` uploads no artifacts"));
            assert_eq!(
                artifacts["when"].as_str(),
                Some("always"),
                "job `{job}` drops its hang dumps when it fails"
            );
            let uploaded = format!("{}/", relative.trim_end_matches('/'));
            assert!(
                artifacts["paths"]
                    .as_sequence()
                    .is_some_and(|paths| paths.iter().any(|path| path.as_str() == Some(&uploaded))),
                "job `{job}` does not upload `{uploaded}`"
            );
            checked += 1;
        }
    }

    assert!(checked > 0, "no GitLab job runs a suite lane");
}

/// A lane on a host that carries `just` builds in a build root of its own
/// checkout's, beside the checkout rather than in it: the runner cleans the
/// checkout before every job. Cargo is told the root, and the lane runner
/// builds behind the alias inside it. The bootstrap build sits in the same
/// root, and the compiler-cache server is the checkout's, so two jobs on one
/// runner never share one, nor retire the one the other compiles through.
#[test]
fn every_lane_run_through_just_builds_in_a_root_beside_its_own_checkout() {
    const CHECKOUT: &str = "${CI_PROJECT_DIR}";
    let config = GitlabConfig::load(&workspace_root());
    let jobs: BTreeSet<String> = config
        .lane_jobs()
        .into_iter()
        .map(|(job, _)| job)
        .filter(|job| {
            config
                .definition(job)
                .get("script")
                .and_then(Value::as_sequence)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|line| line.trim().starts_with(JUST_LANE))
        })
        .collect();
    assert!(!jobs.is_empty(), "no job runs a lane through `just`");

    for job in jobs {
        let variables = config.variables(&job);
        let value = |key: &str| {
            variables
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("`{job}` names no {key}"))
                .to_owned()
        };
        let root = value("CARGO_TARGET_DIR");
        let bootstrap = value("KITHARA_XTASK_TARGET");
        assert_eq!(
            Path::new(&bootstrap).parent(),
            Some(Path::new(&root)),
            "`{job}` bootstraps outside the root it builds in"
        );
        let sibling = root.strip_prefix(&format!("{CHECKOUT}/../"));
        assert!(
            sibling.is_some_and(|name| !name.is_empty() && name != ".." && !name.contains('/')),
            "`{job}` builds in {root}, not beside its checkout"
        );
        let socket = value("SCCACHE_SERVER_UDS");
        for identity in ["${CI_RUNNER_SHORT_TOKEN}", "${CI_CONCURRENT_PROJECT_ID}"] {
            assert!(
                socket.contains(identity),
                "`{job}` compiles through {socket}, which is not its checkout's own"
            );
        }
    }
}

#[test]
fn macos_review_jobs_can_use_either_native_registration() {
    let config = GitlabConfig::load(&workspace_root());
    let registrations = [
        ["kithara-macos", "kithara-macos-1"],
        ["kithara-macos", "kithara-macos-2"],
    ];
    for job in [
        "apple:lint",
        "apple:net-units",
        "apple:test",
        "apple:xcframework",
    ] {
        let tags = config.effective_value(job, "tags").expect("job has tags");
        let tags = tags.as_sequence().expect("job tags are a sequence");
        assert!(!tags.is_empty(), "`{job}` must select the native pool");
        for registration in registrations {
            assert!(
                tags.iter()
                    .all(|tag| tag.as_str().is_some_and(|tag| registration.contains(&tag))),
                "`{job}` cannot use free registration {registration:?}: {tags:?}"
            );
        }
    }
}

#[test]
fn verdict_runs_on_the_linux_pool_with_persistent_journal() {
    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        job_tags(&config, "verdict"),
        vec![POOL_TAG.to_owned()],
        "verdict must run on the Linux pool rather than consuming a Mac slot"
    );
    assert_eq!(
        config
            .variables("verdict")
            .get("KITHARA_VERDICT_JOURNAL")
            .and_then(Value::as_str),
        Some("/cache/fixtures/verdict/journal.json"),
        "verdict must point its journal at the persistent shared volume"
    );
}

/// The tags a job takes, following `extends`.
fn job_tags(config: &GitlabConfig, job: &str) -> Vec<String> {
    config
        .effective_value(job, "tags")
        .and_then(|tags| tags.as_sequence().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The host's executable is what its periodic agents and the control
/// registration run, so only reviewed default-branch code replaces it, and it
/// is built on a build registration.
#[test]
fn only_a_merge_replaces_the_host_executable_and_a_build_slot_builds_it() {
    let config = GitlabConfig::load(&workspace_root());
    let job = "host:replace-binary";
    assert_eq!(
        config.admitted_kinds(job),
        BTreeSet::from(["main".to_owned()]),
        "only reviewed default-branch code replaces the host's executable"
    );
    let tags = job_tags(&config, job);
    assert!(
        tags.iter()
            .all(|tag| MAC_BUILD_TAGS.contains(&tag.as_str())),
        "`{job}` builds the executable, so it takes a build registration: {tags:?}"
    );
    let script = config
        .effective_value(job, "script")
        .and_then(|lines| lines.as_sequence().cloned())
        .unwrap_or_default();
    assert_eq!(
        script.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
        ["just ci host mac --pins .config/ci-pins.toml replace-binary"]
    );
}

/// A Mac build slot is spent only on work the lane catalog places on macOS.
#[test]
fn mac_build_registrations_run_only_lanes_the_catalog_places_on_macos() {
    let config = GitlabConfig::load(&workspace_root());
    let lanes = lane_catalog(&workspace_root());
    let mut checked = 0;
    for (job, lane) in config.lane_jobs() {
        if !job_tags(&config, &job)
            .iter()
            .any(|tag| MAC_BUILD_TAGS.contains(&tag.as_str()))
        {
            continue;
        }
        let Some(declared) = lanes.get(&lane) else {
            continue;
        };
        let os = match declared.get("os") {
            Some(toml::Value::String(os)) => vec![os.as_str()],
            Some(toml::Value::Array(os)) => os.iter().filter_map(toml::Value::as_str).collect(),
            _ => panic!("ext.ci.lanes.{lane} declares no os"),
        };
        assert!(
            os.contains(&"macos"),
            "`{job}` spends a Mac build slot on `{lane}`, which runs on {os:?}"
        );
        checked += 1;
    }
    assert!(checked > 0, "no Mac build job runs a catalog lane");
}

#[test]
fn each_independent_store_has_a_default_branch_source_publisher() {
    let lanes = lane_catalog(&workspace_root());
    let gitlab = GitlabConfig::load(&workspace_root());
    for (name, os) in [("apple-lint", "macos"), ("linux-lint", "linux")] {
        assert_eq!(lanes[name]["publishes_sources"].as_bool(), Some(true));
        assert_eq!(lanes[name]["os"].as_str(), Some(os));
    }
    assert!(gitlab.admitted_kinds("apple:lint").contains("main"));
    assert!(gitlab.admitted_kinds("linux:lint").contains("main"));
    assert!(
        lanes["linux-lint"]["kinds_github"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kind| kind.as_str() == Some("main"))
    );
}

#[test]
fn cache_evidence_uploads_only_the_current_job_even_when_it_fails() {
    let config = GitlabConfig::load(&workspace_root());
    let default = &config.definition("default")["artifacts"];
    let target = ".ci-artifacts/cache/gitlab-$CI_JOB_ID-*.json";
    for (name, _) in config.lane_jobs() {
        let artifact = config
            .effective_value(&name, "artifacts")
            .unwrap_or_else(|| default.clone());
        let paths = artifact["paths"].as_sequence().expect("artifact paths");
        assert!(
            paths.iter().any(|path| path.as_str() == Some(target)),
            "{name}: missing current-job cache report"
        );
        assert!(
            !paths
                .iter()
                .any(|path| path
                    .as_str()
                    .is_some_and(|path| path == ".ci-artifacts/cache/"
                        || path == ".ci-artifacts/cache/job.json")),
            "{name}: uploads inherited cache reports"
        );
        assert_eq!(
            artifact["when"].as_str(),
            Some("always"),
            "{name}: loses failure evidence"
        );
    }
}

#[test]
fn verdict_downloads_every_judged_apple_report() {
    let verdict = yaml(workspace_root().join(".gitlab/ci/verdict.yml"));
    let verdict = mapping(&verdict, "the verdict pipeline");
    let verdict = mapping(
        verdict
            .get("verdict")
            .expect("the verdict pipeline has a job"),
        "the verdict job",
    );
    let verdict_needs: BTreeSet<&str> = verdict
        .get("needs")
        .and_then(Value::as_sequence)
        .expect("the verdict declares judged jobs")
        .iter()
        .map(|need| {
            let need = mapping(need, "a verdict dependency");
            assert_eq!(need.get("artifacts").and_then(Value::as_bool), Some(true));
            assert_eq!(need.get("optional").and_then(Value::as_bool), Some(true));
            need.get("job")
                .and_then(Value::as_str)
                .expect("a verdict dependency names its job")
        })
        .collect();
    for job in [
        "apple:net-units",
        "apple:test",
        "apple:test-flash-off",
        "apple:swift-test",
        "apple:ios-test",
    ] {
        assert!(verdict_needs.contains(job), "verdict must judge `{job}`");
    }
}

#[test]
fn an_open_merge_request_runs_the_complete_apple_review_matrix() {
    let config = GitlabConfig::load(&workspace_root());
    let expected_jobs = BTreeSet::from([
        "apple:ios",
        "apple:ios-test",
        "apple:ios-test-build",
        "apple:lint",
        "apple:msrv",
        "apple:net-units",
        "apple:pr-tests",
        "apple:safari",
        "apple:swift-test",
        "apple:test",
        "apple:test-flash-off",
        "apple:xcframework",
    ]);
    let actual_jobs: BTreeSet<&str> = config
        .job_names()
        .filter(|name| name.starts_with("apple:"))
        .collect();
    assert_eq!(actual_jobs, expected_jobs);

    for (job, owner, judged) in [
        ("apple:lint", "apple:lint", false),
        ("apple:net-units", ".rules-verify-and-branch", true),
        ("apple:test", ".rules-verify-and-branch", true),
        // The jobs that read the framework need it in a repeat of failed
        // jobs too, so it keeps the kinds without the repeat's refusal.
        ("apple:xcframework", "apple:xcframework", false),
        ("apple:ios", ".rules-verify", false),
        // The simulator suite blocks rather than reports: no other host can
        // answer for the iOS surface. A draft is a branch and leaves it to the
        // review that follows.
        ("apple:ios-test", ".rules-verify", false),
    ] {
        assert_active_review_job(&config, job, owner, judged);
    }
}

#[test]
fn apple_network_units_upload_their_own_verdict_evidence() {
    let config = GitlabConfig::load(&workspace_root());
    let leaf = config.definition("apple:net-units");
    let artifacts = &leaf["artifacts"];
    assert_eq!(
        artifacts["reports"]["junit"].as_str(),
        Some(".ci-artifacts/junit/apple-net-units.xml")
    );
    let paths: BTreeSet<&str> = artifacts["paths"]
        .as_sequence()
        .expect("the producer names its artifacts")
        .iter()
        .map(|value| value.as_str().expect("an artifact path"))
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            ".ci-artifacts/cache/gitlab-$CI_JOB_ID-*.json",
            ".ci-artifacts/junit/apple-net-units.xml",
            ".ci-artifacts/junit/apple-net-units.selection.json",
            ".ci-artifacts/junit/apple-net-units.failed",
            ".ci-artifacts/hang/",
        ])
    );
    assert_eq!(
        leaf["needs"],
        serde_yaml_ng::from_str::<Value>("[{job: apple:pr-tests, optional: true}]").unwrap(),
        "the suite waits only for the draft's test block check"
    );
}

/// PR #1043 changed `tests/wasm-runner` to fix Safari, and its merge ran no
/// Safari at all; the nightly after it hung in the runner. A change to what
/// drives the browser now brings Safari into the review that judges it.
#[test]
fn a_change_to_the_browser_runner_brings_safari_into_review() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);
    let globs = lanes["apple-safari"]["path_globs"]
        .as_array()
        .expect("Safari names the paths a review runs it for");
    assert!(
        globs.iter().filter_map(toml::Value::as_str).any(|glob| {
            glob::Pattern::new(glob)
                .expect("a valid path glob")
                .matches("tests/wasm-runner/src/driver.rs")
        }),
        "a runner change does not schedule Safari"
    );
    let kinds = config.admitted_kinds_alone("apple:safari");
    for kind in ["branch", MERGE_REQUEST_KIND, "quarantine", "nightly"] {
        assert!(kinds.contains(kind), "Safari does not run in {kind}");
    }
}

/// A review job gated on changed paths names exactly its lane's
/// `path_globs`, the paths the lane selection reads as well.
#[test]
fn a_path_gated_review_job_names_its_lanes_paths() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);
    let mut checked = 0;
    for (job, lane_name) in config.lane_jobs() {
        let Some(globs) = lanes
            .get(&lane_name)
            .and_then(|lane| lane.get("path_globs"))
            .and_then(toml::Value::as_array)
        else {
            continue;
        };
        let globs = globs
            .iter()
            .filter_map(toml::Value::as_str)
            .collect::<BTreeSet<_>>();
        let owner = config
            .rules_owner(&job)
            .unwrap_or_else(|| panic!("`{job}` has no rules"));
        let rules = config.definition(&owner)["rules"]
            .as_sequence()
            .expect("rules are a sequence");
        for (kind, base_var) in [
            ("branch", "$KITHARA_QUARANTINE_BASE_SHA"),
            (MERGE_REQUEST_KIND, "$KITHARA_MERGE_REQUEST_BASE_SHA"),
            ("quarantine", "$KITHARA_QUARANTINE_BASE_SHA"),
        ] {
            let condition = format!("$KITHARA_PIPELINE_KIND == \"{kind}\" && {base_var}");
            let rule = rules
                .iter()
                .filter_map(Value::as_mapping)
                .find(|rule| rule.get("if").and_then(Value::as_str) == Some(condition.as_str()))
                .unwrap_or_else(|| panic!("`{job}` has no {kind} rule"));
            let changes = rule
                .get("changes")
                .unwrap_or_else(|| panic!("`{job}` runs every {kind} change"));
            assert_eq!(
                changes.get("compare_to").and_then(Value::as_str),
                Some(base_var),
                "`{job}` in {kind}"
            );
            let paths = changes
                .get("paths")
                .and_then(Value::as_sequence)
                .unwrap_or_else(|| panic!("`{job}` runs every {kind} change"))
                .iter()
                .filter_map(Value::as_str)
                .collect::<BTreeSet<_>>();
            assert_eq!(paths, globs, "`{job}` in {kind}");
        }
        checked += 1;
    }
    assert!(checked >= 2, "no path-gated review job was checked");
}

// The one deep lane a review may ask for by hand. Offered there, it must never
// hold the pipeline: in `rules:`, `manual` blocks unless the rule allows the job
// to fail, and the bridge reads a quarantine child still waiting on a job as a
// failure. The nightly channel keeps running it unasked, and a failure there
// still fails the night.
#[test]
fn the_apple_sanitizer_is_offered_to_review_pipelines_without_blocking_them() {
    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        config.rules_owner("deep:rtsan").as_deref(),
        Some("deep:rtsan")
    );
    assert_eq!(config.effective_value("deep:rtsan", "allow_failure"), None);
    let nightly = config
        .decision_for_kind("deep:rtsan", "nightly")
        .expect("the nightly channel runs the sanitizer");
    assert_automatic_when(nightly.when.as_deref(), "deep:rtsan");
    assert_eq!(nightly.allow_failure, None);

    for kind in ["branch", MERGE_REQUEST_KIND, "quarantine"] {
        let review = config
            .decision_for_kind("deep:rtsan", kind)
            .unwrap_or_else(|| panic!("a {kind} pipeline is offered the sanitizer"));
        assert_eq!(
            review.when.as_deref(),
            Some("manual"),
            "a {kind} pipeline runs it only when asked"
        );
        assert_eq!(
            review.allow_failure,
            Some(true),
            "and a {kind} pipeline neither waits on it nor fails with it"
        );
    }
}

#[test]
fn the_live_network_lane_is_manual_on_main_only_and_never_blocks_it() {
    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        config.rules_owner("live:network").as_deref(),
        Some("live:network")
    );
    assert_eq!(
        config.effective_value("live:network", "allow_failure"),
        None
    );
    assert_eq!(
        config.effective_value("live:network", "interruptible"),
        Some(Value::Bool(false))
    );

    let main = config
        .decision_for_kind("live:network", "main")
        .expect("a default-branch pipeline offers the live network lane");
    assert_eq!(main.when.as_deref(), Some("manual"));
    assert_eq!(main.allow_failure, Some(true));

    for kind in [
        "bench",
        "branch",
        "platforms",
        MERGE_REQUEST_KIND,
        "quarantine",
        "nightly",
        "weekly",
        "release",
    ] {
        assert!(
            config.decision_for_kind("live:network", kind).is_none(),
            "a {kind} pipeline must not offer live:network"
        );
    }
}

// Membership is declared once, in the catalog. A GitLab job that admits a kind
// its lane does not name is the two drifting apart, and the drift shows up as a
// lane running on a pipeline nobody chose.
//
// A lane the catalog does not declare is one `xtask ci run` matches ahead of the
// config - the release and Apple-suite lanes that carry their own arguments, and
// the verdict. Those have no `kinds` to compare against; a name that is neither
// declared nor matched fails the job the moment it runs.
#[test]
fn every_gitlab_lane_job_runs_the_kinds_its_lane_declares() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);

    let mut checked = 0;
    for (job, lane_name) in config.lane_jobs() {
        let Some(lane) = lanes.get(&lane_name) else {
            continue;
        };
        let admitted = config.admitted_kinds(&job);
        let declared = declared_kinds(lane);
        assert_eq!(
            admitted, declared,
            "job `{job}` admits {admitted:?} but lane `{lane_name}` declares {declared:?}"
        );
        checked += 1;
    }

    assert!(checked > 0, "no GitLab job runs a declared lane");
}

#[test]
fn semver_audit_blocks_release_builds_but_not_other_pipeline_kinds() {
    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        config.admitted_kinds("deps:semver"),
        BTreeSet::from(["release".to_owned(), "weekly".to_owned()])
    );

    for job in ["release:xcframework", "release:android", "release:app"] {
        let needs = config
            .effective_value(job, "needs")
            .expect("release build declares its prerequisites");
        assert!(
            needs
                .as_sequence()
                .is_some_and(|needs| needs.iter().any(|need| {
                    need["job"].as_str() == Some("deps:semver")
                        && need["optional"].as_bool() == Some(true)
                })),
            "{job} must wait for semver when a release schedules it"
        );
    }
}

#[test]
fn the_application_archive_reaches_the_release_publisher() {
    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        config.effective_value("release:app", "tags"),
        Some(serde_yaml_ng::from_str::<Value>("[kithara-release]").unwrap()),
        "signing belongs to the protected release runner"
    );
    let paths = config.definition("release:app")["artifacts"]["paths"]
        .as_sequence()
        .expect("application artifacts");
    for name in [
        "Kithara-macos-universal.zip",
        "Kithara-macos-universal.zip.sha256",
    ] {
        assert!(
            paths.iter().any(|path| path.as_str() == Some(name)),
            "{name}"
        );
    }
    let needs = config
        .effective_value("release:publish", "needs")
        .expect("publish prerequisites");
    assert!(
        needs
            .as_sequence()
            .unwrap()
            .iter()
            .any(|need| need["job"].as_str() == Some("release:app")
                && need["artifacts"].as_bool() == Some(true))
    );
}

// The other direction. A lane that names the pipelines it belongs to and that no
// job runs is a lane declared into a schedule it never reaches - the failure the
// broadcast lane sat in for months, invisible because nothing compared the two.
// Lanes with no GitLab kinds are GitHub's, and `kinds_github` speaks for them.
#[test]
fn every_lane_that_names_a_gitlab_pipeline_has_a_job_that_runs_it() {
    let root = workspace_root();
    let scheduled: BTreeSet<String> = GitlabConfig::load(&root)
        .lane_jobs()
        .into_iter()
        .map(|(_, lane)| lane)
        .collect();

    for (name, lane) in lane_catalog(&root) {
        if declared_kinds(&lane).is_empty() {
            continue;
        }
        assert!(
            scheduled.contains(&name),
            "lane `{name}` names GitLab pipelines but no job runs it"
        );
    }
}

/// GitLab-only carries every lane with automatic kinds, including its manual
/// review offers. Explicit-only qualification belongs to its provider binding.
#[test]
fn the_gitlab_only_profile_carries_lanes_with_automatic_kinds() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let jobs = config.lane_jobs();
    for (name, lane) in lane_catalog(&root) {
        let wanted: BTreeSet<String> = ["kinds_gitlab", "kinds_github"]
            .into_iter()
            .filter_map(|field| lane.get(field).and_then(toml::Value::as_array))
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect();
        let manual_only = lane
            .get("semantics")
            .and_then(|semantics| semantics.get("automatic_kinds"))
            .and_then(toml::Value::as_array)
            .is_some_and(Vec::is_empty);
        if wanted.is_empty() || manual_only {
            continue;
        }
        let admitted: BTreeSet<String> = jobs
            .iter()
            .filter(|(_, job_lane)| *job_lane == name)
            .flat_map(|(job, _)| config.admitted_kinds_alone(job))
            .collect();
        let missing: Vec<&String> = wanted.difference(&admitted).collect();
        assert!(
            missing.is_empty(),
            "lane `{name}` has no GitLab job for {missing:?} under the gitlab-only profile"
        );
    }
}

/// `GIT_CONFIG_COUNT` is the git binary's protocol and libgit2 does not read
/// it, so pinning the HTTP version alone leaves Cargo's own fetch on the
/// stalling one: `deps:deny` spent twenty-five minutes listing the `boringssl`
/// submodule's refs before its job timed out. The two halves are one
/// workaround and neither carries the other.
#[test]
fn cargo_fetches_through_the_git_binary_that_reads_the_pinned_http_version() {
    let pipeline = yaml(workspace_root().join(".gitlab/ci/pipeline.yml"));
    let variables = mapping(
        mapping(&pipeline, "the child pipeline")
            .get("variables")
            .expect("child pipeline has variables"),
        "the child pipeline variables",
    );

    assert_eq!(
        variables.get("GIT_CONFIG_KEY_0").and_then(Value::as_str),
        Some("http.version"),
        "the pinned HTTP version is what Cargo has to be routed to"
    );
    assert_eq!(
        variables
            .get("CARGO_NET_GIT_FETCH_WITH_CLI")
            .and_then(Value::as_str),
        Some("true"),
        "the pinned HTTP version reaches Cargo only through the git binary"
    );
}

#[test]
fn dispatch_does_not_reserve_the_host_while_children_run() {
    let document = yaml(workspace_root().join(".gitlab-ci.yml"));
    for (name, definition) in mapping(&document, "dispatch pipeline") {
        let Some(job) = definition.as_mapping() else {
            continue;
        };
        assert!(
            !job.contains_key("resource_group"),
            "{name:?} must leave resource ownership to child jobs"
        );
    }
    let config = GitlabConfig::load(&workspace_root());
    for job in [
        "apple:test",
        "apple:test-flash-off",
        "apple:ios-test",
        "apple:safari",
    ] {
        assert_eq!(
            config
                .effective_value(job, "resource_group")
                .as_ref()
                .and_then(Value::as_str),
            Some("kithara-mac-measured"),
            "{job} must not overlap another Apple suite measured on the Mac"
        );
    }
    for job in ["apple:xcframework", "apple:lint", "apple:msrv"] {
        assert!(
            config.effective_value(job, "resource_group").is_none(),
            "{job} must keep building beside the measured suites"
        );
    }
}

const MAC_HOST_GROUP: &str = "kithara-mac-measured";
const MAC_LANE_GROUP: &str = "kithara-suite-$CI_JOB_NAME_SLUG";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MacLease {
    /// Audio, the simulator, or Safari. GitLab holds this for the whole job.
    Host,
    /// One group per job name. Network units compile here, off the host lease.
    OwnLane,
    /// Builds and lint. They already overlap a measured suite.
    Open,
}

/// Network units and the iOS build compile off the host lease; audio and Safari stay on it.
///
/// `apple:net-units` takes `.measured`. `apple:ios-test-build` compiles the
/// simulator suite and does not take `.measured-on-mac`. `apple:ios-test`
/// takes that group only to run the built suite. `apple:test`,
/// `apple:test-flash-off`, and `apple:safari` still compile inside it.
#[test]
fn network_units_compile_outside_the_mac_host_lease() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let catalog = lane_catalog(&root);
    let scheduled = config.lane_jobs();
    assert_eq!(
        resource_group(&config, ".measured").as_deref(),
        Some(MAC_LANE_GROUP)
    );
    assert_eq!(
        resource_group(&config, ".measured-on-mac").as_deref(),
        Some(MAC_HOST_GROUP)
    );

    let apple_jobs: BTreeSet<&str> = config
        .mapping_names()
        .filter(|name| name.starts_with("apple:"))
        .collect();
    let mut host = BTreeSet::new();
    let mut own = BTreeSet::new();
    let mut open = BTreeSet::new();
    for job in &apple_jobs {
        match mac_lease(&config, job, lane_of(&scheduled, job), &catalog) {
            MacLease::Host => {
                host.insert(*job);
            }
            MacLease::OwnLane => {
                own.insert(*job);
            }
            MacLease::Open => {
                open.insert(*job);
            }
        }
    }
    assert_eq!(
        host,
        BTreeSet::from([
            "apple:ios-test",
            "apple:safari",
            "apple:test",
            "apple:test-flash-off",
        ])
    );
    assert_eq!(own, BTreeSet::from(["apple:net-units"]));
    assert_eq!(
        open,
        BTreeSet::from([
            "apple:ios",
            "apple:ios-test-build",
            "apple:lint",
            "apple:msrv",
            "apple:pr-tests",
            "apple:swift-test",
            "apple:xcframework",
        ])
    );
    let mut classified = host.clone();
    classified.extend(own.iter().copied());
    classified.extend(open.iter().copied());
    assert_eq!(
        classified, apple_jobs,
        "every Apple job has one lease class"
    );

    for job in &apple_jobs {
        let class = mac_lease(&config, job, lane_of(&scheduled, job), &catalog);
        let group = resource_group(&config, job);
        match class {
            MacLease::Host => assert_eq!(group.as_deref(), Some(MAC_HOST_GROUP), "{job}"),
            MacLease::OwnLane => assert_eq!(group.as_deref(), Some(MAC_LANE_GROUP), "{job}"),
            MacLease::Open => assert!(group.is_none(), "{job} holds {group:?}"),
        }
        let parents = config.extends(job);
        assert!(
            !(parents.contains(&".measured") && parents.contains(&".measured-on-mac")),
            "{job} names both lease templates"
        );
    }
    let holders: BTreeSet<&str> = config
        .mapping_names()
        .filter(|job| {
            !job.starts_with('.') && resource_group(&config, job).as_deref() == Some(MAC_HOST_GROUP)
        })
        .collect();
    assert_eq!(holders, host, "only the runtime suites take the host lease");
    assert_host_lease_parents(&config, &host);
    assert_net_units_keep_their_lane(&config, &catalog);
    assert_audio_suites_compile_under_the_lease(&config, &catalog, &scheduled);
    assert_simulator_suite_compiles_under_the_lease(&config, &catalog, &scheduled);
}

fn assert_host_lease_parents(config: &GitlabConfig, host: &BTreeSet<&str>) {
    for job in host {
        let parents = config.extends(job);
        assert!(parents.contains(&".measured-on-mac"), "{job}");
        assert!(!parents.contains(&".measured"), "{job}");
    }
    assert_eq!(
        job_tags(config, "apple:ios-test"),
        ["kithara-apple-device".to_owned()]
    );
    for job in ["apple:test", "apple:test-flash-off", "apple:safari"] {
        assert_eq!(job_tags(config, job), ["kithara-macos".to_owned()], "{job}");
    }
}

fn assert_net_units_keep_their_lane(config: &GitlabConfig, catalog: &toml::Table) {
    assert_eq!(
        config.extends("apple:net-units").as_slice(),
        [
            ".apple-job",
            ".judged",
            ".measured",
            ".rules-verify-and-branch",
        ]
        .as_slice()
    );
    assert_eq!(
        job_tags(config, "apple:net-units"),
        ["kithara-macos".to_owned()]
    );
    assert_eq!(
        config
            .effective_value("apple:net-units", "stage")
            .and_then(|stage| stage.as_str().map(str::to_owned)),
        Some("apple".to_owned())
    );
    assert_eq!(
        config.effective_value("apple:net-units", "allow_failure"),
        Some(Value::Bool(true))
    );
    assert_eq!(
        config.rules_owner("apple:net-units").as_deref(),
        Some(".rules-verify-and-branch")
    );
    assert_eq!(
        config.definition("apple:net-units")["artifacts"]["reports"]["junit"].as_str(),
        Some(".ci-artifacts/junit/apple-net-units.xml")
    );
    assert_eq!(
        script_lines(config, "apple:net-units"),
        ["just ci run apple-net-units"]
    );
    assert_eq!(
        joined_args(&argument_sets(&catalog["apple-net-units"])),
        [concat!(
            "test run --net-backend=apple --narrow=package(=kithara-net) ",
            "--selection-output=.ci-artifacts/junit/apple-net-units.selection.json ",
            "--flash=on --no-block=on --profile ci"
        )]
    );
    assert_eq!(
        catalog["apple-net-units"]["steps"][0]["env"]["KITHARA_HANG_DUMP_DIR"].as_str(),
        Some("{root}/.ci-artifacts/hang")
    );
    assert!(
        suite_producers(config, "apple:net-units").is_empty(),
        "network units have no bundle to execute; the job compiles them"
    );
}

fn assert_audio_suites_compile_under_the_lease(
    config: &GitlabConfig,
    catalog: &toml::Table,
    scheduled: &[(String, String)],
) {
    for (job, flash) in [
        ("apple:test", "--flash=on"),
        ("apple:test-flash-off", "--flash=off"),
    ] {
        let lane = lane_of(scheduled, job).unwrap_or_else(|| panic!("`{job}` runs no lane"));
        let sets = argument_sets(&catalog[lane]);
        assert!(executes_suite(&sets), "{job} runs the suite");
        assert!(
            sets.iter()
                .all(|args| !args.iter().any(|arg| arg == "--no-run")),
            "{job} is not a build-only producer"
        );
        let audio: Vec<_> = sets
            .iter()
            .filter(|args| args.iter().any(|arg| arg == "--platform=apple"))
            .collect();
        assert!(
            !audio.is_empty(),
            "{job} must keep the Apple audio platform"
        );
        assert!(
            audio.iter().all(|args| args.iter().any(|arg| arg == flash)),
            "{job} must keep its clock profile"
        );
        assert!(
            audio.iter().all(|args| args
                .windows(2)
                .any(|pair| pair[0] == "--profile" && pair[1] == "ci")),
            "{job} must keep the ci profile"
        );
        assert!(
            suite_producers(config, job).is_empty(),
            "{job} compiles inside the host lease"
        );
        assert_eq!(
            script_lines(config, job),
            vec![format!("just ci run {lane}")]
        );
        assert_eq!(
            scheduled.iter().filter(|(_, name)| name == lane).count(),
            1,
            "{lane} has one job, so compile and execute share the lease"
        );
    }
}

fn assert_simulator_suite_compiles_under_the_lease(
    config: &GitlabConfig,
    catalog: &toml::Table,
    scheduled: &[(String, String)],
) {
    assert_eq!(
        script_lines(config, "apple:ios-test"),
        ["just ci run apple-ios-test"]
    );
    assert_eq!(
        needed(config, "apple:ios-test"),
        [
            ("apple:ios-test-build".to_owned(), true),
            ("apple:xcframework".to_owned(), true),
        ]
    );
    assert!(resource_group(config, "apple:ios-test-build").is_none());
    assert_eq!(
        config
            .variables("apple:ios-test-build")
            .get("GIT_CLONE_PATH")
            .and_then(Value::as_str),
        Some("$CI_BUILDS_DIR/$CI_PROJECT_PATH/$CI_PIPELINE_ID/apple-ios-test/$CI_JOB_ID")
    );
    assert!(
        config
            .variables("apple:ios-test")
            .get("GIT_CLONE_PATH")
            .is_none(),
        "the consumer takes GIT_CLONE_PATH from the producer dotenv"
    );
    assert_eq!(
        script_lines(config, "apple:xcframework"),
        ["just ci run apple-xcframework"]
    );
    let framework = argument_sets(&catalog["apple-xcframework"]);
    assert!(
        !executes_suite(&framework),
        "the framework producer is not the simulator suite"
    );
    assert_eq!(
        joined_args(&framework),
        ["platform apple xcframework --profile debug"]
    );
    assert!(resource_group(config, "apple:xcframework").is_none());
    assert_eq!(
        scheduled
            .iter()
            .filter(|(_, lane)| lane == "apple-ios-test")
            .count(),
        2,
        "the simulator suite has a producer and a consumer"
    );
}

fn resource_group(config: &GitlabConfig, job: &str) -> Option<String> {
    config.effective_value(job, "resource_group").map(|value| {
        value
            .as_str()
            .unwrap_or_else(|| panic!("`{job}` resource_group is not a string"))
            .to_owned()
    })
}

fn lane_of<'a>(jobs: &'a [(String, String)], job: &str) -> Option<&'a str> {
    let mut matches = jobs
        .iter()
        .filter(|(name, _)| name == job)
        .map(|(_, lane)| lane.as_str());
    let lane = matches.next()?;
    assert!(matches.next().is_none(), "`{job}` runs more than one lane");
    Some(lane)
}

fn mac_lease(
    config: &GitlabConfig,
    job: &str,
    lane: Option<&str>,
    catalog: &toml::Table,
) -> MacLease {
    if let Some(declared) = lane.and_then(|name| catalog.get(name)) {
        if capabilities(declared).contains("browser-safari") {
            return MacLease::Host;
        }
        let sets = argument_sets(declared);
        let audio = sets
            .iter()
            .any(|args| args.iter().any(|arg| arg == "--platform=apple"));
        let network = sets
            .iter()
            .any(|args| args.iter().any(|arg| arg == "--net-backend=apple"));
        if audio {
            return MacLease::Host;
        }
        if network {
            return MacLease::OwnLane;
        }
    } else if lane == Some("apple-ios-test")
        && config.extends(job).contains(&".apple-device-job")
        && script_lines(config, job) == ["just ci run apple-ios-test"]
    {
        return if config.extends(job).contains(&".measured-on-mac") {
            MacLease::Host
        } else {
            MacLease::Open
        };
    }
    MacLease::Open
}

fn capabilities(lane: &toml::Value) -> BTreeSet<String> {
    lane.get("semantics")
        .and_then(|semantics| semantics.get("capabilities"))
        .and_then(toml::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn argument_sets(lane: &toml::Value) -> Vec<Vec<String>> {
    let steps = lane
        .get("steps")
        .and_then(toml::Value::as_array)
        .unwrap_or_else(|| panic!("a lane declares no steps"));
    let mut sets = Vec::new();
    for step in steps {
        if let Some(args) = step.get("args").and_then(toml::Value::as_array) {
            sets.push(arg_strings(args));
        }
        if let Some(by_kind) = step.get("args_by_kind").and_then(toml::Value::as_table) {
            for args in by_kind.values() {
                let args = args
                    .as_array()
                    .unwrap_or_else(|| panic!("args_by_kind is not a list"));
                sets.push(arg_strings(args));
            }
        }
    }
    sets
}

fn arg_strings(args: &[toml::Value]) -> Vec<String> {
    args.iter()
        .map(|arg| {
            arg.as_str()
                .unwrap_or_else(|| panic!("a lane argument is not a string"))
                .to_owned()
        })
        .collect()
}

fn joined_args(sets: &[Vec<String>]) -> Vec<String> {
    sets.iter().map(|args| args.join(" ")).collect()
}

fn executes_suite(sets: &[Vec<String>]) -> bool {
    sets.iter()
        .any(|args| args.len() >= 2 && args[0] == "test" && args[1] == "run")
}

fn script_lines(config: &GitlabConfig, job: &str) -> Vec<String> {
    config
        .definition(job)
        .get("script")
        .and_then(Value::as_sequence)
        .unwrap_or_else(|| panic!("`{job}` has no script"))
        .iter()
        .map(|line| {
            line.as_str()
                .unwrap_or_else(|| panic!("`{job}` has a non-string script line"))
                .to_owned()
        })
        .collect()
}

fn needed(config: &GitlabConfig, job: &str) -> Vec<(String, bool)> {
    let Some(needs) = config
        .definition(job)
        .get("needs")
        .and_then(Value::as_sequence)
    else {
        return Vec::new();
    };
    needs
        .iter()
        .map(|need| {
            let name = need
                .get("job")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("`{job}` has a need with no job"))
                .to_owned();
            let artifacts = need
                .get("artifacts")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            (name, artifacts)
        })
        .collect()
}

fn suite_producers(config: &GitlabConfig, job: &str) -> Vec<(String, bool)> {
    needed(config, job)
        .into_iter()
        .filter(|(name, _)| name != "apple:pr-tests")
        .collect()
}

/// A run names platforms, or a release version, in the variables it is started
/// with, and only the trigger hands those to the child. A dispatcher that
/// spells one as a job variable naming itself hands down the literal `$NAME`
/// on every run that does not set it, and a rule reads that as a value: a
/// release run naming no platform started the platform matrix beside the
/// release.
/// The bridge starts a draft pull request's run with
/// `KITHARA_QUARANTINE_DRAFT`. It is a branch in what it runs and a quarantine
/// in what it may trust, and the quarantine dispatcher leaves it alone.
#[test]
fn a_draft_pull_request_runs_as_a_branch_under_quarantine_trust() {
    let dispatch = yaml(workspace_root().join(".gitlab-ci.yml"));
    let dispatch = mapping(&dispatch, "the dispatch pipeline");
    let rules = |job: &str| {
        mapping(
            dispatch.get(job).expect("the dispatcher exists"),
            "a dispatcher",
        )
        .get("rules")
        .and_then(Value::as_sequence)
        .expect("dispatcher rules are a sequence")
        .clone()
    };

    let branch = rules("dispatch:branch");
    let draft = mapping(&branch[0], "the draft rule");
    assert_eq!(
        draft.get("if").and_then(Value::as_str),
        Some(
            "$CI_PIPELINE_SOURCE == \"api\" && $KITHARA_QUARANTINE_SHA && \
             $KITHARA_QUARANTINE_DRAFT == \"1\""
        )
    );
    assert_eq!(
        draft["variables"]["KITHARA_CACHE_TRUST"].as_str(),
        Some("quarantine")
    );

    let quarantine = rules("dispatch:quarantine");
    assert_exact_rule(
        mapping(&quarantine[0], "the draft refusal"),
        "$KITHARA_QUARANTINE_DRAFT == \"1\"",
        Some("never"),
    );
}

/// A draft's test block fails the pipeline before the suite that would run
/// it: the check runs only when a draft carries a block, and the suite waits
/// for it.
#[test]
fn a_draft_test_block_is_checked_before_the_suite_runs() {
    let apple = yaml(workspace_root().join(".gitlab/ci/apple.yml"));
    let check = &apple["apple:pr-tests"];
    assert_eq!(
        check["rules"][0]["if"].as_str(),
        Some("$KITHARA_PIPELINE_KIND == \"branch\" && $KITHARA_PR_TESTS")
    );
    assert_eq!(check["script"][0].as_str(), Some("just ci pr-tests"));
    for suite in ["apple:test", "apple:net-units"] {
        let needs = apple[suite]["needs"]
            .as_sequence()
            .expect("the suite names what it waits for");
        assert!(
            needs
                .iter()
                .any(|need| need["job"].as_str() == Some("apple:pr-tests")
                    && need["optional"].as_bool() == Some(true)),
            "{suite} does not wait for the block check: {needs:?}"
        );
    }
}

#[test]
fn a_run_variable_reaches_the_child_only_through_the_trigger() {
    let document = yaml(workspace_root().join(".gitlab-ci.yml"));
    for (name, definition) in mapping(&document, "the dispatch pipeline") {
        let name = name.as_str().expect("a dispatch name is a string");
        let variables = if name == "variables" {
            Some(definition)
        } else {
            definition.get("variables")
        };
        for (key, value) in variables.and_then(Value::as_mapping).into_iter().flatten() {
            let key = key.as_str().expect("a variable name is a string");
            let value = value
                .as_str()
                .or_else(|| value.get("value").and_then(Value::as_str))
                .unwrap_or_default();
            assert!(
                !value.contains(&format!("${key}")) && !value.contains(&format!("${{{key}}}")),
                "`{name}` hands `{key}` down as a reference to itself"
            );
        }
    }

    let config = GitlabConfig {
        documents: vec![document.clone()],
    };
    for (name, definition) in mapping(&document, "the dispatch pipeline") {
        let name = name.as_str().expect("a dispatch name is a string");
        if name.starts_with('.') || !definition.is_mapping() {
            continue;
        }
        let Some(trigger) = config.effective_value(name, "trigger") else {
            continue;
        };
        assert_eq!(
            trigger["forward"]["pipeline_variables"].as_bool(),
            Some(true),
            "`{name}` does not hand the run's variables to its child"
        );
    }
}

#[test]
fn superseded_review_checks_are_cancelable_in_the_child_pipeline() {
    let root = workspace_root();
    let document = yaml(root.join(".gitlab/ci/pipeline.yml"));
    assert_eq!(
        document["workflow"]["auto_cancel"]["on_new_commit"].as_str(),
        Some("none")
    );
    let rules = document["workflow"]["rules"]
        .as_sequence()
        .expect("workflow rules");
    assert_eq!(
        rules[0]["if"].as_str(),
        Some("$KITHARA_PIPELINE_KIND == \"branch\" || $KITHARA_PIPELINE_KIND == \"merge-request\"")
    );
    assert_eq!(
        rules[0]["auto_cancel"]["on_new_commit"].as_str(),
        Some("interruptible")
    );
    assert_eq!(rules[1]["when"].as_str(), Some("always"));
    let config = GitlabConfig::load(&root);
    // A rule inherits the block's `interruptible` unless it overrides it, and
    // the kinds a review ref runs under are spread over the blocks that
    // declare them: a branch on `.rules-verify-and-branch`, a merge request on
    // the `.verify-kinds` rules that `.rules-verify` references.
    for (holder, owner, kind) in [
        (
            ".rules-verify-and-branch",
            ".rules-verify-and-branch",
            "branch",
        ),
        (".verify-kinds", ".rules-verify", "merge-request"),
        (
            ".rules-review-or-nightly",
            ".rules-review-or-nightly",
            "branch",
        ),
        (
            ".rules-review-or-nightly",
            ".rules-review-or-nightly",
            "merge-request",
        ),
    ] {
        let block = config.definition(owner);
        let rules = config.definition(holder)["rules"]
            .as_sequence()
            .expect("job rules");
        let condition = format!("$KITHARA_PIPELINE_KIND == \"{kind}\"");
        let rule = rules
            .iter()
            .find(|rule| rule.get("if").and_then(Value::as_str) == Some(condition.as_str()))
            .expect("review rule");
        assert_eq!(
            rule["interruptible"]
                .as_bool()
                .or_else(|| block["interruptible"].as_bool()),
            Some(true),
            "{owner}: {kind}"
        );
    }
    // The lanes a review ref never cancels keep saying so on the block itself.
    for owner in [
        ".rules-integration",
        ".rules-nightly",
        ".rules-review-or-nightly",
    ] {
        assert_eq!(
            config.definition(owner)["interruptible"].as_bool(),
            Some(false),
            "non-review jobs retain their policy"
        );
    }
    // `.rules-verify-and-branch` spells the same policy the other way round:
    // the set is cancelable, and the kinds that guard a landed commit opt out
    // rule by rule inside the `.verify-kinds` that `.rules-verify` references.
    assert_eq!(
        config.definition(".rules-verify-and-branch")["interruptible"].as_bool(),
        Some(true)
    );
    let verify = config.definition(".verify-kinds")["rules"]
        .as_sequence()
        .expect("job rules");
    for kind in ["main", "nightly", "release"] {
        let condition = format!("$KITHARA_PIPELINE_KIND == \"{kind}\"");
        let rule = verify
            .iter()
            .find(|rule| rule.get("if").and_then(Value::as_str) == Some(condition.as_str()))
            .expect("verify rule");
        assert_eq!(rule["interruptible"].as_bool(), Some(false), "{kind}");
    }
    assert_eq!(
        config.definition(".rules-release")["interruptible"].as_bool(),
        Some(false)
    );
}

/// The same contract on the Mac mini, followed from the door to the job: a run
/// started on the default branch with `KITHARA_PROVISION=1` passes the
/// workflow, one dispatcher turns it into a kind, and that kind carries the
/// roll-out and nothing else. The rules once named `main`, `nightly` and
/// `release`, but the workflow admitted no run that could ask, and a variable
/// the run was started with did not reach the child, so the job could not be
/// started at all.
#[test]
fn a_provisioning_run_on_the_default_branch_reaches_the_mac_roll_out_alone() {
    const DOOR: &str = "($CI_PIPELINE_SOURCE == \"web\" || $CI_PIPELINE_SOURCE == \"api\") && $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH && $KITHARA_PROVISION == \"1\"";

    let dispatch = yaml(workspace_root().join(".gitlab-ci.yml"));
    let dispatch = mapping(&dispatch, "the dispatch pipeline");
    let admits_door = |rules: &Value| {
        rules.as_sequence().is_some_and(|rules| {
            rules.iter().any(|rule| {
                rule.get("if").and_then(Value::as_str) == Some(DOOR) && rule.get("when").is_none()
            })
        })
    };
    assert!(
        admits_door(&dispatch["workflow"]["rules"]),
        "the workflow admits the provisioning run"
    );

    let dispatchers: Vec<&Mapping> = dispatch
        .iter()
        .filter(|(name, _)| name.as_str() != Some("workflow"))
        .filter_map(|(_, job)| job.as_mapping())
        .filter(|job| job.get("rules").is_some_and(admits_door))
        .collect();
    assert_eq!(
        dispatchers.len(),
        1,
        "one dispatcher owns the provisioning run"
    );
    let kind = dispatchers[0]["variables"]["KITHARA_PIPELINE_KIND"]
        .as_str()
        .expect("the provisioning dispatcher names its kind");

    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        config.admitted_kinds("host:provision"),
        BTreeSet::from([kind.to_owned()]),
        "the roll-out runs on the provisioning kind alone"
    );
    let mut beside: Vec<&str> = config
        .job_names()
        .filter(|job| {
            !job.starts_with('.')
                && !matches!(
                    *job,
                    "stages" | "variables" | "workflow" | "default" | "include"
                )
                && *job != "host:provision"
        })
        .filter(|job| {
            // A job with no rules runs in every pipeline.
            config
                .rules_owner(job)
                .is_none_or(|owner| config.admits_kind(&owner, kind).unwrap_or(false))
        })
        .collect();
    beside.sort_unstable();
    assert!(
        beside.is_empty(),
        "a provisioning run carries the roll-out alone, found {beside:?}"
    );

    // Provisioning must not race a second child using the services it replaces.
    let platforms = dispatch["dispatch:platforms"]["rules"]
        .as_sequence()
        .expect("platform dispatch rules");
    let refusal = platforms
        .iter()
        .position(|rule| {
            rule.get("if").and_then(Value::as_str) == Some("$KITHARA_PROVISION == \"1\"")
        })
        .expect("the platform dispatcher refuses a provisioning run");
    assert_eq!(platforms[refusal]["when"].as_str(), Some("never"));
    assert!(
        platforms[..refusal]
            .iter()
            .all(|rule| rule.get("when").and_then(Value::as_str) == Some("never")),
        "no admitting rule answers before the refusal"
    );
}

/// Linux work runs on the native pool, never on a guest of the Mac host. A
/// job runs a lane the way GitHub does exactly when it is on the pool, since
/// only the pool's workers carry their cache roots in their own environment,
/// and the pool switch comes first in its rules so it removes every one.
#[test]
fn linux_lanes_run_on_the_native_pool_behind_its_switch() {
    let config = GitlabConfig::load(&workspace_root());
    assert!(
        !config.job_names().any(|job| job == ".linux-job"),
        "the retired guest's template is back"
    );
    let switch = config.definition(".linux-pool")["rules"]
        .as_sequence()
        .expect("the pool switch is a rule list");
    assert_eq!(switch.len(), 1, "the pool switch only refuses");
    assert_exact_rule(
        switch[0].as_mapping().expect("the pool switch is a rule"),
        "$KITHARA_LINUX_POOL == \"off\" || $KITHARA_CI_PROFILE == \"github-only\"",
        Some("never"),
    );

    let pool = Value::Sequence(vec![Value::String(POOL_TAG.to_owned())]);
    let gpu_pool = Value::Sequence(vec![Value::String("kithara-cloud-gpu".to_owned())]);
    let mut checked = 0;
    for (job, _) in config.lane_jobs() {
        let tags = config.effective_value(&job, "tags");
        let pooled = tags.as_ref() == Some(&pool) || tags.as_ref() == Some(&gpu_pool);
        let native = config.definition(&job)["script"]
            .as_sequence()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|line| line.trim().starts_with(POOL_LANE));
        assert_eq!(
            pooled, native,
            "`{job}` must run a lane through `{POOL_LANE}` exactly when it is on the pool"
        );
        if !pooled {
            continue;
        }
        assert_eq!(
            config.effective_value(&job, "image"),
            Some(Value::String("kithara-ci:linux-latest".to_owned())),
            "`{job}` runs outside the CI image"
        );
        assert_eq!(
            config
                .variables(&job)
                .get("GIT_CLONE_PATH")
                .and_then(Value::as_str),
            Some("$CI_BUILDS_DIR/$CI_PROJECT_PATH"),
            "`{job}` checks out under its worker's token, so a cached artifact names a path \
             another worker does not have"
        );
        let owner = config
            .rules_owner(&job)
            .unwrap_or_else(|| panic!("`{job}` has no effective rules"));
        let first = config.definition(&owner)["rules"]
            .as_sequence()
            .and_then(|rules| rules.first())
            .unwrap_or_else(|| panic!("`{owner}` has no rules"));
        let Value::Tagged(reference) = first else {
            panic!("`{job}` does not start with the pool switch");
        };
        assert_eq!(
            reference.value,
            serde_yaml_ng::from_str::<Value>("[.linux-pool, rules]").unwrap(),
            "`{job}` does not start with the pool switch"
        );
        checked += 1;
    }
    assert!(checked > 0, "no GitLab job runs on the Linux pool");
}

#[test]
fn native_dependency_audits_retain_the_linux_fleet_and_host_cache() {
    let lanes = lane_catalog(&workspace_root());
    for name in [
        "deps-deny",
        "deps-advisories",
        "deps-unused",
        "deps-shear",
        "deps-features-full",
        "deps-semver",
    ] {
        assert_eq!(lanes[name]["cache_group"].as_str(), Some("host"));
        let os: Vec<&str> = lanes[name]["os"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(os, ["macos", "linux"]);
    }
    assert_eq!(
        lanes["linux-coverage"]["kinds_github"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(toml::Value::as_str)
            .collect::<Vec<_>>(),
        ["nightly", "weekly"],
        "the coverage producer is the GitHub evidence source for both cadences"
    );
}

#[test]
fn host_independent_apple_jobs_wait_for_full_kinds() {
    let config = GitlabConfig::load(&workspace_root());
    assert_eq!(
        config.admitted_kinds("deps:publish"),
        BTreeSet::from([MERGE_REQUEST_KIND.to_owned(), "weekly".to_owned()])
    );
    assert!(
        !config.job_names().any(|job| job == "apple:test-utils"),
        "portable test-utils checks run on Linux rather than duplicating on macOS"
    );
}

#[test]
fn non_sdk_deep_jobs_run_on_the_linux_pool_while_apple_deep_routes_stay_on_mac() {
    let config = GitlabConfig::load(&workspace_root());
    for job in ["deep:perf", "deep:bench"] {
        assert_eq!(
            job_tags(&config, job),
            vec![POOL_TAG.to_owned()],
            "`{job}` must run on the Linux pool rather than occupying Mac slots"
        );
        let paths: Vec<String> = config
            .effective_value(job, "artifacts")
            .and_then(|artifacts| artifacts.get("paths").cloned())
            .and_then(|paths| {
                paths.as_sequence().map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
            })
            .unwrap_or_default();
        assert!(
            paths.iter().any(|path| path == "bench-results.txt")
                && paths.iter().any(|path| path == "bench-results/"),
            "`{job}` must publish the actual bench-results artifacts, found {paths:?}"
        );
    }
    for job in ["deep:rtsan", "deep:bench-macos"] {
        assert!(
            job_tags(&config, job)
                .iter()
                .any(|tag| MAC_BUILD_TAGS.contains(&tag.as_str())),
            "`{job}` must stay on macOS for Apple SDK/Accelerate/AudioConverter coverage"
        );
    }
    for job in ["deep:bench", "deep:bench-macos"] {
        let script = config.definition(job)["script"]
            .as_sequence()
            .expect("script sequence");
        assert!(
            script.iter().filter_map(Value::as_str).any(|line| {
                line == r#"if [ -n "${BENCH_TARGET:-}" ] && [ -z "${BENCH_PREFLIGHT:-}" ]; then export RUN_BENCHMARKS="${RUN_BENCHMARKS:-1}"; fi"#
            }),
            "`{job}` must match GitHub lane.yml: compile-only when BENCH_TARGET is empty (scheduled nightly), execute when BENCH_TARGET is set without BENCH_PREFLIGHT"
        );
    }
    assert!(
        !config
            .admitted_kinds("deep:bench-macos")
            .contains("nightly"),
        "macOS benchmark route is explicit/manual so nightly stays on Linux"
    );
    let linux_rules = config.definition("deep:bench")["rules"]
        .as_sequence()
        .unwrap();
    assert!(
        linux_rules
            .iter()
            .filter_map(Value::as_mapping)
            .any(|rule| {
                rule.get("if").and_then(Value::as_str)
                    == Some("$KITHARA_PIPELINE_KIND == \"bench\" && $BENCH_HOST == \"macos\"")
                    && rule.get("when").and_then(Value::as_str) == Some("never")
            })
    );
    let macos_rules = config.definition("deep:bench-macos")["rules"]
        .as_sequence()
        .unwrap();
    assert!(
        macos_rules
            .iter()
            .filter_map(Value::as_mapping)
            .any(|rule| {
                rule.get("if").and_then(Value::as_str)
                    == Some("$KITHARA_PIPELINE_KIND == \"bench\" && $BENCH_HOST != \"macos\"")
                    && rule.get("when").and_then(Value::as_str) == Some("never")
            })
    );
}

fn flatten_job_rules<'a>(
    config: &'a GitlabConfig,
    owner: &str,
    stack: &mut Vec<String>,
) -> Vec<&'a Mapping> {
    assert!(
        !stack.iter().any(|seen| seen == owner),
        "GitLab rule cycle through `{owner}`"
    );
    stack.push(owner.to_owned());
    let mut flattened = Vec::new();
    let rules = config
        .definition(owner)
        .get("rules")
        .unwrap_or_else(|| panic!("`{owner}` owns no rules"))
        .as_sequence()
        .unwrap_or_else(|| panic!("`{owner}` rules are not a sequence"));
    for rule in rules {
        match rule {
            Value::Mapping(mapping) => flattened.push(mapping),
            Value::Tagged(reference) => {
                let target = reference
                    .value
                    .as_sequence()
                    .expect("GitLab reference target is a sequence");
                let target_owner = target[0]
                    .as_str()
                    .expect("GitLab reference owner is a string");
                flattened.extend(flatten_job_rules(config, target_owner, stack));
            }
            _ => panic!("`{owner}` has an invalid rule"),
        }
    }
    stack.pop();
    flattened
}

fn is_gitlab_var(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn eval_gitlab_regex(
    op: &str,
    lhs: &str,
    rhs: &str,
    env: &BTreeMap<&str, &str>,
    expr: &str,
) -> bool {
    let var = lhs.trim().strip_prefix('$').unwrap_or_else(|| {
        panic!("unsupported GitLab regex LHS in expression: {expr}");
    });
    assert!(
        is_gitlab_var(var),
        "unsupported GitLab variable in expression: {expr}"
    );
    let actual = env.get(var).copied().unwrap_or("");
    let rhs = rhs.trim();
    let pattern = rhs
        .strip_prefix('/')
        .and_then(|rest| rest.strip_suffix('/'))
        .unwrap_or_else(|| {
            let pattern_var = rhs
                .strip_prefix('$')
                .unwrap_or_else(|| panic!("unsupported GitLab regex RHS in expression: {expr}"));
            assert!(
                is_gitlab_var(pattern_var),
                "unsupported GitLab regex variable in expression: {expr}"
            );
            env.get(pattern_var).copied().unwrap_or("")
        });
    let regex = Regex::new(pattern)
        .unwrap_or_else(|error| panic!("invalid GitLab regex `{pattern}` in `{expr}`: {error}"));
    let matched = regex.is_match(actual);
    if op == "=~" { matched } else { !matched }
}

fn eval_gitlab_equality(
    equal: bool,
    lhs: &str,
    rhs: &str,
    env: &BTreeMap<&str, &str>,
    expr: &str,
) -> bool {
    let var = lhs.trim().strip_prefix('$').unwrap_or_else(|| {
        panic!("unsupported GitLab rule LHS in expression: {expr}");
    });
    assert!(
        is_gitlab_var(var),
        "unsupported GitLab variable in expression: {expr}"
    );
    let raw = rhs.trim();
    let matched = if raw == "null" {
        env.get(var).is_none()
    } else {
        env.get(var).copied().unwrap_or("") == raw.trim_matches('"')
    };
    if equal { matched } else { !matched }
}

fn eval_gitlab_if(expr: &str, env: &BTreeMap<&str, &str>) -> bool {
    eval_gitlab_if_inner(expr, env, false)
}

fn eval_gitlab_if_inner(expr: &str, env: &BTreeMap<&str, &str>, allow_regex: bool) -> bool {
    let expr = expr.trim();
    if expr.is_empty() {
        return true;
    }
    if expr.starts_with('(') && expr.ends_with(')') {
        let mut depth = 0_usize;
        let mut wraps_all = true;
        for (index, ch) in expr.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && index + 1 < expr.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all {
            return eval_gitlab_if_inner(&expr[1..expr.len() - 1], env, allow_regex);
        }
    }
    for op in ["||", "&&"] {
        let mut depth = 0_usize;
        let mut in_quote = false;
        let mut in_regex = false;
        let bytes = expr.as_bytes();
        let mut index = 0;
        while index + 1 < bytes.len() {
            match bytes[index] {
                b'"' if !in_regex => in_quote = !in_quote,
                b'/' if !in_quote => in_regex = !in_regex,
                b'(' if !in_quote && !in_regex => depth += 1,
                b')' if !in_quote && !in_regex => depth -= 1,
                _ if !in_quote && !in_regex && depth == 0 && &expr[index..index + 2] == op => {
                    let left = eval_gitlab_if_inner(&expr[..index], env, allow_regex);
                    return if op == "||" {
                        left || eval_gitlab_if_inner(&expr[index + 2..], env, allow_regex)
                    } else {
                        left && eval_gitlab_if_inner(&expr[index + 2..], env, allow_regex)
                    };
                }
                _ => {}
            }
            index += 1;
        }
    }
    for op in ["=~", "!~"] {
        if let Some((lhs, rhs)) = expr.split_once(op) {
            assert!(
                allow_regex,
                "unsupported GitLab rule operator in expression: {expr}"
            );
            return eval_gitlab_regex(op, lhs, rhs, env, expr);
        }
    }
    if let Some((lhs, rhs)) = expr.split_once("==") {
        return eval_gitlab_equality(true, lhs, rhs, env, expr);
    }
    if let Some((lhs, rhs)) = expr.split_once("!=") {
        return eval_gitlab_equality(false, lhs, rhs, env, expr);
    }
    if let Some(var) = expr.strip_prefix('$') {
        let var = var.trim();
        assert!(
            is_gitlab_var(var),
            "unsupported GitLab rule expression: {expr}"
        );
        return !env.get(var).copied().unwrap_or("").is_empty();
    }
    panic!("unsupported GitLab rule expression: {expr}");
}

fn effective_rule_decision(
    config: &GitlabConfig,
    job: &str,
    env: &BTreeMap<&str, &str>,
    changed: Option<&[&str]>,
) -> Option<EffectiveRuleDecision> {
    let mut job_env = env.clone();
    job_env.entry("CI_JOB_NAME").or_insert(job);
    let Some(owner) = config.rules_owner(job) else {
        return Some(EffectiveRuleDecision {
            when: config
                .effective_value(job, "when")
                .and_then(|value| value.as_str().map(str::to_owned)),
            allow_failure: config
                .effective_value(job, "allow_failure")
                .and_then(|value| value.as_bool()),
            interruptible: config
                .effective_value(job, "interruptible")
                .and_then(|value| value.as_bool()),
        });
    };
    for rule in flatten_job_rules(config, &owner, &mut Vec::new()) {
        if let Some(condition) = rule.get("if").and_then(Value::as_str)
            && !eval_gitlab_if_inner(condition, &job_env, true)
        {
            continue;
        }
        if let Some(changes) = rule.get("changes")
            && let Some(changed_paths) = changed
        {
            let base = changes["compare_to"]
                .as_str()
                .and_then(|base| base.strip_prefix('$'))
                .unwrap_or_else(|| panic!("`{job}` compares with a commit the run names"));
            assert!(
                !job_env.get(base).copied().unwrap_or("").is_empty(),
                "`{job}` compares with {base}, which this run does not set"
            );
            let reached = changes["paths"]
                .as_sequence()
                .expect("changed paths are a sequence")
                .iter()
                .filter_map(Value::as_str)
                .any(|glob| {
                    changed_paths
                        .iter()
                        .any(|path| changes::gitlab_glob(glob.as_bytes(), path.as_bytes()))
                });
            if !reached {
                continue;
            }
        }
        if rule.get("when").and_then(Value::as_str) == Some("never") {
            return None;
        }
        return Some(EffectiveRuleDecision {
            when: rule
                .get("when")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    config
                        .effective_value(job, "when")
                        .and_then(|value| value.as_str().map(str::to_owned))
                }),
            allow_failure: rule
                .get("allow_failure")
                .and_then(Value::as_bool)
                .or_else(|| {
                    config
                        .effective_value(job, "allow_failure")
                        .and_then(|value| value.as_bool())
                }),
            interruptible: rule
                .get("interruptible")
                .and_then(Value::as_bool)
                .or_else(|| {
                    config
                        .effective_value(job, "interruptible")
                        .and_then(|value| value.as_bool())
                }),
        });
    }
    None
}

fn job_admitted_for_env(config: &GitlabConfig, job: &str, env: &BTreeMap<&str, &str>) -> bool {
    let Some(owner) = config.rules_owner(job) else {
        return false;
    };
    for rule in flatten_job_rules(config, &owner, &mut Vec::new()) {
        let matched = rule
            .get("if")
            .and_then(Value::as_str)
            .is_none_or(|condition| eval_gitlab_if(condition, env));
        if matched {
            return rule.get("when").and_then(Value::as_str) != Some("never");
        }
    }
    false
}

#[test]
fn deep_linux_pool_and_profile_matrix_preserves_coverage_and_refuses_invalid_combinations() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);
    for lane in ["deep-perf", "deep-bench"] {
        let github_kinds: Vec<&str> = lanes[lane]["kinds_github"]
            .as_array()
            .expect("kinds_github array")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert!(
            github_kinds.contains(&"nightly"),
            "`{lane}` must keep GitHub nightly coverage when the GitLab Linux pool is disabled"
        );
    }

    // Evaluate actual GitLab YAML rules against real variable combinations for
    // nightly and bench pipelines, rather than mirroring them in test code.
    let watched_jobs = [
        "deep:perf",
        "deep:bench",
        "deep:bench-macos",
        "deep:bench-unavailable",
        "linux:pool-unavailable",
    ];

    for (kind, profile, pool, host, expected_jobs) in [
        (
            "nightly",
            "split",
            "on",
            "",
            &["deep:perf", "deep:bench"][..],
        ),
        ("nightly", "split", "off", "", &[][..]),
        (
            "nightly",
            "gitlab-only",
            "on",
            "",
            &["deep:perf", "deep:bench"][..],
        ),
        (
            "nightly",
            "gitlab-only",
            "off",
            "",
            &["linux:pool-unavailable"][..],
        ),
        ("nightly", "github-only", "on", "", &[][..]),
        ("nightly", "github-only", "off", "", &[][..]),
        ("bench", "split", "on", "", &["deep:bench"][..]),
        ("bench", "split", "off", "", &["deep:bench-unavailable"][..]),
        ("bench", "split", "off", "macos", &["deep:bench-macos"][..]),
        (
            "bench",
            "gitlab-only",
            "off",
            "",
            &["deep:bench-unavailable", "linux:pool-unavailable"][..],
        ),
        (
            "bench",
            "github-only",
            "on",
            "",
            &["deep:bench-unavailable"][..],
        ),
    ] {
        let env = BTreeMap::from([
            ("KITHARA_PIPELINE_KIND", kind),
            ("KITHARA_CI_PROFILE", profile),
            ("KITHARA_LINUX_POOL", pool),
            ("BENCH_HOST", host),
        ]);
        let actual: Vec<&str> = watched_jobs
            .into_iter()
            .filter(|job| job_admitted_for_env(&config, job, &env))
            .collect();
        assert_eq!(
            actual, expected_jobs,
            "kind={kind} profile={profile} pool={pool} host={host}"
        );
    }

    // Verify scheduled nightly parity between GitHub lane.yml and GitLab deep.yml:
    // both leave RUN_BENCHMARKS unset when BENCH_TARGET is empty (compile-only),
    // and both export RUN_BENCHMARKS=1 when BENCH_TARGET is set without BENCH_PREFLIGHT.
    let lane_yml = fs::read_to_string(root.join(".github/workflows/lane.yml")).unwrap();
    let github_line = r#"if [ -n "$BENCH_TARGET" ] && [ -z "$BENCH_PREFLIGHT" ]; then export RUN_BENCHMARKS=1; fi"#;
    assert!(
        lane_yml.contains(github_line),
        "GitHub lane.yml must keep the scheduled-nightly benchmark guard"
    );
    let gitlab_line = r#"if [ -n "${BENCH_TARGET:-}" ] && [ -z "${BENCH_PREFLIGHT:-}" ]; then export RUN_BENCHMARKS="${RUN_BENCHMARKS:-1}"; fi"#;
    #[cfg(unix)]
    for (surface, snippet) in [("github", github_line), ("gitlab", gitlab_line)] {
        for (target, preflight, expected) in [
            ("", "", ""),
            ("kithara-dsp:kernels", "", "1"),
            ("kithara-dsp:kernels", "{}", ""),
        ] {
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("{snippet}; printf '%s' \"${{RUN_BENCHMARKS:-}}\""))
                .env_clear()
                .env("BENCH_TARGET", target)
                .env("BENCH_PREFLIGHT", preflight)
                .output()
                .unwrap();
            assert!(output.status.success(), "{surface}: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                expected,
                "{surface}: target={target:?} preflight={preflight:?}"
            );
        }
    }

    for job in ["host:provision", "host:replace-binary"] {
        assert_eq!(
            config.definition(job)["resource_group"].as_str(),
            Some("kithara-host-mac-mutation"),
            "{job} must share resource_group to serialize concurrent Mac host mutations"
        );
    }
}

#[test]
fn gitlab_rule_evaluator_panics_on_unsupported_regex_operators() {
    use std::panic;

    let env = BTreeMap::from([("A", "foo"), ("B", "bar")]);
    for expr in ["$A =~ /foo/", "$A !~ $B"] {
        let caught = panic::catch_unwind(|| eval_gitlab_if(expr, &env));
        assert!(
            caught.is_err(),
            "eval_gitlab_if must panic on unsupported operator in `{expr}`"
        );
    }
}

fn github_mr_jobs<'a>(lanes: &'a toml::Table, lane_jobs: &'a [(String, String)]) -> Vec<&'a str> {
    lanes
        .iter()
        .filter(|(_, lane)| {
            lane.get("kinds_github")
                .and_then(toml::Value::as_array)
                .is_some_and(|kinds| {
                    kinds
                        .iter()
                        .any(|kind| kind.as_str() == Some(MERGE_REQUEST_KIND))
                })
        })
        .map(|(name, _)| {
            lane_jobs
                .iter()
                .find(|(_, job_lane)| job_lane == name)
                .map_or_else(
                    || panic!("lane `{name}` has no GitLab job"),
                    |(job, _)| job.as_str(),
                )
        })
        .collect()
}

#[test]
fn open_gitlab_merge_request_runs_full_github_pr_linux_gate_automatically() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);
    let lane_jobs = config.lane_jobs();
    let mr_env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", MERGE_REQUEST_KIND),
        ("KITHARA_MERGE_REQUEST_BASE_SHA", "base"),
    ]);

    let github_mr = github_mr_jobs(&lanes, &lane_jobs);
    assert_eq!(github_mr.len(), 18);

    for job in github_mr {
        let decision = effective_rule_decision(&config, job, &mr_env, Some(&["README.md"]))
            .unwrap_or_else(|| panic!("MR omits GitHub PR gate job `{job}`"));
        assert_automatic_when(decision.when.as_deref(), job);
        assert_eq!(decision.allow_failure, None, "`{job}` must gate MRs");
        assert_eq!(
            decision.interruptible,
            Some(true),
            "`{job}` must be interruptible on MR updates"
        );
    }

    for (job, changed_path) in [
        ("apple:safari", "tests/wasm-runner/src/driver.rs"),
        ("linux:skills", "docs/skills/commit/SKILL.md"),
        ("deps:advisories", "Cargo.lock"),
    ] {
        let touched = effective_rule_decision(&config, job, &mr_env, Some(&[changed_path]))
            .unwrap_or_else(|| panic!("MR omits touched `{job}`"));
        assert_automatic_when(touched.when.as_deref(), job);
        assert_eq!(touched.allow_failure, None, "`{job}` gates when touched");

        let untouched = effective_rule_decision(&config, job, &mr_env, Some(&["README.md"]))
            .unwrap_or_else(|| panic!("MR hides untouched `{job}`"));
        assert_eq!(untouched.when.as_deref(), Some("manual"));
        assert_eq!(untouched.allow_failure, Some(true));
        assert_eq!(untouched.interruptible, Some(true));
    }

    assert!(
        effective_rule_decision(&config, "linux:deep-ui", &mr_env, Some(&["README.md"])).is_none()
    );
    let ui_unavailable = effective_rule_decision(
        &config,
        "linux:deep-ui-unavailable",
        &mr_env,
        Some(&["README.md"]),
    )
    .expect("MR surfaces GPU unavailability explicitly");
    assert_eq!(ui_unavailable.when.as_deref(), Some("manual"));
    assert_eq!(ui_unavailable.allow_failure, Some(true));

    let gpu_env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", MERGE_REQUEST_KIND),
        ("KITHARA_MERGE_REQUEST_BASE_SHA", "base"),
        ("KITHARA_GPU_POOL", "on"),
    ]);
    let gpu_decision =
        effective_rule_decision(&config, "linux:deep-ui", &gpu_env, Some(&["README.md"]))
            .expect("GPU pool enables linux:deep-ui on MR");
    assert_automatic_when(gpu_decision.when.as_deref(), "linux:deep-ui");
    assert_eq!(gpu_decision.interruptible, Some(true));
    assert!(
        effective_rule_decision(
            &config,
            "linux:deep-ui-unavailable",
            &gpu_env,
            Some(&["README.md"])
        )
        .is_none()
    );

    let win_unavailable = effective_rule_decision(
        &config,
        "windows:unavailable",
        &mr_env,
        Some(&["README.md"]),
    )
    .expect("MR surfaces Windows unavailability explicitly");
    assert_eq!(win_unavailable.when.as_deref(), Some("manual"));
    assert_eq!(win_unavailable.allow_failure, Some(true));
}

#[test]
fn quarantine_runs_only_gitlab_owned_checks_automatically_and_exposes_remaining_as_manual() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);
    let lane_jobs = config.lane_jobs();
    let quarantine_env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "quarantine"),
        ("KITHARA_QUARANTINE_SHA", "head"),
        ("KITHARA_QUARANTINE_BASE_SHA", "base"),
    ]);

    let mut automatic = BTreeSet::new();
    let mut manual = BTreeSet::new();
    for job in throughput::jobs(&config) {
        let Some(decision) =
            effective_rule_decision(&config, job, &quarantine_env, Some(&["README.md"]))
        else {
            continue;
        };
        if decision.when.as_deref() == Some("manual") {
            assert_eq!(
                decision.allow_failure,
                Some(true),
                "`{job}` manual must not block"
            );
            assert_eq!(
                decision.interruptible,
                Some(true),
                "`{job}` manual must be interruptible"
            );
            manual.insert(job);
        } else {
            automatic.insert(job);
        }
    }

    assert_eq!(
        automatic,
        BTreeSet::from([
            "apple:ios",
            "apple:ios-test",
            "apple:ios-test-build",
            "apple:lint",
            "apple:net-units",
            "apple:test",
            "apple:xcframework",
            "deps:deny",
            "deps:unused",
            "linux:lint",
            "linux:tooling",
            "verdict",
        ])
    );

    for job in github_mr_jobs(&lanes, &lane_jobs) {
        assert!(
            !automatic.contains(job),
            "quarantine must not auto-run `{job}`"
        );
        assert!(
            manual.contains(job),
            "quarantine must expose `{job}` as manual"
        );
    }

    for mirrored in [
        "android:build",
        "apple:msrv",
        "apple:safari",
        "deep:bench",
        "deep:bench-macos",
        "deep:perf",
        "deep:rtsan",
        "deps:advisories",
        "deps:features",
        "deps:semver",
        "deps:shear",
        "linux:check",
        "linux:coverage",
        "linux:deep-affected-parity",
        "linux:deep-fuzz",
        "linux:deep-miri",
        "linux:deep-mutants-analysis",
        "linux:deep-mutants-playback",
        "linux:deep-mutants-stream",
        "linux:deep-mutants-ui",
        "linux:deep-ui-unavailable",
        "linux:deps-features-invariants",
        "linux:deps-features-invariants-rest",
        "linux:deps-features-workspace",
        "linux:integration-regressions",
        "linux:loom",
        "linux:quality-architecture",
        "linux:quality-assess",
        "linux:quality-coverage-risk",
        "linux:quality-health",
        "linux:quality-similarity",
        "linux:secrets",
        "linux:selenium-firefox",
        "linux:skills",
        "linux:web-firefox",
        "windows:unavailable",
    ] {
        assert!(
            manual.contains(mirrored),
            "quarantine must expose `{mirrored}` as manual"
        );
    }

    let retry_env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "quarantine"),
        ("KITHARA_QUARANTINE_SHA", "head"),
        ("KITHARA_QUARANTINE_BASE_SHA", "base"),
        ("KITHARA_QUARANTINE_JOBS", "^(apple:lint)$"),
    ]);
    let repeated: BTreeSet<&str> = throughput::jobs(&config)
        .into_iter()
        .filter(|job| {
            effective_rule_decision(&config, job, &retry_env, Some(&["README.md"])).is_some()
        })
        .collect();
    assert_eq!(
        repeated,
        BTreeSet::from(["apple:ios-test-build", "apple:lint", "apple:xcframework"])
    );

    let suite_env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "quarantine"),
        ("KITHARA_QUARANTINE_SHA", "head"),
        ("KITHARA_QUARANTINE_BASE_SHA", "base"),
        ("KITHARA_QUARANTINE_JOBS", "^(apple:ios-test)$"),
    ]);
    for job in [
        "apple:ios-test-build",
        "apple:ios-test",
        "apple:xcframework",
    ] {
        assert!(
            effective_rule_decision(&config, job, &suite_env, Some(&["README.md"])).is_some(),
            "{job} must be available to repeat the simulator suite"
        );
    }
    assert!(
        effective_rule_decision(&config, "apple:lint", &suite_env, Some(&["README.md"])).is_none()
    );
}

#[test]
fn manual_jobs_never_block_verdict_or_strand_dependent_jobs_in_created_state() {
    let config = GitlabConfig::load(&workspace_root());
    let verdict_needs: BTreeSet<&str> = config.definition("verdict")["needs"]
        .as_sequence()
        .expect("verdict needs")
        .iter()
        .map(throughput::needed_job)
        .collect();

    for kind in throughput::REVIEW_KINDS {
        for profile in ["", "gitlab-only"] {
            let mut env = BTreeMap::from([("KITHARA_PIPELINE_KIND", kind)]);
            if !profile.is_empty() {
                env.insert("KITHARA_CI_PROFILE", profile);
            }
            if kind == MERGE_REQUEST_KIND {
                env.insert("KITHARA_MERGE_REQUEST_BASE_SHA", "base");
            } else {
                env.insert("KITHARA_QUARANTINE_SHA", "head");
                env.insert("KITHARA_QUARANTINE_BASE_SHA", "base");
            }

            let decisions: BTreeMap<&str, EffectiveRuleDecision> = throughput::jobs(&config)
                .into_iter()
                .filter_map(|job| {
                    effective_rule_decision(&config, job, &env, Some(&["README.md"]))
                        .map(|decision| (job, decision))
                })
                .collect();

            let manual_jobs: BTreeSet<&str> = decisions
                .iter()
                .filter(|(_, decision)| decision.when.as_deref() == Some("manual"))
                .map(|(job, decision)| {
                    assert_eq!(
                        decision.allow_failure,
                        Some(true),
                        "{kind}/{profile}: manual `{job}` must set allow_failure: true"
                    );
                    *job
                })
                .collect();

            let verdict = decisions
                .get("verdict")
                .unwrap_or_else(|| panic!("{kind}/{profile}: verdict must run"));
            assert_eq!(
                verdict.when.as_deref(),
                Some("always"),
                "{kind}/{profile}: verdict must always run"
            );
            for needed in &verdict_needs {
                assert!(
                    !manual_jobs.contains(needed),
                    "{kind}/{profile}: manual `{needed}` would block verdict"
                );
            }

            for job in decisions.keys() {
                for need in throughput::needs(&config, job) {
                    let target = throughput::needed_job(&need);
                    assert!(
                        !manual_jobs.contains(target),
                        "{kind}/{profile}: `{job}` depends on manual `{target}` and would strand in created"
                    );
                }
            }

            for omitted in [
                "apple:test-flash-off",
                "apple:swift-test",
                "android:test",
                "linux:quality-report",
                "live:network",
            ] {
                assert!(
                    !decisions.contains_key(omitted),
                    "{kind}/{profile}: `{omitted}` must not be instantiated on review pipelines"
                );
            }
        }
    }
}
