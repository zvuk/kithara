use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

use kithara_test_args::{CaseArgs, TestArgs};
use kithara_test_utils::TestBudget;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::quote;
use serde_yaml_ng::{Mapping, Value};
use syn::{
    Attribute, Expr, ImplItemFn, Item, ItemFn, ItemMod, Meta, Token, TraitItemFn,
    parse::Parser,
    punctuated::Punctuated,
    visit::{self, Visit},
};

const STRESS_RAW_DIR: &str = "${{ runner.temp }}/kithara-stress/raw";
const STRESS_EXECUTE_COMMAND: &str = r#"if [ "$FROZEN_PLAN" = "true" ] && [ -z "$TIER" ]; then
  echo "Frozen stress contract requires a tier" >&2
  exit 1
fi
args=(
  --subject-root "$RUNNER_TEMP/kithara-stress/subject"
  --output "$RUNNER_TEMP/kithara-stress/raw/shard-$SHARD_INDEX"
  --expected-controller-sha "$CONTROLLER_SHA"
  --expected-subject-sha "$SUBJECT_SHA"
  --shard-index "$SHARD_INDEX"
  --shard-count "$SHARD_COUNT"
)
[[ -z "$FILTER" ]] || args+=(--filter "$FILTER")
[[ -z "$COUNT" ]] || args+=(--count "$COUNT")
[[ -z "$TIER" ]] || args+=(--tier "$TIER")
# `--mode` and `--lane` repeat per entry; each input is a space-separated
# list, so one flag carrying the whole string would name a mode or a lane
# that does not exist and fail the run at argument parsing.
for mode in $MODE; do args+=(--mode "$mode"); done
for lane in $LANE; do args+=(--lane "$lane"); done
just ci cache-exec stress-execute just ci stress "${args[@]}""#;
const STRESS_REPORT_COMMAND: &str = r#"if [ "$FROZEN_PLAN" = "true" ] && [ -z "$TIER" ]; then
  echo "Frozen stress contract requires a tier" >&2
  exit 1
fi
args=()
# One root per shard: each artifact carries its evidence under `shard-<index>`.
for raw in "$RUNNER_TEMP"/kithara-stress/raw/shard-*; do args+=(--raw "$raw"); done
args+=(
  --output "$RUNNER_TEMP/kithara-stress/stress-report.md"
  --expected-controller-sha "$CONTROLLER_SHA"
  --expected-subject-sha "$SUBJECT_SHA"
  --execute-result "$EXECUTE_RESULT"
)
[[ -z "$FILTER" ]] || args+=(--filter "$FILTER")
[[ -z "$COUNT" ]] || args+=(--count "$COUNT")
[[ -z "$TIER" ]] || args+=(--tier "$TIER")
for mode in $MODE; do args+=(--mode "$mode"); done
for lane in $LANE; do args+=(--lane "$lane"); done
just ci cache-exec stress-report just ci stress-report "${args[@]}""#;

const AUTHORIZATION_COMMAND: &str =
    "cargo run --locked -p xtask --no-default-features --bin ci-bootstrap -- github authorize";
const REQUIRED_COMMAND: &str =
    "cargo run --locked -p xtask --no-default-features --bin ci-bootstrap -- github required";

fn github_workflow(name: &str) -> Value {
    let text = github_workflow_text(name);
    serde_yaml_ng::from_str(&text).expect("workflow is valid YAML")
}

fn github_workflow_text(name: &str) -> String {
    fs::read_to_string(workflows_dir().join(name)).expect("workflow is readable")
}

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

fn workflows_dir() -> PathBuf {
    workspace_root().join(".github/workflows")
}

fn workflow_file_names() -> BTreeSet<String> {
    fs::read_dir(workflows_dir())
        .expect("workflow directory is readable")
        .map(|entry| {
            entry
                .expect("workflow entry is readable")
                .file_name()
                .to_str()
                .expect("workflow file name is UTF-8")
                .to_owned()
        })
        .filter(|name| name.ends_with(".yml"))
        .collect()
}

#[test]
fn workflow_reads_follow_the_running_checkout() {
    if std::env::var_os("KITHARA_WORKFLOW_RELOCATION_TEST").is_some() {
        assert_eq!(
            github_workflow_text("relocation.yml"),
            "workflow from relocated package\n"
        );
        return;
    }
    let directory = tempfile::tempdir().expect("relocated checkout");
    let package = directory.path().join("xtask");
    fs::create_dir(&package).expect("relocated test package");
    let workflows = directory.path().join(".github/workflows");
    fs::create_dir_all(&workflows).expect("relocated workflows");
    fs::write(
        workflows.join("relocation.yml"),
        "workflow from relocated package\n",
    )
    .expect("relocated workflow");
    let output = Command::new(std::env::current_exe().expect("current test binary"))
        .args([
            "--exact",
            "workflow_reads_follow_the_running_checkout",
            "--nocapture",
        ])
        .env("CARGO_MANIFEST_DIR", package)
        .env("KITHARA_WORKFLOW_RELOCATION_TEST", "1")
        .output()
        .expect("run the cached binary against a different checkout");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("running 1 test"),
        "child did not execute: {stdout} {stderr}"
    );
    assert!(
        output.status.success(),
        "relocated workflow read failed: {stdout} {stderr}"
    );
}

fn configured_stress_prekill_secs(root: &Path) -> u64 {
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let modes = config["stress"]["modes"]
        .as_table()
        .expect("stress modes are configured");
    let values = modes
        .values()
        .filter_map(|mode| mode.get("set_env"))
        .filter_map(toml::Value::as_table)
        .filter_map(|environment| environment.get("KITHARA_HANG_PREKILL_SECS"))
        .filter_map(toml::Value::as_str)
        .map(|value| value.parse::<u64>().expect("pre-kill value is seconds"))
        .collect::<BTreeSet<_>>();
    assert_eq!(values.len(), 1, "stress modes disagree on pre-kill timing");
    values
        .into_iter()
        .next()
        .expect("pre-kill timing is configured")
}

fn mapping_field<'a>(mapping: &'a Mapping, name: &str) -> &'a Value {
    mapping
        .get(name)
        .unwrap_or_else(|| panic!("YAML mapping has no `{name}` field"))
}

fn workflow_jobs(workflow: &Value) -> &Mapping {
    mapping_field(
        workflow.as_mapping().expect("workflow is a mapping"),
        "jobs",
    )
    .as_mapping()
    .expect("workflow jobs are a mapping")
}

fn workflow_concurrency(workflow: &Value) -> &Mapping {
    mapping_field(
        workflow.as_mapping().expect("workflow is a mapping"),
        "concurrency",
    )
    .as_mapping()
    .expect("workflow concurrency is a mapping")
}

fn workflow_job<'a>(jobs: &'a Mapping, name: &str) -> &'a Mapping {
    mapping_field(jobs, name)
        .as_mapping()
        .unwrap_or_else(|| panic!("workflow job `{name}` must be a mapping"))
}

fn workflow_job_names(jobs: &Mapping) -> BTreeSet<String> {
    jobs.keys()
        .map(|name| {
            name.as_str()
                .expect("workflow job name is a string")
                .to_owned()
        })
        .collect()
}

fn job_needs(job: &Mapping) -> BTreeSet<String> {
    match mapping_field(job, "needs") {
        Value::String(name) => BTreeSet::from([name.clone()]),
        Value::Sequence(names) => names
            .iter()
            .map(|name| {
                name.as_str()
                    .expect("workflow dependency is a string")
                    .to_owned()
            })
            .collect(),
        _ => panic!("workflow job dependencies must be a string or sequence"),
    }
}

fn first_step(job: &Mapping) -> &Mapping {
    mapping_field(job, "steps")
        .as_sequence()
        .expect("workflow steps are a sequence")
        .first()
        .expect("workflow has at least one step")
        .as_mapping()
        .expect("workflow step is a mapping")
}

fn named_step<'a>(job: &'a Mapping, name: &str) -> &'a Mapping {
    mapping_field(job, "steps")
        .as_sequence()
        .expect("workflow steps are a sequence")
        .iter()
        .find_map(|step| {
            let step = step.as_mapping()?;
            (step.get("name").and_then(Value::as_str) == Some(name)).then_some(step)
        })
        .unwrap_or_else(|| panic!("workflow job has no `{name}` step"))
}

fn job_step_names(job: &Mapping) -> BTreeSet<String> {
    mapping_field(job, "steps")
        .as_sequence()
        .expect("workflow steps are a sequence")
        .iter()
        .map(|step| {
            mapping_field(
                step.as_mapping().expect("workflow step is a mapping"),
                "name",
            )
            .as_str()
            .expect("workflow step name is a string")
            .to_owned()
        })
        .collect()
}

fn assert_action_repository(step: &Mapping, repository: &str) {
    let uses = mapping_field(step, "uses")
        .as_str()
        .expect("action reference is a string");
    assert_eq!(uses.split_once('@').map(|(name, _)| name), Some(repository));
}

fn assert_checkout(step: &Mapping, path: &str, repository: &str, revision: &str) {
    assert_action_repository(step, "actions/checkout");
    let inputs = mapping_field(step, "with")
        .as_mapping()
        .expect("checkout inputs are a mapping");
    assert_eq!(mapping_field(inputs, "path").as_str(), Some(path));
    assert_eq!(
        mapping_field(inputs, "repository").as_str(),
        Some(repository)
    );
    assert_eq!(mapping_field(inputs, "ref").as_str(), Some(revision));
    assert_eq!(
        mapping_field(inputs, "persist-credentials").as_bool(),
        Some(false)
    );
}

fn step_position(job: &Mapping, name: &str) -> usize {
    mapping_field(job, "steps")
        .as_sequence()
        .expect("workflow steps are a sequence")
        .iter()
        .position(|step| {
            step.as_mapping()
                .and_then(|step| step.get("name"))
                .and_then(Value::as_str)
                == Some(name)
        })
        .unwrap_or_else(|| panic!("workflow job has no `{name}` step"))
}

fn assert_always(step: &Mapping) {
    assert_eq!(mapping_field(step, "if").as_str(), Some("always()"));
}

fn assert_uploads(step: &Mapping, paths: &[&str]) {
    assert_always(step);
    assert_action_repository(step, "actions/upload-artifact");
    let with = mapping_field(step, "with")
        .as_mapping()
        .expect("artifact inputs are a mapping");
    let actual: BTreeSet<&str> = mapping_field(with, "path")
        .as_str()
        .expect("artifact paths are a string")
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .collect();
    assert_eq!(actual, paths.iter().copied().collect());
}

fn assert_no_key(value: &Value, forbidden: &str) {
    match value {
        Value::Sequence(values) => {
            for value in values {
                assert_no_key(value, forbidden);
            }
        }
        Value::Mapping(mapping) => {
            for (key, value) in mapping {
                assert_ne!(
                    key.as_str(),
                    Some(forbidden),
                    "workflow contains forbidden `{forbidden}`"
                );
                assert_no_key(value, forbidden);
            }
        }
        _ => {}
    }
}

fn assert_hosted_authorization(job: &Mapping) {
    assert_eq!(
        mapping_field(job, "runs-on").as_str(),
        Some("ubuntu-latest")
    );

    let checkout = first_step(job);
    assert!(
        mapping_field(checkout, "uses")
            .as_str()
            .expect("hosted gate starts with a checkout action")
            .starts_with("actions/checkout@")
    );
    assert_eq!(
        mapping_field(
            mapping_field(checkout, "with")
                .as_mapping()
                .expect("checkout options are a mapping"),
            "persist-credentials"
        ),
        &Value::Bool(false)
    );
    let step = named_step(job, "Validate actor and runner labels");
    let env = mapping_field(step, "env")
        .as_mapping()
        .expect("authorization environment is a mapping");
    assert_eq!(
        mapping_field(env, "EVENT_NAME").as_str(),
        Some("${{ github.event_name }}")
    );
    assert_eq!(
        mapping_field(env, "ACTOR").as_str(),
        Some("${{ github.actor }}")
    );
    assert_eq!(
        mapping_field(env, "OWNER").as_str(),
        Some("${{ github.repository_owner }}")
    );
    assert_eq!(
        mapping_field(env, "RUNNER_LABELS").as_str(),
        Some("${{ vars.KITHARA_RUNNER_LABELS }}")
    );
    assert_eq!(
        mapping_field(env, "GITHUB_SHA").as_str(),
        Some("${{ github.sha }}")
    );
    assert_eq!(
        mapping_field(env, "EXPECTED_SHA").as_str(),
        Some("${{ inputs.expected_sha || '' }}")
    );
    assert_eq!(
        mapping_field(step, "run")
            .as_str()
            .expect("authorization step is a script")
            .trim(),
        AUTHORIZATION_COMMAND
    );
}

/// Both entry points of `ci.yml` take the gate inputs, with `workflow_dispatch`
/// carrying optional `expected_sha` for bridge verification.
fn assert_ci_entry_inputs(workflow: &Value) {
    let root = workflow.as_mapping().expect("workflow is a mapping");
    let triggers = mapping_field(root, "on")
        .as_mapping()
        .expect("workflow triggers are a mapping");
    for (trigger, expected_keys) in [
        (
            "workflow_call",
            BTreeSet::from([
                "fixture-refresh",
                "required_lanes",
                "plan",
                "plan-request",
                "plan-policy",
            ]),
        ),
        (
            "workflow_dispatch",
            BTreeSet::from([
                "expected_sha",
                "fixture-refresh",
                "required_lanes",
                "plan",
                "plan-request",
                "plan-policy",
            ]),
        ),
    ] {
        let inputs = mapping_field(
            mapping_field(triggers, trigger)
                .as_mapping()
                .unwrap_or_else(|| panic!("{trigger} is a mapping")),
            "inputs",
        )
        .as_mapping()
        .expect("workflow inputs are a mapping");
        assert_eq!(
            inputs
                .keys()
                .map(|name| name.as_str().expect("input name is a string"))
                .collect::<BTreeSet<_>>(),
            expected_keys
        );
        for key in ["required_lanes", "expected_sha"] {
            if !expected_keys.contains(key) {
                continue;
            }
            let input = mapping_field(inputs, key)
                .as_mapping()
                .unwrap_or_else(|| panic!("{key} is a mapping"));
            assert_eq!(mapping_field(input, "type").as_str(), Some("string"));
            assert_eq!(mapping_field(input, "default").as_str(), Some(""));
        }
    }
}

#[test]
fn github_ci_is_fail_closed_and_aggregates_every_job() {
    let workflow = github_workflow("ci.yml");
    assert_ci_entry_inputs(&workflow);
    let concurrency = workflow_concurrency(&workflow);
    assert_eq!(
        mapping_field(concurrency, "group").as_str(),
        Some("ci-${{ github.ref }}")
    );
    // One queue per branch: a newer push supersedes obsolete work from the same
    // branch while pushes to different branches remain independent.
    assert_eq!(
        mapping_field(concurrency, "cancel-in-progress").as_bool(),
        Some(true)
    );
    assert!(
        !concurrency.contains_key("queue"),
        "GitHub concurrency has no queue extension"
    );
    let jobs = workflow_jobs(&workflow);

    let authorize = workflow_job(jobs, "authorize");
    assert_hosted_authorization(authorize);
    // The one condition this job may carry. Anything else here, and a push that
    // should have been judged is skipped instead - reported as a green run. Both
    // halves are load-bearing: the variable admits a repository that declares
    // runners, the fork flag admits one whose settings this repository cannot
    // read.
    assert_eq!(
        mapping_field(authorize, "if").as_str(),
        Some(
            "(inputs.plan != '' || inputs.plan-request != '' || inputs.plan-policy != '') || github.event.repository.fork || vars.KITHARA_RUNNER_LABELS != ''"
        )
    );
    assert!(
        !jobs.contains_key("gate"),
        "a runner reachability check must not add a self-hosted admission"
    );

    for name in workflow_job_names(jobs) {
        if matches!(name.as_str(), "authorize" | "required") {
            continue;
        }
        let job = workflow_job(jobs, &name);
        assert_no_key(&Value::Mapping(job.clone()), "continue-on-error");
        assert_eq!(
            job_needs(job),
            BTreeSet::from(["authorize".to_owned()]),
            "workflow job `{name}` must depend directly on hosted authorization"
        );
        let condition = job.get("if").and_then(Value::as_str).unwrap_or_default();
        assert!(!condition.contains("KITHARA_RUNNER_LABELS"));
        assert!(!condition.contains("github.actor"));
    }

    // The push entry describes no lane of its own. It names a role, and the
    // catalog answers which lanes that is - so a gate lane cannot be declared
    // here and nowhere else, which is how GitHub and GitLab drifted apart.
    let lanes = workflow_job(jobs, "lanes");
    assert_eq!(
        mapping_field(lanes, "uses").as_str(),
        Some("./.github/workflows/run.yml")
    );
    let with = mapping_field(lanes, "with")
        .as_mapping()
        .expect("the gate call passes inputs");
    assert_eq!(mapping_field(with, "role").as_str(), Some("gate"));
    assert!(
        mapping_field(with, "only")
            .as_str()
            .expect("gate passes the selector")
            .contains("inputs.required_lanes")
    );
    for (name, role) in [
        ("deep", "deep"),
        ("platforms", "platforms"),
        ("quality", "quality"),
    ] {
        let job = workflow_job(jobs, name);
        let with = mapping_field(job, "with")
            .as_mapping()
            .unwrap_or_else(|| panic!("{name} passes inputs"));
        assert_eq!(mapping_field(with, "role").as_str(), Some(role));
        assert!(
            mapping_field(with, "only")
                .as_str()
                .unwrap_or_else(|| panic!("{name} passes the selector"))
                .contains("inputs.required_lanes")
        );
    }
    for name in workflow_job_names(jobs) {
        let job = workflow_job(jobs, &name);
        assert_no_key(&Value::Mapping(job.clone()), "strategy");
    }

    // The Android baseline needs the emulator pool, so a push starts it by name
    // rather than through the shared fan-out.
    let android = workflow_job(jobs, "android");
    assert_eq!(
        mapping_field(android, "uses").as_str(),
        Some("./.github/workflows/android.yml")
    );
    assert!(
        mapping_field(android, "if")
            .as_str()
            .expect("android carries a condition")
            .contains("' android-test '")
    );

    let required = workflow_job(jobs, "required");
    assert_eq!(
        mapping_field(required, "runs-on").as_str(),
        Some("ubuntu-latest")
    );
    // The aggregate demands success from every job it needs, and a skip is not a
    // success, so it has to carry the same guard verbatim or it alone stays red
    // on a repository the run skipped.
    assert_eq!(
        mapping_field(required, "if").as_str(),
        Some(
            "${{ always() && ((inputs.plan != '' || inputs.plan-request != '' || inputs.plan-policy != '') || github.event.repository.fork || vars.KITHARA_RUNNER_LABELS != '') }}"
        )
    );
    let mut expected = workflow_job_names(jobs);
    expected.remove("required");
    assert_eq!(job_needs(required), expected);

    let step = named_step(
        required,
        "Require every CI job to have executed successfully",
    );
    let env = mapping_field(step, "env")
        .as_mapping()
        .expect("required environment is a mapping");
    assert_eq!(
        mapping_field(env, "RESULTS").as_str(),
        Some("${{ toJSON(needs) }}")
    );
    assert_eq!(
        mapping_field(env, "REQUIRED_LANES").as_str(),
        Some(
            "${{ github.ref == format('refs/heads/{0}', github.event.repository.default_branch) && 'all' || inputs.required_lanes || '' }}"
        )
    );
    assert_eq!(
        mapping_field(step, "run")
            .as_str()
            .expect("required step is a script")
            .trim(),
        REQUIRED_COMMAND
    );
}

// A push to a branch whose pull request is ready for review runs the suite
// whole, a draft's push only the draft scope. Nothing here reacts to a pull
// request, so the push asks: the hosted job looks the request up before any
// job reaches the fleet, and every role reads the one kind it named instead of
// deciding again.
#[test]
fn a_ready_pull_request_is_a_merge_request_pipeline() {
    let workflow = github_workflow("ci.yml");
    let jobs = workflow_jobs(&workflow);

    let authorize = workflow_job(jobs, "authorize");
    let outputs = mapping_field(authorize, "outputs")
        .as_mapping()
        .expect("authorization names outputs");
    assert_eq!(
        mapping_field(outputs, "kind").as_str(),
        Some("${{ steps.kind.outputs.kind }}")
    );
    assert_eq!(
        mapping_field(outputs, "priority").as_str(),
        Some("${{ steps.kind.outputs.priority }}")
    );
    assert_eq!(
        mapping_field(outputs, "base-sha").as_str(),
        Some("${{ steps.kind.outputs.base-sha }}")
    );
    assert_eq!(
        mapping_field(outputs, "base-repository").as_str(),
        Some("${{ steps.kind.outputs.base-repository }}")
    );
    let step = named_step(authorize, "Name the pipeline kind");
    assert_eq!(mapping_field(step, "id").as_str(), Some("kind"));
    let env = mapping_field(step, "env")
        .as_mapping()
        .expect("the kind step reads its inputs from the environment");
    assert_eq!(
        mapping_field(env, "GH_TOKEN").as_str(),
        Some("${{ github.token }}")
    );
    let script = mapping_field(step, "run")
        .as_str()
        .expect("the kind step is a script");
    for named in ["main", ".parent.full_name", "PULLS", "github kind"] {
        assert!(
            script.contains(named),
            "the kind step never reads `{named}`"
        );
    }
    assert!(script.contains("echo \"priority=false\" >> \"$GITHUB_OUTPUT\""));

    for name in ["lanes", "deep", "platforms", "quality"] {
        let with = mapping_field(workflow_job(jobs, name), "with")
            .as_mapping()
            .unwrap_or_else(|| panic!("{name} passes inputs"));
        assert_eq!(
            mapping_field(with, "kind").as_str(),
            Some("${{ needs.authorize.outputs.kind }}"),
            "role `{name}` decides the pipeline kind again"
        );
        assert_eq!(
            mapping_field(with, "priority").as_str(),
            Some("${{ needs.authorize.outputs.priority == 'true' }}"),
            "{name}"
        );
    }

    let gate = mapping_field(workflow_job(jobs, "lanes"), "with")
        .as_mapping()
        .expect("the gate passes its comparison base");
    assert_eq!(
        mapping_field(gate, "base-repository").as_str(),
        Some("${{ needs.authorize.outputs.base-repository }}")
    );
    let base = mapping_field(gate, "base-sha")
        .as_str()
        .expect("the gate has a fallback comparison base");
    assert!(base.contains("needs.authorize.outputs.base-sha"));
    assert!(base.contains("github.event.before"));
    assert!(base.contains("0000000000000000000000000000000000000000"));
    assert!(base.contains("github.event.repository.default_branch"));

    let run = github_workflow("run.yml");
    assert_eq!(
        run["on"]["workflow_call"]["inputs"]["priority"]["type"].as_str(),
        Some("boolean")
    );
    assert_eq!(
        run["on"]["workflow_call"]["inputs"]["priority"]["default"].as_bool(),
        Some(false)
    );
    let render = named_step(
        workflow_job(workflow_jobs(&run), "select"),
        "Render the jobs this role schedules",
    );
    assert_eq!(
        mapping_field(render, "env")["PRIORITY"].as_str(),
        Some("${{ inputs.priority }}")
    );
}

// One entry reacts to every push. Optional suites belong inside that run so a
// commit has one verdict rather than independent CI and UI results.
#[test]
fn the_gate_is_the_only_workflow_every_push_starts() {
    let mut entries = Vec::new();
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        let on = mapping_field(workflow.as_mapping().expect("workflow is a mapping"), "on");
        if on
            .as_mapping()
            .and_then(|on| on.get("push"))
            .is_some_and(Value::is_null)
        {
            entries.push(name);
        }
    }
    assert_eq!(
        entries,
        vec!["ci.yml".to_owned()],
        "a push starts more than the gate"
    );
}

fn concurrency_prefixes(owner: &Mapping) -> BTreeSet<String> {
    let Some(concurrency) = owner.get("concurrency") else {
        return BTreeSet::new();
    };
    let group = match concurrency {
        Value::String(group) => group.as_str(),
        Value::Mapping(mapping) => mapping_field(mapping, "group")
            .as_str()
            .expect("concurrency group is a string"),
        _ => panic!("concurrency is a string or a mapping"),
    };
    let formatted: BTreeSet<String> = group
        .match_indices("format('")
        .map(|(index, marker)| {
            let literal = group[index + marker.len()..]
                .split('\'')
                .next()
                .expect("format template is quoted");
            group_prefix(literal)
        })
        .collect();
    if formatted.is_empty() {
        BTreeSet::from([group_prefix(group)])
    } else {
        formatted
    }
}

#[test]
fn a_queue_is_never_declared_beside_a_cancellation_that_can_fire() {
    let mut conflicts = Vec::new();
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        let mut owners = vec![("".to_owned(), workflow.as_mapping().cloned())];
        for (job_name, job) in workflow_jobs(&workflow) {
            let job_name = job_name.as_str().expect("workflow job name is a string");
            owners.push((format!(" job `{job_name}`"), job.as_mapping().cloned()));
        }
        for (where_, owner) in owners {
            let Some(Value::Mapping(concurrency)) =
                owner.as_ref().and_then(|owner| owner.get("concurrency"))
            else {
                continue;
            };
            if concurrency.get("queue").and_then(Value::as_str) != Some("max") {
                continue;
            }
            // GitHub rejects `queue: max` beside `cancel-in-progress: true`, and
            // an expression that reads false on a fork still reads true upstream.
            if concurrency
                .get("cancel-in-progress")
                .and_then(Value::as_bool)
                != Some(false)
            {
                conflicts.push(format!("{name}{where_}"));
            }
        }
    }

    assert!(
        conflicts.is_empty(),
        "`queue: max` needs `cancel-in-progress: false`, not an expression that can read true: {conflicts:?}"
    );
}

// What a group expression can evaluate to, down to the part no branch varies:
// `heavy-linux-{0}` and `heavy-linux-${{ github.repository }}` name one queue.
fn group_prefix(group: &str) -> String {
    group
        .split(['{', '$'])
        .next()
        .unwrap_or(group)
        .trim()
        .to_owned()
}

#[test]
fn a_called_workflow_never_waits_on_the_group_its_caller_holds() {
    let mut deadlocks = Vec::new();
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        let held = concurrency_prefixes(workflow.as_mapping().expect("workflow is a mapping"));
        for (job_name, job) in workflow_jobs(&workflow) {
            let job = job.as_mapping().expect("workflow job is a mapping");
            let Some(called) = job
                .get("uses")
                .and_then(Value::as_str)
                .and_then(|uses| uses.strip_prefix("./.github/workflows/"))
            else {
                continue;
            };
            let mut caller = held.clone();
            caller.extend(concurrency_prefixes(job));
            let callee = concurrency_prefixes(
                github_workflow(called)
                    .as_mapping()
                    .expect("called workflow is a mapping"),
            );
            let shared: Vec<&String> = caller.intersection(&callee).collect();
            if !shared.is_empty() {
                let job_name = job_name.as_str().expect("workflow job name is a string");
                deadlocks.push(format!(
                    "{name} job `{job_name}` calls {called} on {shared:?}"
                ));
            }
        }
    }

    assert!(
        deadlocks.is_empty(),
        "a called workflow cannot start while its caller holds the same concurrency group: {deadlocks:?}"
    );
}

#[test]
fn independent_roles_and_branches_do_not_share_admission() {
    for (name, roles) in [
        ("ci.yml", &["lanes", "deep", "quality"][..]),
        ("dispatch.yml", &["gate", "deep", "mutants", "quality"][..]),
    ] {
        let workflow = github_workflow(name);
        let group = mapping_field(workflow_concurrency(&workflow), "group")
            .as_str()
            .expect("workflow concurrency names a group");
        assert!(group.contains("github.ref"), "{name}: {group}");
        let jobs = workflow_jobs(&workflow);
        for role in roles {
            let job = workflow_job(jobs, role);
            assert!(
                !job.contains_key("concurrency"),
                "{name}/{role}: runner capacity owns admission, not a fan-out lock"
            );
        }
    }
    for name in ["run.yml", "lane.yml"] {
        let workflow = github_workflow(name);
        assert!(workflow.get("concurrency").is_none(), "{name}");
        for (name, job) in workflow_jobs(&workflow) {
            assert!(job.get("concurrency").is_none(), "{name:?}");
        }
    }
}

// The three lanes are separate so a red one names which playback path broke,
// and each pins the standalone backend: one gate runs one backend, and a second
// axis doubles the runner's bill. The instrumented backend is no longer offered
// from a run dialog - the catalog carries no per-run knobs - and an
// investigation sets `KITHARA_RTSAN_BACKEND` for itself.
#[test]
fn standalone_rtsan_is_fail_closed_before_expanding_every_lane() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("the catalog is a table");

    let mut artifacts = BTreeSet::new();
    for (name, recipe) in [
        ("deep-rtsan-fast", "rtsan"),
        ("deep-rtsan-file", "rtsan-file"),
        ("deep-rtsan-hls", "rtsan-hls"),
    ] {
        let lane = lanes[name].as_table().unwrap_or_else(|| panic!("{name}"));
        assert_eq!(lane["os"].as_str(), Some("linux"), "{name}");
        let steps = lane["steps"].as_array().expect("a lane has steps");
        assert_eq!(
            steps.len(),
            1,
            "{name} runs one backend, not a matrix of them"
        );
        let step = steps[0].as_table().expect("a step is a table");
        let args: Vec<&str> = step["args"]
            .as_array()
            .expect("a step has args")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(args, ["test", recipe], "{name}");
        assert_eq!(
            step["env"]["KITHARA_RTSAN_BACKEND"].as_str(),
            Some("standalone"),
            "{name}"
        );

        // A shared artifact name would have the three lanes overwrite each
        // other's evidence, and the report would describe one of them.
        let artifact = lane["artifact"]
            .as_table()
            .expect("a lane names its artifact");
        assert_eq!(
            artifact["path"].as_str(),
            Some("target/nextest/rtsan/junit.xml"),
            "{name}"
        );
        assert_eq!(artifact["when"].as_str(), Some("always"), "{name}");
        assert!(
            artifacts.insert(artifact["name"].as_str().expect("an artifact is named")),
            "{name} shares its artifact name with another RTSan lane"
        );
    }
}

#[test]
fn stress_workflow_is_a_thin_fork_adapter() {
    let text = github_workflow_text("stress.yml");
    for forbidden in [
        "python3",
        "sample_pressure",
        "write_manifest",
        "cargo run",
        "stress-run",
        "just tooling",
        "--test-threads",
        "--flash",
        "--diagnostics",
        "--no-block",
        "--dump-thread-backtrace",
        "--job-timeout-minutes",
        "--expected-filter",
        "--expected-count",
        "--expected-mode",
        "--expected-test-threads",
        "--expected-flash",
        "--expected-no-block",
        "--expected-dump-thread-backtrace",
        "--expected-job-timeout-minutes",
    ] {
        assert!(
            !text.contains(forbidden),
            "stress workflow contains portable implementation detail {forbidden:?}"
        );
    }

    let workflow: Value = serde_yaml_ng::from_str(&text).expect("stress workflow is valid YAML");
    assert_no_key(&workflow, "continue-on-error");
    let concurrency = workflow_concurrency(&workflow);
    // Standard selections supersede; custom filters get unique run IDs because
    // GitHub concurrency folds case but nextest expressions do not.
    assert_eq!(
        mapping_field(concurrency, "group").as_str(),
        Some(
            "stress-${{ github.repository }}-${{ github.ref }}-${{ inputs.revision }}-${{ inputs.filter != '' && github.run_id || '' }}-${{ inputs.count }}-${{ inputs.mode }}-${{ inputs.lane }}-${{ inputs.plan == '' && inputs.tier || fromJSON(inputs.plan || '{}').plan.request.parameters.stress.tier || '' }}"
        )
    );
    assert_eq!(
        mapping_field(concurrency, "cancel-in-progress").as_bool(),
        Some(true)
    );
    assert!(concurrency.get("queue").is_none());

    let root = workflow.as_mapping().expect("workflow is a mapping");
    let permissions = mapping_field(root, "permissions")
        .as_mapping()
        .expect("permissions are a mapping");
    assert_eq!(permissions.len(), 1);
    assert_eq!(
        mapping_field(permissions, "contents").as_str(),
        Some("read")
    );

    let jobs = workflow_jobs(&workflow);
    assert_eq!(
        workflow_job_names(jobs),
        BTreeSet::from([
            "authorize".to_owned(),
            "execute".to_owned(),
            "report".to_owned(),
        ])
    );
}

#[test]
fn stress_workflow_inputs_own_no_defaults() {
    let workflow = github_workflow("stress.yml");
    let root = workflow.as_mapping().expect("workflow is a mapping");
    let triggers = mapping_field(root, "on")
        .as_mapping()
        .expect("workflow triggers are a mapping");
    for trigger in ["workflow_call", "workflow_dispatch"] {
        let inputs = mapping_field(
            mapping_field(triggers, trigger)
                .as_mapping()
                .unwrap_or_else(|| panic!("{trigger} is a mapping")),
            "inputs",
        )
        .as_mapping()
        .expect("workflow inputs are a mapping");
        assert_eq!(
            inputs
                .keys()
                .map(|name| name.as_str().expect("input name is a string"))
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "count", "filter", "lane", "mode", "plan", "revision", "tier",
            ])
        );
        for name in [
            "count", "filter", "lane", "mode", "plan", "revision", "tier",
        ] {
            let input = mapping_field(inputs, name)
                .as_mapping()
                .unwrap_or_else(|| panic!("{trigger} input `{name}` is a mapping"));
            assert!(
                !input.contains_key("default"),
                "{trigger} input `{name}` must not own a workflow-local default"
            );
        }
    }
}

#[test]
fn stress_authorization_admits_only_the_owner_on_a_fork() {
    let workflow = github_workflow("stress.yml");
    let jobs = workflow_jobs(&workflow);
    let authorize = workflow_job(jobs, "authorize");
    assert_eq!(
        mapping_field(authorize, "runs-on").as_str(),
        Some("ubuntu-latest")
    );
    assert!(!authorize.contains_key("if"));
    let authorization = first_step(authorize);
    assert_eq!(mapping_field(authorization, "shell").as_str(), Some("bash"));
    let authorization_env = mapping_field(authorization, "env")
        .as_mapping()
        .expect("stress authorization environment is a mapping");
    assert_eq!(authorization_env.len(), 10);
    for (name, expected) in [
        ("ACTOR", "${{ github.actor }}"),
        ("COUNT", "${{ inputs.count || vars.KITHARA_STRESS_COUNT }}"),
        ("ENABLED", "${{ vars.KITHARA_STRESS_ENABLED }}"),
        ("IS_FORK", "${{ github.event.repository.fork }}"),
        ("MAX_COUNT", "${{ vars.KITHARA_STRESS_MAX_COUNT }}"),
        ("OWNER", "${{ github.repository_owner }}"),
        ("REVISION", "${{ inputs.revision || github.sha }}"),
        ("RUNNER_LABELS", "${{ vars.KITHARA_STRESS_RUNNER_LABELS }}"),
        ("SHARDS", "${{ vars.KITHARA_STRESS_SHARDS }}"),
        ("TRIGGERING_ACTOR", "${{ github.triggering_actor }}"),
    ] {
        assert_eq!(
            mapping_field(authorization_env, name).as_str(),
            Some(expected)
        );
    }
    let authorization_script = mapping_field(authorization, "run")
        .as_str()
        .expect("authorization is a script");
    for contract in [
        "[[ \"$ENABLED\" == true ]]",
        "[[ \"$IS_FORK\" == true ]]",
        "[[ \"$ACTOR\" == \"$OWNER\" ]]",
        "[[ \"$TRIGGERING_ACTOR\" == \"$OWNER\" ]]",
        "[[ \"$REVISION\" =~ ^[0-9a-fA-F]{40}$ ]]",
        "[[ \"$COUNT\" =~ ^[1-9][0-9]*$ ]]",
        "[[ \"$MAX_COUNT\" =~ ^[1-9][0-9]*$ ]]",
        "10#$COUNT <= 10#$MAX_COUNT",
        "\"self-hosted\", \"linux\", \"x64\", \"kithara-stress\"",
        "<<< \"$RUNNER_LABELS\"",
        "[[ \"$SHARDS\" =~ ^[1-3]$ ]]",
        "SHARDS=\"${SHARDS:-1}\"",
        "for ((shard = 0; shard < SHARDS; shard++))",
        "echo \"shards=$shards\"",
        ">> \"$GITHUB_OUTPUT\"",
    ] {
        assert!(
            authorization_script.contains(contract),
            "stress authorization omits {contract:?}"
        );
    }
    // One shard per runner that serves the run: the matrix and its
    // parallelism are what authorization says, never a count of its own.
    assert_eq!(mapping_field(authorization, "id").as_str(), Some("shards"));
    let outputs = mapping_field(authorize, "outputs")
        .as_mapping()
        .expect("authorization publishes the shard plan");
    assert_eq!(
        mapping_field(outputs, "shards").as_str(),
        Some("${{ steps.shards.outputs.shards }}")
    );
    assert_eq!(
        mapping_field(outputs, "shard-count").as_str(),
        Some("${{ steps.shards.outputs.shard-count }}")
    );
}

#[cfg(unix)]
#[test]
fn stress_shard_plan_preserves_the_fleet_ceiling() -> anyhow::Result<()> {
    let workflow = github_workflow("stress.yml");
    let authorization = first_step(workflow_job(workflow_jobs(&workflow), "authorize"));
    let script = mapping_field(authorization, "run")
        .as_str()
        .expect("authorization is a script");
    let shard_start = script
        .find("if [[ -n \"$SHARDS\" ]]; then")
        .expect("authorization contains the shard plan");
    let script = &script[shard_start..];
    let temp = tempfile::tempdir()?;
    let outputs = temp.path().join("outputs");
    for (shards, expected) in [
        ("", Some("shards=[0]\nshard-count=1\n")),
        ("1", Some("shards=[0]\nshard-count=1\n")),
        ("3", Some("shards=[0,1,2]\nshard-count=3\n")),
        ("4", None),
        ("0", None),
    ] {
        fs::write(&outputs, "")?;
        let output = Command::new("bash")
            .args(["-euo", "pipefail", "-c", script])
            .env("SHARDS", shards)
            .env("GITHUB_OUTPUT", &outputs)
            .output()?;
        if let Some(expected) = expected {
            assert!(output.status.success(), "{shards:?}: {output:?}");
            assert_eq!(fs::read_to_string(&outputs)?, expected);
        } else {
            assert_eq!(output.status.code(), Some(1), "{shards:?}: {output:?}");
            assert_eq!(fs::read_to_string(&outputs)?, "");
        }
    }
    Ok(())
}

#[test]
fn stress_execute_runs_the_portable_command_on_the_subject() {
    let workflow = github_workflow("stress.yml");
    let jobs = workflow_jobs(&workflow);
    let execute = workflow_job(jobs, "execute");
    assert_eq!(job_needs(execute), BTreeSet::from(["authorize".to_owned()]));
    let execute_guard = mapping_field(execute, "if")
        .as_str()
        .expect("execute guard is a string");
    for contract in [
        "github.event.repository.fork == true",
        "github.actor == github.repository_owner",
        "github.triggering_actor == github.repository_owner",
        "vars.KITHARA_STRESS_ENABLED == 'true'",
        "contains(fromJSON(vars.KITHARA_STRESS_RUNNER_LABELS), 'self-hosted')",
        "contains(fromJSON(vars.KITHARA_STRESS_RUNNER_LABELS), 'linux')",
        "contains(fromJSON(vars.KITHARA_STRESS_RUNNER_LABELS), 'x64')",
        "contains(fromJSON(vars.KITHARA_STRESS_RUNNER_LABELS), 'kithara-stress')",
    ] {
        assert!(
            execute_guard.contains(contract),
            "execute rerun guard omits {contract:?}"
        );
    }
    assert_eq!(
        mapping_field(execute, "runs-on").as_str(),
        Some("${{ fromJSON(vars.KITHARA_STRESS_RUNNER_LABELS) }}")
    );
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let configured_timeout = config["stress"]["workflow_job_timeout_minutes"]
        .as_integer()
        .and_then(|value| u64::try_from(value).ok())
        .expect("stress job timeout is configured");
    assert_eq!(
        mapping_field(execute, "timeout-minutes").as_u64(),
        Some(configured_timeout)
    );
    let strategy = mapping_field(execute, "strategy")
        .as_mapping()
        .expect("stress must shard independent checkouts");
    assert_eq!(
        mapping_field(strategy, "fail-fast").as_bool(),
        Some(false),
        "one failed shard must not cancel the other repetitions"
    );
    assert_eq!(
        mapping_field(strategy, "max-parallel").as_str(),
        Some("${{ fromJSON(needs.authorize.outputs.shard-count) }}")
    );
    let matrix = mapping_field(strategy, "matrix")
        .as_mapping()
        .expect("stress matrix is a mapping");
    assert_eq!(
        mapping_field(matrix, "shard").as_str(),
        Some("${{ fromJSON(needs.authorize.outputs.shards) }}")
    );
    assert_eq!(
        job_step_names(execute),
        BTreeSet::from([
            "Checkout controller".to_owned(),
            "Checkout subject".to_owned(),
            "Isolate stress subject".to_owned(),
            "Execute the stress run".to_owned(),
            "Upload the raw stress evidence".to_owned(),
            "Upload execution compiler-cache evidence".to_owned(),
        ])
    );

    assert_checkout(
        named_step(execute, "Checkout controller"),
        ".",
        "${{ job.workflow_repository }}",
        "${{ job.workflow_sha }}",
    );
    assert_checkout(
        named_step(execute, "Checkout subject"),
        "subject",
        "${{ github.repository }}",
        "${{ inputs.revision || github.sha }}",
    );

    assert!(
        step_position(execute, "Checkout subject")
            < step_position(execute, "Execute the stress run")
    );

    let run = named_step(execute, "Execute the stress run");
    assert_eq!(mapping_field(run, "working-directory").as_str(), Some("."));
    let stress_env = mapping_field(run, "env")
        .as_mapping()
        .expect("run environment is a mapping");
    for (key, value) in stress_env {
        let name = key
            .as_str()
            .unwrap_or_else(|| panic!("stress env key must be a string, got {key:?}"));
        let text = value.as_str().unwrap_or_else(|| {
            panic!("stress env {name} must be a string expression, got {value:?}")
        });
        assert!(
            !text.to_ascii_lowercase().contains("secrets"),
            "stress env {name} must not reference secrets: {text}"
        );
    }
    for (name, expected) in [
        ("CONTROLLER_SHA", "${{ job.workflow_sha }}"),
        ("COUNT", "${{ inputs.count || vars.KITHARA_STRESS_COUNT }}"),
        ("FILTER", "${{ inputs.filter }}"),
        ("LANE", "${{ inputs.lane }}"),
        ("MODE", "${{ inputs.mode }}"),
        ("SUBJECT_SHA", "${{ inputs.revision || github.sha }}"),
        ("SHARD_COUNT", "${{ needs.authorize.outputs.shard-count }}"),
        ("SHARD_INDEX", "${{ matrix.shard }}"),
        ("FROZEN_PLAN", "${{ inputs.plan != '' }}"),
        (
            "TIER",
            "${{ inputs.plan == '' && inputs.tier || fromJSON(inputs.plan || '{}').plan.request.parameters.stress.tier || '' }}",
        ),
    ] {
        assert_eq!(mapping_field(stress_env, name).as_str(), Some(expected));
    }
    assert_timeout_override_vars(stress_env, "stress.yml::execute::Execute the stress run");
    let execute_script = mapping_field(run, "run")
        .as_str()
        .expect("run command is a script")
        .trim();
    assert_eq!(execute_script, STRESS_EXECUTE_COMMAND);
    assert_eq!(execute_script.matches("just ci stress").count(), 1);

    let raw_upload = named_step(execute, "Upload the raw stress evidence");
    assert_uploads(raw_upload, &[STRESS_RAW_DIR]);
    let raw_upload_inputs = mapping_field(raw_upload, "with")
        .as_mapping()
        .expect("raw upload inputs are a mapping");
    assert_eq!(
        mapping_field(raw_upload_inputs, "name").as_str(),
        Some("stress-raw-${{ github.run_id }}-${{ github.run_attempt }}-shard-${{ matrix.shard }}")
    );
    assert_eq!(
        mapping_field(raw_upload_inputs, "retention-days").as_u64(),
        Some(14)
    );
    assert_eq!(
        mapping_field(raw_upload_inputs, "if-no-files-found").as_str(),
        Some("error")
    );
}

#[test]
fn stress_subject_is_isolated_and_shard_cache_evidence_is_retained() {
    let workflow = github_workflow("stress.yml");
    let execute = workflow_job(workflow_jobs(&workflow), "execute");
    let isolate = named_step(execute, "Isolate stress subject");
    assert!(
        step_position(execute, "Checkout subject")
            < step_position(execute, "Isolate stress subject")
    );
    assert!(
        step_position(execute, "Isolate stress subject")
            < step_position(execute, "Execute the stress run")
    );
    assert_eq!(
        isolate["run"].as_str().unwrap().trim(),
        "mkdir \"$RUNNER_TEMP/kithara-stress\"\nmv \"$GITHUB_WORKSPACE/subject\" \"$RUNNER_TEMP/kithara-stress/subject\""
    );
    let upload = named_step(execute, "Upload execution compiler-cache evidence");
    assert!(upload["if"].as_str().unwrap().contains("always()"));
    assert!(upload["if"].as_str().unwrap().contains("hashFiles("));
    assert_eq!(
        upload["with"]["name"].as_str(),
        Some(
            "compiler-cache-stress-execute-${{ github.run_id }}-${{ github.run_attempt }}-shard-${{ matrix.shard }}"
        )
    );
    assert_eq!(
        upload["with"]["path"].as_str(),
        Some(".ci-artifacts/cache/github-${{ github.run_id }}-${{ github.run_attempt }}-*.json")
    );
}

#[test]
fn stress_report_verifies_and_publishes_the_raw_evidence() {
    let workflow = github_workflow("stress.yml");
    let jobs = workflow_jobs(&workflow);
    let report = workflow_job(jobs, "report");
    assert_eq!(job_needs(report), BTreeSet::from(["execute".to_owned()]));
    assert_eq!(
        mapping_field(report, "runs-on"),
        &serde_yaml_ng::to_value(["self-hosted", "linux", "x64", "kithara-report"])
            .expect("report runner labels"),
    );
    assert_eq!(
        mapping_field(report, "if").as_str(),
        Some("${{ always() && needs.execute.result != 'skipped' }}")
    );
    assert_eq!(
        job_step_names(report),
        BTreeSet::from([
            "Add the stress summary".to_owned(),
            "Checkout controller".to_owned(),
            "Download every shard's evidence".to_owned(),
            "Upload report compiler-cache evidence".to_owned(),
            "Upload the stress evidence".to_owned(),
            "Verify and render the stress evidence".to_owned(),
        ])
    );

    assert_checkout(
        named_step(report, "Checkout controller"),
        ".",
        "${{ job.workflow_repository }}",
        "${{ job.workflow_sha }}",
    );
    let download = named_step(report, "Download every shard's evidence");
    assert_always(download);
    assert_action_repository(download, "actions/download-artifact");
    let inputs = mapping_field(download, "with")
        .as_mapping()
        .expect("artifact download inputs are a mapping");
    assert_eq!(
        mapping_field(inputs, "pattern").as_str(),
        Some("stress-raw-${{ github.run_id }}-${{ github.run_attempt }}-shard-*")
    );
    // The report runner keeps its workspace between jobs; `runner.temp` is
    // emptied before each one, so only this run's shards reach the verifier.
    assert_eq!(mapping_field(inputs, "path").as_str(), Some(STRESS_RAW_DIR));
    // A single matching artifact is extracted straight into `path`, several
    // into one directory each; merging keeps the layout the same for any
    // shard count, and each shard's `shard-<index>` root keeps them apart.
    assert_eq!(
        mapping_field(inputs, "merge-multiple").as_bool(),
        Some(true)
    );

    let cache_upload = named_step(report, "Upload report compiler-cache evidence");
    assert_action_repository(cache_upload, "actions/upload-artifact");
    assert_eq!(
        mapping_field(cache_upload, "if").as_str(),
        Some(
            "${{ always() && hashFiles(format('.ci-artifacts/cache/github-{0}-{1}-*.json', github.run_id, github.run_attempt)) != '' }}"
        ),
    );
    let cache_inputs = mapping_field(cache_upload, "with")
        .as_mapping()
        .expect("compiler-cache evidence inputs");
    assert_eq!(
        mapping_field(cache_inputs, "path").as_str(),
        Some(".ci-artifacts/cache/github-${{ github.run_id }}-${{ github.run_attempt }}-*.json"),
    );

    let verifier = named_step(report, "Verify and render the stress evidence");
    assert_always(verifier);
    assert_eq!(
        mapping_field(verifier, "working-directory").as_str(),
        Some(".")
    );
    let verifier_env = mapping_field(verifier, "env")
        .as_mapping()
        .expect("verifier environment is a mapping");
    assert_eq!(verifier_env.len(), 9);
    for (name, expected) in [
        ("CONTROLLER_SHA", "${{ job.workflow_sha }}"),
        ("COUNT", "${{ inputs.count || vars.KITHARA_STRESS_COUNT }}"),
        ("EXECUTE_RESULT", "${{ needs.execute.result }}"),
        ("FILTER", "${{ inputs.filter }}"),
        ("LANE", "${{ inputs.lane }}"),
        ("MODE", "${{ inputs.mode }}"),
        ("SUBJECT_SHA", "${{ inputs.revision || github.sha }}"),
        ("FROZEN_PLAN", "${{ inputs.plan != '' }}"),
        (
            "TIER",
            "${{ inputs.plan == '' && inputs.tier || fromJSON(inputs.plan || '{}').plan.request.parameters.stress.tier || '' }}",
        ),
    ] {
        assert_eq!(mapping_field(verifier_env, name).as_str(), Some(expected));
    }
    let report_script = mapping_field(verifier, "run")
        .as_str()
        .expect("report command is a script")
        .trim();
    assert_eq!(report_script, STRESS_REPORT_COMMAND);
    assert_eq!(report_script.matches("just ci stress-report").count(), 1);

    let summary = named_step(report, "Add the stress summary");
    assert_always(summary);
    let summary_script = mapping_field(summary, "run")
        .as_str()
        .expect("summary command is a string");
    assert!(summary_script.contains("[[ -s \"$RUNNER_TEMP/kithara-stress/stress-report.md\" ]]"));
    assert!(summary_script.contains(
        "cat \"$RUNNER_TEMP/kithara-stress/stress-report.md\" >> \"$GITHUB_STEP_SUMMARY\""
    ));

    let evidence_upload = named_step(report, "Upload the stress evidence");
    assert_uploads(
        evidence_upload,
        &[
            STRESS_RAW_DIR,
            "${{ runner.temp }}/kithara-stress/stress-report.md",
        ],
    );
    assert_eq!(
        mapping_field(
            mapping_field(evidence_upload, "with")
                .as_mapping()
                .expect("evidence upload inputs are a mapping"),
            "retention-days",
        )
        .as_u64(),
        Some(14)
    );
}

#[test]
fn stress_dispatch_keeps_its_tiers_and_admission_guards() {
    let workflow = github_workflow("dispatch.yml");
    let stress = workflow_job(workflow_jobs(&workflow), "stress");
    assert_eq!(
        mapping_field(stress, "uses").as_str(),
        Some("./.github/workflows/stress.yml")
    );
    let condition = mapping_field(stress, "if")
        .as_str()
        .expect("scheduled stress condition is a string");
    for contract in [
        "vars.KITHARA_STRESS_ENABLED == 'true'",
        "vars.KITHARA_STRESS_RUNNER_LABELS != ''",
        "(inputs.only || '') == ''",
    ] {
        assert!(
            condition.contains(contract),
            "scheduled stress omits `{contract}`"
        );
    }
    let cadence = dispatch_cadence(&workflow);
    let with = mapping_field(stress, "with")
        .as_mapping()
        .expect("scheduled stress names its tier");
    let legacy = cadence.trim_start_matches("${{ ").trim_end_matches(" }}");
    let frozen = format!(
        "${{{{ needs.verify-plan.outputs.plan == '' && ({legacy}) || fromJSON(needs.verify-plan.outputs.plan || '{{}}').plan.request.parameters.stress.tier || '' }}}}"
    );
    assert_eq!(mapping_field(with, "tier").as_str(), Some(frozen.as_str()));

    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let tiers = config["stress"]["tiers"]
        .as_table()
        .expect("stress tiers are configured");
    for kind in dispatch_kinds(&workflow) {
        assert!(
            tiers.contains_key(kind),
            "cadence `{kind}` has no stress tier"
        );
    }
}

#[cfg(unix)]
#[test]
fn stress_dispatch_omits_only_scheduled_nightly() -> anyhow::Result<()> {
    let workflow = github_workflow("dispatch.yml");
    let stress = workflow_job(workflow_jobs(&workflow), "stress");
    let condition = mapping_field(stress, "if")
        .as_str()
        .expect("stress admission is an expression");
    let cadence = dispatch_cadence(&workflow);
    let mut cases = Vec::new();
    for (cron, kind) in dispatch_crons(&workflow)
        .into_iter()
        .zip(dispatch_kinds(&workflow))
    {
        for event in ["schedule", "workflow_dispatch"] {
            for (enabled, labels, only, eligible) in [
                ("true", "[\"kithara-stress\"]", "", true),
                ("false", "[\"kithara-stress\"]", "", false),
                ("true", "", "", false),
                ("true", "[\"kithara-stress\"]", "gate-test", false),
            ] {
                cases.push(serde_json::json!({
                    "context": {
                        "needs.verify-plan.outputs.plan": "",
                        "github.event_name": event,
                        "github.event.schedule": if event == "schedule" { cron } else { "" },
                        "inputs.kind": if event == "schedule" { "" } else { kind },
                        "inputs.only": only,
                        "vars.KITHARA_STRESS_ENABLED": enabled,
                        "vars.KITHARA_STRESS_RUNNER_LABELS": labels,
                    },
                    "tier": kind,
                    "admitted": eligible && (event != "schedule" || kind != "nightly"),
                }));
            }
        }
    }
    let output = Command::new("python3")
        .args([
            "-c",
            r#"import json
import os

for case in json.loads(os.environ["CASES"]):
    def evaluate(expression):
        for name, value in case["context"].items():
            expression = expression.replace(name, repr(value))
        expression = expression.replace("&&", " and ").replace("||", " or ")
        return eval(expression, {"__builtins__": {}})

    assert evaluate(os.environ["CADENCE"]) == case["tier"], case
    assert bool(evaluate(os.environ["CONDITION"])) == case["admitted"], case
"#,
        ])
        .env("CONDITION", condition)
        .env("CADENCE", cadence_expression(&cadence))
        .env("CASES", serde_json::to_string(&cases)?)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

/// The crons `dispatch.yml` is scheduled by, in declaration order.
fn dispatch_crons(workflow: &Value) -> Vec<&str> {
    let triggers = mapping_field(workflow.as_mapping().expect("workflow is a mapping"), "on")
        .as_mapping()
        .expect("on is a mapping");
    mapping_field(triggers, "schedule")
        .as_sequence()
        .expect("schedule is a sequence")
        .iter()
        .map(|entry| {
            mapping_field(
                entry.as_mapping().expect("a schedule entry is a mapping"),
                "cron",
            )
            .as_str()
            .expect("a cron is a string")
        })
        .collect()
}

/// How every dispatched job resolves its cadence: the input when started by
/// hand, otherwise which of the crons fired.
fn dispatch_cadence(workflow: &Value) -> String {
    let [_, weekly, monthly] = dispatch_crons(workflow)[..] else {
        panic!("one cron per cadence");
    };
    format!(
        "${{{{ inputs.kind || (github.event.schedule == '{weekly}' && 'weekly' || \
         github.event.schedule == '{monthly}' && 'monthly' || 'nightly') }}}}"
    )
}

/// The cadence as a job condition reads it, without the `${{ }}` wrapper.
fn cadence_expression(cadence: &str) -> &str {
    cadence.trim_start_matches("${{ ").trim_end_matches(" }}")
}

/// The cadences the dispatcher can be started with by hand.
fn dispatch_kinds(workflow: &Value) -> Vec<&str> {
    let triggers = mapping_field(workflow.as_mapping().expect("workflow is a mapping"), "on")
        .as_mapping()
        .expect("on is a mapping");
    let inputs = mapping_field(
        mapping_field(triggers, "workflow_dispatch")
            .as_mapping()
            .expect("workflow_dispatch is a mapping"),
        "inputs",
    )
    .as_mapping()
    .expect("dispatch inputs are a mapping");
    let kind = mapping_field(inputs, "kind")
        .as_mapping()
        .expect("kind is a mapping");
    assert_eq!(mapping_field(kind, "type").as_str(), Some("choice"));
    mapping_field(kind, "options")
        .as_sequence()
        .expect("kind options are a sequence")
        .iter()
        .map(|option| option.as_str().expect("an option is a string"))
        .collect()
}

/// Eleven crons fired the same workflow so one job ran and ten skipped. The
/// collector then reported on each nearly-empty run. What a night runs depends
/// on the lanes, not which cron fired. One cron per cadence now passes the
/// cadence as an input.
#[test]
fn the_dispatcher_has_one_cron_per_cadence() {
    let workflow = github_workflow("dispatch.yml");
    let root = workflow.as_mapping().expect("workflow is a mapping");
    let triggers = mapping_field(root, "on")
        .as_mapping()
        .expect("on is a mapping");

    let crons = dispatch_crons(&workflow);
    let [nightly, weekly, monthly] = crons.as_slice() else {
        panic!("one cron per cadence, a night, a week and a month: {crons:?}");
    };
    let fields = |cron: &str| {
        cron.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let (weekly_fields, monthly_fields) = (fields(weekly), fields(monthly));
    assert!(
        nightly.ends_with(" * * *")
            && weekly_fields[2] == "*"
            && weekly_fields[4] != "*"
            && monthly_fields[2] != "*"
            && monthly_fields[3] == "*"
            && monthly_fields[4] == "*",
        "the crons fire every day, on one day of the week, and on one day of the month: \
         {crons:?}"
    );
    // GitHub starts a schedule late when load peaks, and it peaks at the top
    // of every hour: a night declared for 01:00 started between 06:02 and
    // 07:11, inside the morning's pushes it was scheduled to stay out of.
    for cron in &crons {
        assert_ne!(
            cron.split_whitespace().next(),
            Some("0"),
            "cron `{cron}` fires at the top of the hour"
        );
    }

    // Started by hand, the cadence is chosen rather than inferred, and `only`
    // is how one lane runs on its own instead of a role's whole selection.
    let inputs = mapping_field(
        mapping_field(triggers, "workflow_dispatch")
            .as_mapping()
            .expect("workflow_dispatch is a mapping"),
        "inputs",
    )
    .as_mapping()
    .expect("dispatch inputs are a mapping");
    assert_eq!(dispatch_kinds(&workflow), ["nightly", "weekly", "monthly"]);
    assert!(inputs.contains_key("only"), "one lane runs on its own");

    // Every role reaches the fleet through the one fan-out, and none of them
    // reads the weekly cron differently from the others: a cadence resolved
    // two ways is a night that half-runs.
    let jobs = workflow_jobs(&workflow);
    let cadence = dispatch_cadence(&workflow);
    let cadence = cadence.as_str();
    for role in ["gate", "platforms", "deep", "quality"] {
        let job = workflow_job(jobs, role);
        assert_eq!(
            mapping_field(job, "uses").as_str(),
            Some("./.github/workflows/run.yml"),
            "role `{role}` runs through the fan-out"
        );
        let with = mapping_field(job, "with")
            .as_mapping()
            .expect("a role call passes inputs");
        assert_eq!(mapping_field(with, "role").as_str(), Some(role));
        assert_eq!(mapping_field(with, "kind").as_str(), Some(cadence));
        assert_eq!(
            mapping_field(with, "only").as_str(),
            Some("${{ inputs.only || '' }}")
        );
    }

    // The workflows a night runs beside the fan-out admit themselves by that
    // same cadence. Written as `inputs.kind || 'nightly'`, a scheduled run
    // carries no input and each of them called itself nightly whichever cron
    // fired: the Saturday run then drove the fan-out weekly and these four
    // nightly, and a week's run also spent the fleet's hours on the repeated
    // run that is declared nightly-only.
    let cadence_expression = cadence_expression(cadence);
    for name in ["windows", "ui"] {
        let condition = mapping_field(workflow_job(jobs, name), "if")
            .as_str()
            .expect("a nightly-only workflow states the cadence it runs in");
        assert!(
            condition.contains(&format!("({cadence_expression}) == 'nightly'")),
            "job `{name}` resolves its cadence without reading the cron: {condition}"
        );
    }

    // A month is the stress tier's cadence alone: the fan-out has no monthly
    // selection, and the night and the week already run every other job.
    for name in workflow_job_names(jobs) {
        if name == "stress" || name == "verify-plan" {
            continue;
        }
        let condition = mapping_field(workflow_job(jobs, &name), "if")
            .as_str()
            .expect("every dispatched job states when it runs");
        assert!(
            condition.contains(&format!("({cadence_expression}) == 'nightly'"))
                || condition.contains(&format!("({cadence_expression}) != 'monthly'")),
            "job `{name}` runs in a month: {condition}"
        );
    }

    // A copy of the repository without the runners spends a scheduled run
    // doing nothing, rather than a machine's night doing nothing.
    for name in workflow_job_names(jobs) {
        if name == "verify-plan" {
            continue;
        }
        let job = workflow_job(jobs, &name);
        let condition = mapping_field(job, "if")
            .as_str()
            .expect("every dispatched job names the pool it needs");
        assert!(
            condition.contains("RUNNER_LABELS != ''") || condition.contains("STRESS_ENABLED"),
            "job `{name}` starts without checking that a pool serves it"
        );
    }
}

/// The dispatcher had no concurrency group, so nothing superseded older runs.
/// Pushing to a branch queued one full night per push behind the last.
/// Restarting the same branch, cadence, and selection supersedes the prior
/// run. A different selection or cadence keeps its own run.
#[test]
fn a_newer_dispatch_of_one_selection_supersedes_the_older() {
    let workflow = github_workflow("dispatch.yml");
    let concurrency = workflow_concurrency(&workflow);
    let group = mapping_field(concurrency, "group")
        .as_str()
        .expect("the dispatch group is a string");
    let cadence = dispatch_cadence(&workflow);
    for part in [
        "github.ref",
        cadence_expression(&cadence),
        "inputs.only",
        "inputs.narrow",
        "inputs.mutants",
    ] {
        assert!(
            group.contains(part),
            "the dispatch group omits `{part}`: {group}"
        );
    }
    assert!(group.ends_with("${{ (inputs.bench_preflight || '') != '' && '-preflight' || '' }}"));
    assert_eq!(
        mapping_field(concurrency, "cancel-in-progress").as_str(),
        Some("${{ (inputs.bench_preflight || '') == '' }}")
    );
}

#[test]
fn stress_profile_records_failures_with_a_dump_aware_outer_backstop() {
    let root = workspace_root();
    let nextest: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/nextest.toml")).expect("nextest config is readable"),
    )
    .expect("nextest config is valid TOML");
    let stress = nextest["profile"]["stress"]
        .as_table()
        .expect("stress profile is a table");

    assert!(!stress.contains_key("retries"));
    assert_eq!(stress["fail-fast"].as_bool(), Some(false));
    let timeout = stress["slow-timeout"]
        .as_table()
        .expect("stress timeout is a table");
    let period = timeout["period"]
        .as_str()
        .and_then(|period| period.strip_suffix('s'))
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .expect("stress timeout period is seconds");
    let terminate_after = timeout["terminate-after"]
        .as_integer()
        .and_then(|count| u64::try_from(count).ok())
        .expect("stress termination count is positive");
    let outer = period * terminate_after;
    let prekill = configured_stress_prekill_secs(&root);
    assert!(outer >= prekill + 30);

    let junit = stress["junit"].as_table().expect("stress JUnit is a table");
    assert_eq!(junit["path"].as_str(), Some("junit.xml"));
    assert_eq!(junit["store-failure-output"].as_bool(), Some(true));
}

struct TimeoutObservation {
    expression: Expr,
    is_ignored: bool,
    allows_network: bool,
}

#[derive(Clone, Copy)]
struct ObservationContext {
    is_ignored: bool,
    allows_network: bool,
}

struct ObservationSink<'a> {
    path: &'a Path,
    observations: &'a mut Vec<TimeoutObservation>,
    problems: &'a mut Vec<String>,
}

impl ObservationSink<'_> {
    fn push(&mut self, expression: Expr, context: ObservationContext) {
        self.observations.push(TimeoutObservation {
            expression,
            is_ignored: context.is_ignored,
            allows_network: context.allows_network,
        });
    }
}

#[cfg(test)]
fn budget_seconds(expression: &Expr, path: &Path) -> Option<u64> {
    budget_seconds_in(expression, path, false, false)
}

fn budget_seconds_for(observation: &TimeoutObservation, path: &Path) -> Option<u64> {
    budget_seconds_in(
        &observation.expression,
        path,
        observation.is_ignored,
        observation.allows_network,
    )
}

fn budget_seconds_in(
    expression: &Expr,
    path: &Path,
    is_ignored: bool,
    allows_network: bool,
) -> Option<u64> {
    if matches!(expression, Expr::Path(path) if path.path.is_ident("Network"))
        && !is_ignored
        && !allows_network
        && !live_or_hand_run_target(path)
    {
        return None;
    }
    named_budget_seconds(expression)
}

fn live_or_hand_run_target(path: &Path) -> bool {
    if file_requires_webcodecs_feature(path) {
        return true;
    }
    let Some((manifest_dir, manifest)) = find_crate_manifest(path) else {
        return false;
    };
    let Ok(relative) = path.strip_prefix(&manifest_dir) else {
        return false;
    };
    manifest_allows_network(&manifest_dir, &manifest, relative, path)
}

fn find_crate_manifest(path: &Path) -> Option<(PathBuf, toml::Value)> {
    let mut directory = path.parent().map(Path::to_path_buf)?;
    loop {
        let manifest_path = directory.join("Cargo.toml");
        if manifest_path.is_file() {
            let source = fs::read_to_string(manifest_path).ok()?;
            let manifest = toml::from_str::<toml::Value>(&source).ok()?;
            return Some((directory, manifest));
        }
        if !directory.pop() {
            return None;
        }
    }
}

fn manifest_allows_network(
    manifest_dir: &Path,
    manifest: &toml::Value,
    relative: &Path,
    path: &Path,
) -> bool {
    let wanted = normalize_path(path);
    let has_network_test = manifest
        .get("test")
        .and_then(toml::Value::as_array)
        .is_some_and(|targets| {
            targets.iter().any(|target| {
                is_network_test_target(target)
                    && target_file_path(target).is_some_and(|target_rel| {
                        target_rel == relative
                            || file_reaches_submodule(
                                &manifest_dir.join(target_rel),
                                None,
                                true,
                                &wanted,
                            )
                    })
            })
        });
    if has_network_test {
        return true;
    }
    let lib_root = manifest_dir.join("src/lib.rs");
    lib_root.is_file() && file_reaches_submodule(&lib_root, Some("webcodecs"), false, &wanted)
}

fn is_network_test_target(target: &toml::Value) -> bool {
    target
        .get("required-features")
        .and_then(toml::Value::as_array)
        .is_some_and(|features| {
            features
                .iter()
                .any(|feature| matches!(feature.as_str(), Some("network" | "network-manual")))
        })
}

fn target_file_path(target: &toml::Value) -> Option<PathBuf> {
    if let Some(path) = target.get("path").and_then(toml::Value::as_str) {
        return Some(PathBuf::from(path));
    }
    let name = target.get("name").and_then(toml::Value::as_str)?;
    Some(PathBuf::from(format!("tests/{name}.rs")))
}

struct SubmoduleSearch<'a> {
    feature_gate: Option<&'a str>,
    wanted: &'a Path,
    visited: BTreeSet<PathBuf>,
}

fn file_reaches_submodule(
    root_file: &Path,
    feature_gate: Option<&str>,
    gate_active: bool,
    wanted: &Path,
) -> bool {
    let mut search = SubmoduleSearch {
        feature_gate,
        wanted,
        visited: BTreeSet::new(),
    };
    module_reaches_file(&mut search, root_file, true, gate_active)
}

fn module_reaches_file(
    search: &mut SubmoduleSearch<'_>,
    module_file: &Path,
    is_crate_root: bool,
    gate_active: bool,
) -> bool {
    let normalized = normalize_path(module_file);
    if !search.visited.insert(normalized.clone()) {
        return false;
    }
    let Ok(source) = fs::read_to_string(module_file) else {
        return false;
    };
    let Ok(file) = syn::parse_file(&source) else {
        return false;
    };
    let file_gated = gate_active
        || search
            .feature_gate
            .is_some_and(|feature| attrs_gate_feature(&file.attrs, feature));
    if file_gated && normalized == search.wanted {
        return true;
    }
    let default_dir = submodule_dir(module_file, is_crate_root);
    let Some(file_dir) = module_file.parent() else {
        return false;
    };
    items_reach_file(
        search,
        &file.items,
        default_dir.as_deref(),
        file_dir,
        file_gated,
    )
}

fn items_reach_file(
    search: &mut SubmoduleSearch<'_>,
    items: &[Item],
    mod_dir: Option<&Path>,
    file_dir: &Path,
    gate_active: bool,
) -> bool {
    for item in items {
        let Item::Mod(item_mod) = item else {
            continue;
        };
        let item_gated = gate_active
            || search
                .feature_gate
                .is_some_and(|feature| attrs_gate_feature(&item_mod.attrs, feature));
        if let Some((_, inline_items)) = &item_mod.content {
            let nested_dir = mod_dir.map(|dir| dir.join(item_mod.ident.to_string()));
            if items_reach_file(
                search,
                inline_items,
                nested_dir.as_deref(),
                file_dir,
                item_gated,
            ) {
                return true;
            }
            continue;
        }
        let candidates = resolve_submodule_candidates(item_mod, mod_dir, file_dir);
        if candidates
            .into_iter()
            .any(|candidate| module_reaches_file(search, &candidate, false, item_gated))
        {
            return true;
        }
    }
    false
}

fn submodule_dir(module_file: &Path, is_crate_root: bool) -> Option<PathBuf> {
    let parent = module_file.parent()?;
    if is_crate_root || module_file.file_name() == Some(OsStr::new("mod.rs")) {
        return Some(parent.to_path_buf());
    }
    let stem = module_file.file_stem()?;
    Some(parent.join(stem))
}

fn resolve_submodule_candidates(
    item_mod: &ItemMod,
    mod_dir: Option<&Path>,
    file_dir: &Path,
) -> Vec<PathBuf> {
    if let Some(explicit) = explicit_mod_path(&item_mod.attrs) {
        return [mod_dir, Some(file_dir)]
            .into_iter()
            .flatten()
            .map(|base| base.join(&explicit))
            .filter(|candidate| candidate.is_file())
            .collect();
    }
    let Some(base) = mod_dir else {
        return Vec::new();
    };
    let name = item_mod.ident.to_string();
    [
        base.join(format!("{name}.rs")),
        base.join(name).join("mod.rs"),
    ]
    .into_iter()
    .filter(|candidate| candidate.is_file())
    .collect()
}

fn explicit_mod_path(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| {
        if !attr.path().is_ident("path") {
            return None;
        }
        let Meta::NameValue(nv) = &attr.meta else {
            return None;
        };
        let Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(lit),
            ..
        }) = &nv.value
        else {
            return None;
        };
        Some(lit.value())
    })
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn file_requires_webcodecs_feature(path: &Path) -> bool {
    let Ok(source) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(file) = syn::parse_file(&source) else {
        return false;
    };
    attrs_gate_feature(&file.attrs, "webcodecs")
}

fn attrs_gate_feature(attrs: &[Attribute], feature: &str) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|meta| meta_requires_feature(&meta, feature))
    })
}

fn meta_requires_feature(meta: &Meta, feature: &str) -> bool {
    match meta {
        Meta::NameValue(nv) if nv.path.is_ident("feature") => matches!(
            &nv.value,
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit),
                ..
            }) if lit.value() == feature
        ),
        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|items| {
                items
                    .iter()
                    .any(|item| meta_requires_feature(item, feature))
            }),
        Meta::List(list) if list.path.is_ident("any") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|item| meta_requires_feature(item, feature))
            }),
        _ => false,
    }
}

#[test]
fn stress_backstop_covers_every_kithara_test_timeout() {
    let root = workspace_root();
    let mut observed_max = 0_u64;
    let prekill = configured_stress_prekill_secs(&root);
    let mut excessive = Vec::new();
    let mut unsupported = Vec::new();
    let mut observed = 0_usize;
    for tree in ["crates", "tests"] {
        let pattern = root.join(tree).join("**/*.rs");
        let pattern = pattern.to_str().expect("source glob path is UTF-8");
        for path in glob::glob(pattern).expect("source glob is valid") {
            let path = path.expect("source path is readable");
            let source = fs::read_to_string(&path).expect("Rust source is readable");
            let file = match syn::parse_file(&source) {
                Ok(file) => file,
                Err(error) => {
                    unsupported.push(format!(
                        "{}: cannot parse Rust source: {error}",
                        path.display()
                    ));
                    continue;
                }
            };
            let mut observations = Vec::new();
            collect_file_timeouts(&file, &path, &mut observations, &mut unsupported);
            for observation in observations {
                observed = observed.saturating_add(1);
                let Some(seconds) = budget_seconds_for(&observation, &path) else {
                    unsupported.push(format!(
                        "{}: unsupported kithara test timeout expression",
                        path.display()
                    ));
                    continue;
                };
                observed_max = observed_max.max(seconds);
                if seconds.saturating_add(30) > prekill {
                    excessive.push(format!("{}: {seconds}s", path.display()));
                }
            }
        }
    }

    assert!(observed > 0, "no kithara test timeout attributes found");
    assert!(
        unsupported.is_empty(),
        "kithara test timeouts escaped the closed source audit: {unsupported:?}"
    );
    assert!(
        excessive.is_empty(),
        "declared test timeouts leave less than 30s before the configured pre-kill snapshot: {excessive:?}"
    );
    assert!(prekill >= observed_max + 30);
}

fn collect_file_timeouts(
    file: &syn::File,
    path: &Path,
    observations: &mut Vec<TimeoutObservation>,
    problems: &mut Vec<String>,
) {
    let mut visitor = TimeoutAuditVisitor {
        sink: ObservationSink {
            path,
            observations,
            problems,
        },
        current_fn_ignored: false,
        current_allows_network: attrs_gate_feature(&file.attrs, "webcodecs"),
    };
    visitor.visit_file(file);
}

struct TimeoutAuditVisitor<'a> {
    sink: ObservationSink<'a>,
    current_fn_ignored: bool,
    current_allows_network: bool,
}

impl TimeoutAuditVisitor<'_> {
    fn visit_fn_like<F>(&mut self, attrs: &[Attribute], visit_body: F)
    where
        F: FnOnce(&mut Self),
    {
        let previous_ignored = self.current_fn_ignored;
        let previous_allows = self.current_allows_network;
        self.current_fn_ignored = attrs.iter().any(is_ignore_attribute);
        self.current_allows_network = previous_allows || attrs_gate_feature(attrs, "webcodecs");
        let metas = attrs
            .iter()
            .map(|attr| attr.meta.clone())
            .collect::<Vec<_>>();
        collect_timeout_group(
            &metas,
            ObservationContext {
                is_ignored: self.current_fn_ignored,
                allows_network: self.current_allows_network,
            },
            &mut self.sink,
        );
        self.current_fn_ignored = false;
        visit_body(self);
        self.current_fn_ignored = previous_ignored;
        self.current_allows_network = previous_allows;
    }
}

impl<'ast> Visit<'ast> for TimeoutAuditVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        let previous_allows = self.current_allows_network;
        self.current_allows_network |= attrs_gate_feature(&node.attrs, "webcodecs");
        visit::visit_item_mod(self, node);
        self.current_allows_network = previous_allows;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        self.visit_fn_like(&node.attrs, |this| {
            visit::visit_signature(this, &node.sig);
            visit::visit_block(this, &node.block);
        });
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        self.visit_fn_like(&node.attrs, |this| {
            visit::visit_signature(this, &node.sig);
            visit::visit_block(this, &node.block);
        });
    }

    fn visit_trait_item_fn(&mut self, node: &'ast TraitItemFn) {
        self.visit_fn_like(&node.attrs, |this| {
            visit::visit_signature(this, &node.sig);
            if let Some(default) = &node.default {
                visit::visit_block(this, default);
            }
        });
    }

    fn visit_attribute(&mut self, node: &'ast Attribute) {
        let context = ObservationContext {
            is_ignored: self.current_fn_ignored,
            allows_network: self.current_allows_network,
        };
        collect_timeout_group(std::slice::from_ref(&node.meta), context, &mut self.sink);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        collect_token_stream_observations(
            &node.tokens,
            self.current_allows_network,
            &mut self.sink,
        );
    }
}

fn is_ignore_attribute(attr: &Attribute) -> bool {
    attr.path().is_ident("ignore")
}

#[cfg(test)]
fn collect_timeout_attributes(
    stream: &TokenStream,
    path: &Path,
    expressions: &mut Vec<Expr>,
    problems: &mut Vec<String>,
) {
    let mut observations = Vec::new();
    let mut sink = ObservationSink {
        path,
        observations: &mut observations,
        problems,
    };
    collect_token_stream_observations(stream, false, &mut sink);
    expressions.extend(observations.into_iter().map(|entry| entry.expression));
}

fn collect_token_stream_observations(
    stream: &TokenStream,
    allows_network: bool,
    sink: &mut ObservationSink<'_>,
) {
    let tokens = stream.clone().into_iter().collect::<Vec<_>>();
    let mut index = 0;
    while index < tokens.len() {
        if let Some((next_index, run_streams)) = take_outer_attribute_run(&tokens, index) {
            let run_metas = run_streams
                .iter()
                .filter_map(|attr_tokens| parse_timeout_meta(attr_tokens, sink))
                .collect::<Vec<_>>();
            let is_ignored = run_metas.iter().any(|meta| meta.path().is_ident("ignore"));
            let run_allows = allows_network
                || run_metas.iter().any(|meta| {
                    meta.path().is_ident("cfg")
                        && meta
                            .require_list()
                            .and_then(syn::MetaList::parse_args::<Meta>)
                            .is_ok_and(|inner| meta_requires_feature(&inner, "webcodecs"))
                });
            let context = ObservationContext {
                is_ignored,
                allows_network: run_allows,
            };
            collect_timeout_group(&run_metas, context, sink);
            index = next_index;
            continue;
        }
        if matches!(&tokens[index], TokenTree::Punct(punct) if punct.as_char() == '#')
            && matches!(tokens.get(index + 1), Some(TokenTree::Punct(punct)) if punct.as_char() == '!')
            && let Some(TokenTree::Group(group)) = tokens.get(index + 2)
            && group.delimiter() == Delimiter::Bracket
        {
            let context = ObservationContext {
                allows_network,
                is_ignored: false,
            };
            let attr_tokens = group.stream();
            collect_timeout_meta(&attr_tokens, context, sink);
            collect_token_stream_observations(&attr_tokens, allows_network, sink);
            index += 3;
            continue;
        }
        if let TokenTree::Group(group) = &tokens[index] {
            collect_token_stream_observations(&group.stream(), allows_network, sink);
        }
        index += 1;
    }
}

fn take_outer_attribute_run(
    tokens: &[TokenTree],
    mut index: usize,
) -> Option<(usize, Vec<TokenStream>)> {
    let mut streams = Vec::new();
    while let Some(TokenTree::Punct(punct)) = tokens.get(index)
        && punct.as_char() == '#'
        && let Some(TokenTree::Group(group)) = tokens.get(index + 1)
        && group.delimiter() == Delimiter::Bracket
    {
        streams.push(group.stream());
        index += 2;
    }
    (!streams.is_empty()).then_some((index, streams))
}

fn collect_timeout_meta(
    tokens: &TokenStream,
    context: ObservationContext,
    sink: &mut ObservationSink<'_>,
) {
    if let Some(meta) = parse_timeout_meta(tokens, sink) {
        collect_timeout_group(std::slice::from_ref(&meta), context, sink);
    }
}

fn parse_timeout_meta(tokens: &TokenStream, sink: &mut ObservationSink<'_>) -> Option<Meta> {
    let meta = match syn::parse2::<Meta>(tokens.clone()) {
        Ok(meta) => meta,
        Err(error) => {
            if starts_with_ident(tokens, "kithara")
                || starts_with_ident(tokens, "case")
                || starts_with_ident(tokens, "cfg_attr")
            {
                sink.problems.push(format!(
                    "{}: cannot parse timeout-bearing attribute: {error}",
                    sink.path.display()
                ));
            }
            return None;
        }
    };
    Some(meta)
}

fn collect_timeout_group(
    metas: &[Meta],
    context: ObservationContext,
    sink: &mut ObservationSink<'_>,
) {
    let mut attributes = Vec::new();
    for meta in metas {
        flatten_timeout_meta(meta, context, &mut attributes, sink);
    }
    let cases = attributes
        .iter()
        .filter(|(meta, _)| is_case_attr(meta.path()))
        .collect::<Vec<_>>();
    let has_tests = attributes
        .iter()
        .any(|(meta, _)| is_kithara_test(meta.path()));
    let unconditional_case = metas.iter().any(has_unconditional_case);
    for (meta, context) in &attributes {
        if is_case_attr(meta.path()) && has_tests {
            continue;
        }
        collect_parsed_timeout_meta(meta, *context, &cases, unconditional_case, sink);
        if let Meta::List(list) = meta
            && !is_kithara_test(meta.path())
            && !is_case_attr(meta.path())
        {
            collect_token_stream_observations(&list.tokens, context.allows_network, sink);
        }
    }
}

fn flatten_timeout_meta(
    meta: &Meta,
    context: ObservationContext,
    attributes: &mut Vec<(Meta, ObservationContext)>,
    sink: &mut ObservationSink<'_>,
) {
    if meta.path().is_ident("cfg_attr")
        && let Meta::List(list) = meta
    {
        let nested =
            match Punctuated::<Meta, Token![,]>::parse_terminated.parse2(list.tokens.clone()) {
                Ok(nested) => nested,
                Err(error) => {
                    sink.problems.push(format!(
                        "{}: cannot parse cfg_attr while auditing timeouts: {error}",
                        sink.path.display()
                    ));
                    return;
                }
            };
        let context = ObservationContext {
            allows_network: context.allows_network
                || nested
                    .first()
                    .is_some_and(|pred| meta_requires_feature(pred, "webcodecs")),
            ..context
        };
        for nested_meta in nested.iter().skip(1) {
            flatten_timeout_meta(nested_meta, context, attributes, sink);
        }
    } else {
        attributes.push((meta.clone(), context));
    }
}

fn has_unconditional_case(meta: &Meta) -> bool {
    is_case_attr(meta.path())
        || (meta.path().is_ident("cfg_attr")
            && meta
                .require_list()
                .and_then(|list| {
                    list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                })
                .is_ok_and(|nested| {
                    nested
                        .first()
                        .is_some_and(|pred| cfg_constant(pred) == Some(true))
                        && nested.iter().skip(1).any(has_unconditional_case)
                }))
}

fn collect_parsed_timeout_meta(
    meta: &Meta,
    context: ObservationContext,
    cases: &[&(Meta, ObservationContext)],
    unconditional_case: bool,
    sink: &mut ObservationSink<'_>,
) {
    if is_kithara_test(meta.path()) {
        match meta {
            Meta::Path(_) => collect_test_budgets(
                &TestArgs::default(),
                context,
                cases,
                unconditional_case,
                sink,
            ),
            Meta::List(list) => match syn::parse2::<TestArgs>(list.tokens.clone()) {
                Ok(args) => {
                    collect_test_budgets(&args, context, cases, unconditional_case, sink);
                }
                Err(error) => {
                    if let Some((patched, invalid_expr)) =
                        extract_timeout_with_replacement(&list.tokens, false)
                        && syn::parse2::<TestArgs>(patched).is_ok()
                    {
                        sink.push(invalid_expr, context);
                    } else {
                        sink.problems.push(format!(
                            "{}: cannot parse kithara test attribute: {error}",
                            sink.path.display()
                        ));
                    }
                }
            },
            Meta::NameValue(_) => {
                sink.problems.push(format!(
                    "{}: cannot parse kithara test attribute: expected list or path",
                    sink.path.display()
                ));
            }
        }
        return;
    }

    if is_case_attr(meta.path()) {
        collect_case_budget(meta, None, context, sink);
    }
}

fn collect_test_budgets(
    args: &TestArgs,
    context: ObservationContext,
    cases: &[&(Meta, ObservationContext)],
    unconditional_case: bool,
    sink: &mut ObservationSink<'_>,
) {
    if cases.is_empty() || !unconditional_case {
        record_timeout(args, context, sink);
    }
    for (meta, case_context) in cases {
        let context = ObservationContext {
            is_ignored: context.is_ignored || case_context.is_ignored,
            allows_network: context.allows_network || case_context.allows_network,
        };
        collect_case_budget(meta, Some(args), context, sink);
    }
}

fn record_timeout(args: &TestArgs, context: ObservationContext, sink: &mut ObservationSink<'_>) {
    let expression = args.timeout().as_ref().map_or_else(
        || syn::parse_quote!(Quick),
        |budget| syn::parse_quote!(#budget),
    );
    sink.push(expression, context);
}

fn collect_case_budget(
    meta: &Meta,
    inherited: Option<&TestArgs>,
    context: ObservationContext,
    sink: &mut ObservationSink<'_>,
) {
    if !matches!(meta, Meta::List(_)) {
        if let Some(args) = inherited {
            record_timeout(args, context, sink);
        }
        return;
    }
    if let Meta::List(list) = meta {
        match syn::parse2::<CaseArgs>(list.tokens.clone()) {
            Ok(args) => {
                if args.timeout().is_some() || inherited.is_some() {
                    let context = ObservationContext {
                        is_ignored: context.is_ignored
                            || args.ignore().as_ref().is_some_and(|(condition, _)| {
                                syn::parse2::<Meta>(condition.clone())
                                    .is_ok_and(|meta| cfg_constant(&meta) == Some(true))
                            }),
                        ..context
                    };
                    let mut effective = inherited.cloned().unwrap_or_default();
                    if let Some(budget) = args.timeout() {
                        effective.set_timeout(Some(budget.clone()));
                    }
                    record_timeout(&effective, context, sink);
                }
            }
            Err(error) => {
                if let Some((patched, invalid_expr)) =
                    extract_timeout_with_replacement(&list.tokens, true)
                    && syn::parse2::<CaseArgs>(patched).is_ok()
                {
                    sink.push(invalid_expr, context);
                } else {
                    sink.problems.push(format!(
                        "{}: cannot parse case attribute: {error}",
                        sink.path.display()
                    ));
                }
            }
        }
    }
}

fn cfg_constant(meta: &Meta) -> Option<bool> {
    let Meta::List(list) = meta else {
        return None;
    };
    let operands = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    if list.path.is_ident("all") || list.path.is_ident("any") {
        let identity = list.path.is_ident("all");
        let mut unknown = false;
        for operand in &operands {
            match cfg_constant(operand) {
                Some(value) if value != identity => return Some(value),
                None => unknown = true,
                _ => {}
            }
        }
        (!unknown).then_some(identity)
    } else if list.path.is_ident("not") && operands.len() == 1 {
        cfg_constant(operands.first()?).map(|value| !value)
    } else {
        None
    }
}

fn extract_timeout_with_replacement(
    tokens: &TokenStream,
    after_semicolon_only: bool,
) -> Option<(TokenStream, Expr)> {
    let trees = tokens.clone().into_iter().collect::<Vec<_>>();
    let mut index = 0;
    let mut in_options = !after_semicolon_only;
    while index < trees.len() {
        if after_semicolon_only
            && !in_options
            && matches!(&trees[index], TokenTree::Punct(punct) if punct.as_char() == ';')
        {
            in_options = true;
            index += 1;
            continue;
        }
        if in_options
            && matches!(&trees[index], TokenTree::Ident(ident) if ident == "timeout")
            && let Some(TokenTree::Group(group)) = trees.get(index + 1)
            && group.delimiter() == Delimiter::Parenthesis
        {
            let invalid_expr: Expr = syn::parse2(group.stream()).ok()?;
            let prefix = &trees[..index];
            let suffix = &trees[index + 2..];
            let patched = quote!(#(#prefix)* timeout(Quick) #(#suffix)*);
            return Some((patched, invalid_expr));
        }
        index += 1;
    }
    None
}

fn starts_with_ident(tokens: &TokenStream, expected: &str) -> bool {
    matches!(tokens.clone().into_iter().next(), Some(TokenTree::Ident(ident)) if ident == expected)
}

fn is_kithara_test(path: &syn::Path) -> bool {
    let mut segments = path.segments.iter();
    segments
        .next()
        .is_some_and(|segment| segment.ident == "kithara")
        && segments
            .next()
            .is_some_and(|segment| segment.ident == "test")
        && segments.next().is_none()
}

fn is_case_attr(path: &syn::Path) -> bool {
    let mut segments = path.segments.iter();
    segments
        .next()
        .is_some_and(|segment| segment.ident == "case")
        && segments.count() <= 1
}

#[test]
fn timeout_source_audit_reads_macro_rules_and_cfg_attr_tokens() {
    let source = r##"
        const TEXT: &str = "#[kithara::test(timeout(Duration::from_secs(999)))]";
        macro_rules! generated_test {
            () => {
                #[cfg_attr(unix, kithara::test(tokio, timeout(Duration::from_secs(5))))]
                async fn legacy() {}
                #[cfg_attr(unix, kithara::test(tokio, timeout(Long)))]
                async fn budgeted() {}
            };
        }
    "##;
    let tokens = source.parse::<TokenStream>().expect("fixture tokenizes");
    let mut expressions = Vec::new();
    let mut problems = Vec::new();
    collect_timeout_attributes(
        &tokens,
        Path::new("macro-fixture.rs"),
        &mut expressions,
        &mut problems,
    );

    assert!(
        problems.is_empty(),
        "unexpected audit problems: {problems:?}"
    );
    assert_eq!(expressions.len(), 2);
    assert_eq!(named_budget_seconds(&expressions[0]), None);
    assert_eq!(
        budget_seconds(&expressions[0], Path::new("macro-fixture.rs")),
        None,
        "a duration in a generated test must be rejected"
    );
    assert_eq!(named_budget_seconds(&expressions[1]), Some(30));
}

#[test]
fn timeout_source_audit_resolves_named_budgets_from_their_owner() {
    for (name, budget) in [
        ("Quick", TestBudget::Quick),
        ("Long", TestBudget::Long),
        ("Heavy", TestBudget::Heavy),
        ("Network", TestBudget::Network),
    ] {
        let expression = syn::parse_str(name).expect("budget identifier");
        assert_eq!(
            named_budget_seconds(&expression),
            Some(budget.timeout(false).as_secs()),
            "{name}"
        );
    }
    let unknown = syn::parse_str("UnknownBudget").expect("unknown identifier");
    assert_eq!(named_budget_seconds(&unknown), None);
}

#[test]
fn network_budget_requires_a_live_or_hand_run_target() {
    let root = tempfile::tempdir().expect("network target fixture");
    let target = root.path().join("tests/network.rs");
    fs::create_dir_all(target.parent().expect("test directory")).expect("create test directory");
    fs::write(&target, "fn case() {}").expect("test source");
    let manifest = root.path().join("Cargo.toml");
    let expression = syn::parse_str("Network").expect("network expression");

    fs::write(&manifest, "[[test]]\npath = \"tests/network.rs\"\n").expect("gate manifest");
    assert_eq!(
        budget_seconds(&expression, &target),
        None,
        "gate test must reject Network"
    );

    fs::write(
        &manifest,
        "[[test]]\npath = \"tests/network.rs\"\nrequired-features = [\"network-manual\"]\n",
    )
    .expect("manual manifest");
    assert_eq!(
        budget_seconds(&expression, &target),
        Some(600),
        "hand-run target must accept Network"
    );

    let sub = root.path().join("tests/sub.rs");
    let sibling = root.path().join("tests/undeclared.rs");
    fs::write(&target, "mod sub;\n").expect("network entry source");
    fs::write(&sub, "#[kithara::test(timeout(Network))]\nfn live() {}\n").expect("submodule");
    fs::write(
        &sibling,
        "#[kithara::test(timeout(Network))]\nfn stray() {}\n",
    )
    .expect("sibling");
    assert_eq!(
        budget_seconds(&expression, &sub),
        Some(600),
        "declared submodule of a network target must accept Network"
    );
    assert_eq!(
        budget_seconds(&expression, &sibling),
        None,
        "undeclared sibling beside a network target must reject Network"
    );

    fs::write(&manifest, "[[test]]\npath = \"tests/other.rs\"\n").expect("other manifest");
    assert_eq!(
        budget_seconds(&expression, &target),
        None,
        "a different test target must not inherit the classification"
    );

    fs::write(&manifest, "[[test]]\npath = \"tests/network.rs\"\n").expect("ignored manifest");
    for source in [
        "// #[ignore]\n#[kithara::test(timeout(Network))]\nfn case() {}",
        "#[ignore]\nfn ignored_sibling() {}\n#[kithara::test(timeout(Network))]\nfn case() {}",
    ] {
        fs::write(&target, source).expect("gate source");
        let parsed = syn::parse_file(source).expect("fixture file parses");
        let mut observations = Vec::new();
        let mut problems = Vec::new();
        collect_file_timeouts(&parsed, &target, &mut observations, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(observations.len(), 1);
        assert_eq!(
            budget_seconds_for(&observations[0], &target),
            None,
            "ignore text or a sibling cannot turn a gate target into a hand-run target"
        );
    }

    for source in [
        "#[ignore]\n#[kithara::test(timeout(Network))]\nfn case() {}",
        "#[kithara::test(timeout(Network))]\n#[ignore = \"manual\"]\nfn case() {}",
    ] {
        fs::write(&target, source).expect("ignored source");
        let parsed = syn::parse_file(source).expect("ignored fixture parses");
        let mut observations = Vec::new();
        let mut problems = Vec::new();
        collect_file_timeouts(&parsed, &target, &mut observations, &mut problems);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(observations.len(), 1);
        assert_eq!(
            budget_seconds_for(&observations[0], &target),
            Some(600),
            "ignored test function must accept Network"
        );
    }

    let webcodecs_test = root.path().join("tests/webcodecs_browser.rs");
    fs::write(
        &webcodecs_test,
        "#![cfg(all(target_arch = \"wasm32\", feature = \"webcodecs\"))]\n#[kithara::test(timeout(Network))]\nfn browser() {}\n",
    )
    .expect("webcodecs test source");
    assert_eq!(
        budget_seconds(&expression, &webcodecs_test),
        Some(600),
        "webcodecs-gated test file must accept Network"
    );

    let src_dir = root.path().join("src/webcodecs");
    fs::create_dir_all(&src_dir).expect("create webcodecs src dir");
    fs::write(
        root.path().join("src/lib.rs"),
        "#[cfg(all(target_arch = \"wasm32\", feature = \"webcodecs\"))]\nmod webcodecs;\n",
    )
    .expect("lib.rs source");
    fs::write(src_dir.join("mod.rs"), "mod host;\n").expect("webcodecs mod.rs");
    let host_rs = src_dir.join("host.rs");
    fs::write(
        &host_rs,
        "#[kithara::test(timeout(Network))]\nfn host() {}\n",
    )
    .expect("host.rs");
    assert_eq!(
        budget_seconds(&expression, &host_rs),
        Some(600),
        "submodule under webcodecs-gated module must accept Network"
    );
}

#[test]
fn case_timeout_source_audit_validates_case_options() {
    let source = r#"
        #[kithara::test]
        #[case::quick(1)]
        #[case::slow(2; timeout(Long), miri)]
        #[case::heavy(3; timeout(Heavy))]
        fn matrix(#[case] v: u8) {}
    "#;
    let parsed = syn::parse_file(source).expect("case matrix parses");
    let mut observations = Vec::new();
    let mut problems = Vec::new();
    collect_file_timeouts(
        &parsed,
        Path::new("cases.rs"),
        &mut observations,
        &mut problems,
    );
    assert!(problems.is_empty(), "{problems:?}");
    let budgets = observations
        .iter()
        .filter_map(|obs| named_budget_seconds(&obs.expression))
        .collect::<Vec<_>>();
    assert_eq!(
        budgets,
        [TestBudget::Quick, TestBudget::Long, TestBudget::Heavy]
            .map(|budget| budget.timeout(false).as_secs())
    );

    let bad_source = "#[kithara::test]\n#[case::bad(1; timeout(Duration::from_secs(5)))]\nfn bad(#[case] v: u8) {}";
    let bad_parsed = syn::parse_file(bad_source).expect("bad case parses");
    observations.clear();
    collect_file_timeouts(
        &bad_parsed,
        Path::new("bad_cases.rs"),
        &mut observations,
        &mut problems,
    );
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(observations.len(), 1);
    assert_eq!(
        budget_seconds_for(&observations[0], Path::new("bad_cases.rs")),
        None
    );
}

#[test]
fn case_network_budget_honors_only_its_own_ignore() {
    let source = r#"
        #[kithara::test]
        #[case::manual(1; timeout(Network), ignore(all(), "run manually"))]
        #[case::gate(2; timeout(Network))]
        #[case::active(3; timeout(Network), ignore(any(), "never ignored"))]
        #[case::conditional(4; timeout(Network), ignore(wasm, "manual on wasm"))]
        #[case::nested(5; timeout(Network), ignore(not(any()), "run manually"))]
        #[case::always(6; timeout(Network), ignore(any(wasm, all()), "run manually"))]
        #[case::never(7; timeout(Network), ignore(all(wasm, any()), "never ignored"))]
        fn matrix(#[case] v: u8) {}
    "#;
    let parsed = syn::parse_file(source).expect("case matrix parses");
    let path = Path::new("cases.rs");
    let mut observations = Vec::new();
    let mut problems = Vec::new();
    collect_file_timeouts(&parsed, path, &mut observations, &mut problems);
    assert!(problems.is_empty(), "{problems:?}");
    let budgets = observations
        .iter()
        .map(|observation| budget_seconds_for(observation, path))
        .collect::<Vec<_>>();
    assert_eq!(
        budgets,
        vec![Some(600), None, None, None, Some(600), Some(600), None]
    );
    assert!(observations[0].is_ignored);
    assert!(!observations[1].is_ignored);
}

#[test]
fn case_budget_audit_uses_the_effective_budget_and_ignore_together() {
    for (attributes, expected) in [
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]",
            vec![Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]\n#[case::gate(2; timeout(Long))]",
            vec![Some(600), Some(30)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]\n#[case::gate(2)]",
            vec![Some(600), None],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::gate(1; timeout(Long))]",
            vec![Some(30)],
        ),
        (
            "#[cfg_attr(unix, kithara::test(timeout(Network)))]\n#[case::manual(1; ignore(all(), \"manual\"))]",
            vec![Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[cfg_attr(all(), case::manual(1; ignore(all(), \"manual\")))]",
            vec![Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[cfg_attr(unix, case::manual(1; ignore(all(), \"manual\")))]",
            vec![None, Some(600)],
        ),
        (
            "#[kithara::test(timeout(Network))]\n#[case::manual(1; ignore(all(), \"manual\"))]\n#[cfg_attr(unix, case::gate(2))]",
            vec![Some(600), None],
        ),
    ] {
        let source = format!("{attributes}\nfn matrix(#[case] value: u8) {{}}");
        for source in [
            source.clone(),
            format!("macro_rules! matrix {{ () => {{ {source} }}; }}"),
        ] {
            let parsed = syn::parse_file(&source).expect("case matrix parses");
            let path = Path::new("inherited_cases.rs");
            let mut observations = Vec::new();
            let mut problems = Vec::new();
            collect_file_timeouts(&parsed, path, &mut observations, &mut problems);
            assert!(problems.is_empty(), "{problems:?}");
            let budgets = observations
                .iter()
                .map(|observation| budget_seconds_for(observation, path))
                .collect::<Vec<_>>();
            assert_eq!(budgets, expected, "{source}");
        }
    }

    let parsed = syn::parse_file("#[kithara::test(timeout(Network))]\n#[case]\nfn gate() {}")
        .expect("empty case parses");
    let path = Path::new("empty_case.rs");
    let mut observations = Vec::new();
    let mut problems = Vec::new();
    collect_file_timeouts(&parsed, path, &mut observations, &mut problems);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(observations.len(), 1);
    assert_eq!(budget_seconds_for(&observations[0], path), None);
}

#[test]
fn timeout_source_audit_includes_default_budgets() {
    let tokens = "#[kithara::test] fn bare() {} #[kithara::test(tokio)] async fn async_test() {}"
        .parse()
        .expect("fixture tokenizes");
    let mut expressions = Vec::new();
    let mut problems = Vec::new();
    collect_timeout_attributes(
        &tokens,
        Path::new("defaults.rs"),
        &mut expressions,
        &mut problems,
    );
    assert!(problems.is_empty());
    assert_eq!(expressions.len(), 2);
    for expression in expressions {
        assert_eq!(
            named_budget_seconds(&expression),
            Some(TestBudget::default().timeout(false).as_secs())
        );
    }
}

fn named_budget_seconds(expression: &Expr) -> Option<u64> {
    let Expr::Path(path) = expression else {
        return None;
    };
    let ident = path.path.get_ident()?;
    let budget: TestBudget = ident.to_string().parse().ok()?;
    Some(budget.timeout(false).as_secs())
}

#[test]
fn the_dispatch_collector_is_read_only_and_does_not_mirror_the_source_verdict() {
    let workflow = github_workflow("report.yml");
    assert_no_key(&workflow, "continue-on-error");
    let root = workflow.as_mapping().expect("workflow is a mapping");
    let permissions = mapping_field(root, "permissions")
        .as_mapping()
        .expect("permissions are a mapping");
    assert_eq!(
        permissions
            .keys()
            .map(|name| name.as_str().expect("permission name is a string"))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["actions", "contents"])
    );
    for permission in ["actions", "contents"] {
        assert_eq!(
            mapping_field(permissions, permission).as_str(),
            Some("read")
        );
    }

    let job = workflow_job(workflow_jobs(&workflow), "report");
    assert_eq!(
        mapping_field(job, "runs-on").as_str(),
        Some("ubuntu-latest")
    );
    // The collector shows the source verdict, so it runs for every conclusion
    // that is one. A skipped source has none, and reporting on it turned into a
    // red check about a run that never happened.
    assert_eq!(
        mapping_field(job, "if").as_str(),
        Some("github.event.workflow_run.conclusion != 'skipped'")
    );

    let collect = named_step(job, "Collect the source run jobs");
    let env = mapping_field(collect, "env")
        .as_mapping()
        .expect("the collector has an environment");
    assert_eq!(
        mapping_field(env, "RUN_ATTEMPT").as_str(),
        Some("${{ github.event.workflow_run.run_attempt }}")
    );
    let script = mapping_field(collect, "run")
        .as_str()
        .expect("dispatch collector is a script");
    for contract in [
        "gh api \"repos/$REPOSITORY/actions/runs/$RUN_ID/jobs\"",
        "--name quality-report-${RUN_ID}-${RUN_ATTEMPT}",
        "quality/consolidated-quality-report.md",
        "target/dispatch-report.md",
        "$GITHUB_STEP_SUMMARY",
    ] {
        assert!(
            script.contains(contract),
            "dispatch report omits `{contract}`"
        );
    }
    assert!(!script.contains("exit 1"));

    assert_uploads(
        named_step(job, "Upload the dispatch report"),
        &["target/dispatch-report.md"],
    );

    let text = github_workflow_text("report.yml");
    for forbidden in ["gh issue", "issues: write"] {
        assert!(
            !text.contains(forbidden),
            "dispatch collector contains forbidden `{forbidden}`"
        );
    }
}

// The image owns every pinned tool, browsers included. A run-time install puts
// a third-party download on the critical path of a job, which this repository
// has measured failing four runs out of six. See `docker/ci.Dockerfile`.
#[test]
fn a_browser_comes_from_the_image_and_is_never_fetched_by_a_job() {
    let mut installs = Vec::new();
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        for (job_name, job) in workflow_jobs(&workflow) {
            let job_name = job_name.as_str().expect("workflow job name is a string");
            let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
                continue;
            };
            for step in steps {
                let uses = step.get("uses").and_then(Value::as_str).unwrap_or_default();
                let run = step.get("run").and_then(Value::as_str).unwrap_or_default();
                if uses.starts_with("browser-actions/") || run.contains("chrome-for-testing") {
                    installs.push(format!("{name} job `{job_name}`"));
                }
            }
        }
    }

    assert!(
        installs.is_empty(),
        "a browser is pinned in the CI image, never fetched by a job: {installs:?}"
    );
}

// `just ci run` is the GitLab entrypoint: it reads the host profile named by
// `KITHARA_CI_HOST_CONFIG`, which only the GitLab runner provisioning installs.
// A GitHub job that calls it dies before it reaches its own work, so a GitHub
// job calls the recipe the lane calls instead.
#[test]
fn a_github_job_never_calls_the_gitlab_only_lane_runner() {
    let mut callers = Vec::new();
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        for (job_name, job) in workflow_jobs(&workflow) {
            let job_name = job_name.as_str().expect("workflow job name is a string");
            let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
                continue;
            };
            for step in steps {
                let run = step.get("run").and_then(Value::as_str).unwrap_or_default();
                if run.contains("just ci run") {
                    callers.push(format!("{name} job `{job_name}`"));
                }
            }
        }
    }

    assert!(
        callers.is_empty(),
        "`just ci run` needs the GitLab host profile: {callers:?}"
    );
}

// Mutation suites cost hours, and a push to the default branch asks for every
// lane, so neither a push nor a schedule starts them: only a dispatch that asks
// for all of them, or names the lanes it wants.
#[test]
fn mutation_suites_run_only_when_asked_for() {
    let ci = github_workflow("ci.yml");
    assert!(!workflow_job_names(workflow_jobs(&ci)).contains("mutants"));

    let dispatch = github_workflow("dispatch.yml");
    let condition = workflow_job(workflow_jobs(&dispatch), "mutants")
        .get("if")
        .and_then(Value::as_str)
        .expect("the mutation job is guarded");
    assert!(
        condition.contains("inputs.mutants || (inputs.only || '') != ''"),
        "{condition}"
    );
}

// `only` is how one subtask is run on its own, and the dispatcher hands the
// same list to every job it starts. The role fan-out answers it by rendering
// an empty selection for a lane it does not own; the jobs beside the fan-out
// have no selection to render, so they answer it in their own condition. A
// request for one lane that also started the Windows guest, the emulator and
// the stress campaign would be a request for one lane in name only.
/// A dispatch narrowed to a filterset narrows every lane it runs. Each call
/// passes the filterset through the environment, never spliced into shell
/// scripts.
#[test]
fn a_dispatched_narrowing_reaches_every_lane_it_runs() {
    let calls = local_workflow_calls();
    for (caller, callee, forwarded) in [
        ("dispatch.yml", "run.yml", "${{ inputs.narrow || '' }}"),
        (
            "run.yml",
            "lane.yml",
            "${{ inputs.plan-request == '' && inputs.narrow || matrix.narrow || '' }}",
        ),
    ] {
        let passed: Vec<_> = calls
            .iter()
            .filter(|(from, _, to, _)| from == caller && to == callee)
            .map(|(_, job, _, with)| (job.clone(), with.get("narrow").and_then(Value::as_str)))
            .collect();
        assert!(!passed.is_empty(), "{caller} calls {callee}");
        for (job, narrow) in passed {
            assert_eq!(
                narrow,
                Some(forwarded),
                "{caller} `{job}` drops the narrowing"
            );
        }
    }

    let workflow = github_workflow("lane.yml");
    let job = workflow_job(workflow_jobs(&workflow), "run");
    let step = named_step(job, "Run the lane");
    let env = mapping_field(step, "env")
        .as_mapping()
        .expect("the lane step has an environment");
    assert_eq!(
        mapping_field(env, "NARROW").as_str(),
        Some("${{ inputs.narrow }}")
    );
    let script = mapping_field(step, "run")
        .as_str()
        .expect("the lane step is a script");
    assert!(
        script.contains(r#"${NARROW:+--narrow "$NARROW"}"#),
        "{script}"
    );
}

#[test]
fn bench_parameters_reach_the_common_executor_as_data() {
    let calls = local_workflow_calls();
    let workflow = github_workflow("lane.yml");
    let job = workflow_job(workflow_jobs(&workflow), "run");
    let step = named_step(job, "Run the lane");
    let env = mapping_field(step, "env").as_mapping().unwrap();
    let forwarding: Vec<_> = calls
        .iter()
        .filter(|(caller, job, callee, _)| {
            (caller == "dispatch.yml" && callee == "run.yml" && job == "deep")
                || (caller == "run.yml" && callee == "lane.yml")
        })
        .collect();
    assert!(
        forwarding
            .iter()
            .any(|(caller, _, _, _)| caller == "dispatch.yml")
    );
    assert!(
        forwarding
            .iter()
            .any(|(caller, _, _, _)| caller == "run.yml")
    );
    for parameter in [
        "bench_target",
        "bench_filter",
        "bench_ref",
        "bench_base_ref",
        "bench_preflight",
    ] {
        let dispatch = github_workflow("dispatch.yml");
        assert_eq!(
            dispatch["on"]["workflow_dispatch"]["inputs"][parameter]["default"].as_str(),
            Some("")
        );
        for (caller, job, _, with) in &forwarding {
            if parameter == "bench_preflight" && caller == "run.yml" && job != "run" {
                assert!(!with.contains_key(parameter), "{caller}/{job}");
                continue;
            }
            let expected = if caller == "dispatch.yml" {
                format!("${{{{ inputs.{parameter} || '' }}}}")
            } else {
                format!("${{{{ inputs.{parameter} }}}}")
            };
            assert_eq!(
                with.get(parameter).and_then(Value::as_str),
                Some(expected.as_str()),
                "{caller}/{job}"
            );
        }
        let expected = format!("${{{{ inputs.{parameter} }}}}");
        assert_eq!(
            env.get(parameter.to_ascii_uppercase())
                .and_then(Value::as_str),
            Some(expected.as_str())
        );
    }
    for (parameter, default) in [
        ("bench_mode", "timing"),
        ("bench_allocator_policy", "system"),
    ] {
        let dispatch = github_workflow("dispatch.yml");
        assert_eq!(
            dispatch["on"]["workflow_dispatch"]["inputs"][parameter]["default"].as_str(),
            Some(default)
        );
        for (caller, job, _, with) in &forwarding {
            let expected = if caller == "dispatch.yml" {
                format!("${{{{ inputs.{parameter} || '{default}' }}}}")
            } else {
                format!("${{{{ inputs.{parameter} }}}}")
            };
            assert_eq!(
                with.get(parameter).and_then(Value::as_str),
                Some(expected.as_str()),
                "{caller}/{job}"
            );
        }
        let expected = format!("${{{{ inputs.{parameter} }}}}");
        assert_eq!(
            env.get(parameter.to_ascii_uppercase())
                .and_then(Value::as_str),
            Some(expected.as_str())
        );
    }
    let script = mapping_field(step, "run").as_str().unwrap();
    assert!(script.contains(
        r#"if [ -n "$BENCH_TARGET" ] && [ -z "$BENCH_PREFLIGHT" ]; then export RUN_BENCHMARKS=1; fi"#
    ));
    assert!(!script.contains("inputs.bench_"));
}

#[test]
fn the_dispatcher_offers_every_allocator_policy() {
    let workflow = github_workflow("dispatch.yml");
    let policy = &workflow["on"]["workflow_dispatch"]["inputs"]["bench_allocator_policy"];
    assert_eq!(policy["type"].as_str(), Some("choice"));
    assert_eq!(policy["default"].as_str(), Some("system"));
    assert_eq!(
        policy["options"],
        serde_yaml_ng::to_value(["system", "alloc-disabler", "counting", "mimalloc"]).unwrap()
    );
}

#[test]
fn a_request_for_one_lane_starts_nothing_beside_it() {
    let workflow = github_workflow("dispatch.yml");
    let jobs = workflow_jobs(&workflow);
    let fan_out = [
        "verify-plan",
        "gate",
        "platforms",
        "deep",
        "mutants",
        "quality",
    ];

    for (name, job) in jobs {
        let name = name.as_str().expect("a dispatcher job name is a string");
        if fan_out.contains(&name) {
            continue;
        }
        let condition = job
            .get("if")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("`{name}` runs unconditionally"));
        assert!(
            condition.contains("inputs.only"),
            "`{name}` starts on a request for another lane: {condition}"
        );
    }

    // The UI suite is the one of them that is a declared lane, and this is
    // the only caller that can start it, so it answers to its own name rather
    // than standing aside for every request.
    let ui = workflow_job(jobs, "ui")
        .get("if")
        .and_then(Value::as_str)
        .expect("the UI job is guarded");
    assert!(
        ui.contains("contains(inputs.only, 'deep-ui')"),
        "the UI job answers to its lane's name: {ui}"
    );
}

// A ready pull request runs everything, the UI suite included; a draft runs
// it only when its lane is named. Nothing selects it by path.
#[test]
fn a_ready_pull_request_schedules_the_ui_suite() {
    let ci = github_workflow("ci.yml");
    let jobs = workflow_jobs(&ci);
    let ui = workflow_job(jobs, "ui");
    let condition = mapping_field(ui, "if")
        .as_str()
        .expect("UI scheduling is conditional");
    assert!(condition.contains("vars.KITHARA_GPU_RUNNER_LABELS != ''"));
    assert!(condition.contains("needs.authorize.outputs.kind == 'merge-request'"));
    assert_eq!(job_needs(ui), BTreeSet::from(["authorize".to_owned()]));
}

#[test]
fn required_aggregation_requires_the_ui_verdict_of_a_ready_pull_request() {
    let ci = github_workflow("ci.yml");
    let jobs = workflow_jobs(&ci);
    let required = workflow_job(jobs, "required");
    let step = named_step(
        required,
        "Require every CI job to have executed successfully",
    );
    let env = mapping_field(step, "env")
        .as_mapping()
        .expect("aggregate has an environment");
    assert_eq!(
        mapping_field(env, "READY_UI_REQUIRED").as_str(),
        Some(
            "${{ vars.KITHARA_GPU_RUNNER_LABELS != '' && needs.authorize.outputs.kind == 'merge-request' }}"
        )
    );
    for (ready, lanes, result, accepted) in [
        ("true", "", "skipped", false),
        ("true", "", "failure", false),
        ("true", "", "cancelled", false),
        ("true", "", "success", true),
        ("false", "", "skipped", true),
        ("false", "", "failure", false),
        ("false", "all", "skipped", false),
        ("false", "deep-ui", "skipped", false),
        ("false", "deep-ui", "success", true),
    ] {
        let results = serde_json::json!({"ui": {"result": result}});
        let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
            .args(["github", "required"])
            .env("RESULTS", results.to_string())
            .env("REQUIRED_LANES", lanes)
            .env("READY_UI_REQUIRED", ready)
            .output()
            .expect("the real aggregate script executes");
        assert_eq!(
            output.status.success(),
            accepted,
            "ready={ready}, lanes={lanes}, result={result}"
        );
    }
}

// A lane declared in the catalog and a workflow spelling out the same command
// are two places for one suite to change. The UI lane stays out of the role
// fan-out - it wants a runner pool of its own, and the fan-out schedules onto
// the single Linux pool - but staying out of the selection is not a licence to
// restate what it runs.
#[test]
fn the_ui_workflow_names_its_lane_instead_of_repeating_it() {
    let ci = github_workflow("ci.yml");
    let ui = workflow_job(workflow_jobs(&ci), "ui");
    assert_eq!(
        mapping_field(ui, "uses").as_str(),
        Some("./.github/workflows/ui.yml")
    );
    let condition = mapping_field(ui, "if")
        .as_str()
        .expect("the UI call is conditional");
    assert!(condition.contains("github.event.repository.default_branch"));
    assert!(condition.contains("inputs.required_lanes"));

    let text = github_workflow_text("ui.yml");
    assert!(
        text.contains("just ci lane deep-ui"),
        "the UI workflow runs the declared lane"
    );
    assert!(
        !text.contains("just test"),
        "the UI workflow carries no suite command of its own"
    );

    // Nothing selects the lane it names, on either provider, so this workflow
    // is the only caller that can start it. A kind appearing here would put a
    // GPU suite on a pool with no graphics device.
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lane = &config["ext"]["ci"]["lanes"]["deep-ui"];
    for field in ["kinds_gitlab", "kinds_github"] {
        let kinds = lane[field]
            .as_array()
            .unwrap_or_else(|| panic!("deep-ui.{field} is an array"));
        assert!(
            kinds.is_empty(),
            "deep-ui.{field} schedules a GPU-less pool"
        );
    }
}

/// A job checks out the commit it runs, never every branch.
///
/// `actions/checkout` at depth zero fetches every branch and tag, and fleet
/// runners keep checkouts with GC off. Default depth zero filled each runner's
/// Git directory with 12 to 20 GB of fork history. A lane comparing revisions
/// reads only the history of the checked-out commit.
#[test]
fn a_checkout_never_fetches_every_branch() {
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        for (job_name, job) in workflow_jobs(&workflow) {
            let Some(steps) = job.get("steps").and_then(Value::as_sequence) else {
                continue;
            };
            for step in steps.iter().filter_map(Value::as_mapping) {
                let is_checkout = step
                    .get("uses")
                    .and_then(Value::as_str)
                    .is_some_and(|uses| uses.starts_with("actions/checkout@"));
                let depth = step
                    .get("with")
                    .and_then(Value::as_mapping)
                    .and_then(|inputs| inputs.get("fetch-depth"));
                if let (true, Some(depth)) = (is_checkout, depth) {
                    assert!(
                        depth.as_u64().is_some_and(|depth| depth > 0),
                        "{name} job {job_name:?} checks out at depth {depth:?}, which can fetch \
                         every branch"
                    );
                }
            }
        }
    }
    let workflow = github_workflow("lane.yml");
    let history = named_step(
        workflow_job(workflow_jobs(&workflow), "run"),
        "Fetch the history of the checked-out commit",
    );
    assert_eq!(
        mapping_field(history, "if").as_str(),
        Some("${{ inputs.history }}"),
        "only a lane that reads history fetches it"
    );
    assert_eq!(
        mapping_field(history, "run").as_str().map(str::trim),
        Some(r#"git fetch --no-tags --quiet --depth=2147483647 origin "$(git rev-parse HEAD)""#),
        "a lane reads the history of the commit it checked out, not of the repository"
    );
}

#[cfg(unix)]
#[test]
fn dependent_lanes_reject_cancelled_producers_but_report_failed_producers() -> anyhow::Result<()> {
    let workflow = github_workflow("run.yml");
    let conditions: std::collections::BTreeMap<_, _> = ["dependent", "dependent-final"]
        .into_iter()
        .map(|job| {
            let condition = workflow_job(workflow_jobs(&workflow), job)["if"]
                .as_str()
                .expect("dependent admission")
                .trim_start_matches("${{ ")
                .trim_end_matches(" }}");
            (job, condition)
        })
        .collect();
    let output = Command::new("python3")
        .args([
            "-c",
            r#"import json
import os

conditions = json.loads(os.environ["CONDITIONS"])
for selected, producer, dependent, matrix, admitted, final_admitted in [
    ("success", "success", "success", "[{}]", True, True),
    ("success", "failure", "failure", "[{}]", True, True),
    ("success", "skipped", "skipped", "[{}]", True, True),
    ("success", "cancelled", "success", "[{}]", False, False),
    ("success", "success", "cancelled", "[{}]", True, False),
    ("failure", "success", "success", "[{}]", False, False),
    ("cancelled", "success", "success", "[{}]", False, False),
    ("skipped", "success", "success", "[{}]", False, False),
    ("success", "success", "success", "[]", False, False),
]:
    context = {
        "needs.select.outputs.dependent_final": matrix,
        "needs.select.outputs.dependent": matrix,
        "needs.select.result": selected,
        "needs.run.result": producer,
        "needs.dependent.result": dependent,
    }
    for job, expected in [("dependent", admitted), ("dependent-final", final_admitted)]:
        expression = conditions[job]
        for name, value in context.items():
            expression = expression.replace(name, repr(value))
        expression = expression.replace("&&", " and ").replace("||", " or ")
        actual = eval(expression, {"__builtins__": {}, "always": lambda: True})
        assert bool(actual) == expected, (job, context, expected, actual)
"#,
        ])
        .env("CONDITIONS", serde_json::to_string(&conditions)?)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

#[test]
fn dependent_lane_downloads_only_selected_report_artifacts() {
    let workflow = github_workflow("run.yml");
    for job in ["dependent", "dependent-final"] {
        assert_eq!(
            workflow_job(workflow_jobs(&workflow), job)["with"]["download"].as_str(),
            Some("${{ join(matrix.download, '|') }}"),
            "the {job} turn passes its producers' artifacts on"
        );
    }

    let workflow = github_workflow("lane.yml");
    let run = workflow_job(workflow_jobs(&workflow), "run");
    let download = named_step(run, "Fetch what this lane reads");
    assert_eq!(
        download["if"].as_str(),
        Some("${{ inputs.download != '' }}")
    );
    assert_action_repository(download, "actions/download-artifact");
    assert_eq!(download["with"]["path"].as_str(), Some("artifacts"));
    assert_eq!(
        download["with"]["pattern"].as_str(),
        Some("${{ format('@({0})-{1}-{2}', inputs.download, github.run_id, github.run_attempt) }}")
    );
    assert_eq!(download["with"]["merge-multiple"].as_bool(), Some(true));
    // The consumer's command is told where its evidence landed whenever it
    // declared a download - not whenever one succeeded - so a producer that
    // left nothing fails the consumer instead of sending it back to build
    // the instrumented suite. Deleting this line restores that rebuild
    // fallback silently, so the contract pins its exact shape.
    assert_eq!(
        named_step(run, "Run the lane")["env"]["KITHARA_LANE_DOWNLOAD"].as_str(),
        Some("${{ inputs.download != '' && 'artifacts' || '' }}"),
        "a lane that reads an artifact is told where, and a lane that reads none is told nothing"
    );
}

#[test]
fn lane_uploads_bootstrap_evidence_when_the_lane_has_not_started() {
    let workflow = github_workflow("lane.yml");
    let upload = named_step(
        workflow_job(workflow_jobs(&workflow), "run"),
        "Upload compiler-cache evidence",
    );
    assert_eq!(
        mapping_field(upload, "if").as_str(),
        Some(concat!(
            "${{ always() && hashFiles(",
            "format('.ci-artifacts/cache/github-{0}-{1}-{2}.json', github.run_id, github.run_attempt, inputs.lane), ",
            "format('.ci-artifacts/cache/github-{0}-{1}-bootstrap*.json', github.run_id, github.run_attempt)) != '' }}"
        ))
    );
}

/// A runner keeps its checkout across jobs with GC off. Each fetch left
/// another pack behind, reaching 670 packs on one runner. The lane runs Git
/// garbage collection on default thresholds after fetching.
#[test]
fn a_kept_checkout_is_collected_on_gits_own_thresholds() {
    let workflow = github_workflow("lane.yml");
    let job = workflow_job(workflow_jobs(&workflow), "run");
    let collect = "Collect the checkout's garbage";
    assert_eq!(
        mapping_field(named_step(job, collect), "run")
            .as_str()
            .map(str::trim),
        Some("git -c gc.auto=6700 -c gc.autoDetach=false gc --auto --quiet")
    );
    assert!(
        step_position(job, "Fetch the history of the checked-out commit")
            < step_position(job, collect),
        "the garbage is collected after the last fetch"
    );
}

/// A step uploads the job-owned report directory, not the reusable build slot.
///
/// `ci lane` copies only this build's reports before releasing the slot and
/// announces `KITHARA_LANE_TIMINGS` only when it has a report. The upload runs
/// even after a failed lane, or is skipped when there is nothing to upload.
#[test]
fn a_step_that_collects_build_output_reads_the_build_directory() {
    let workflow = github_workflow("lane.yml");
    let steps = workflow
        .get("jobs")
        .and_then(|jobs| jobs.get("run"))
        .and_then(|job| job.get("steps"))
        .and_then(Value::as_sequence)
        .expect("the executor has steps");
    let timings = steps
        .iter()
        .find(|step| {
            step.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.contains("timing"))
        })
        .expect("the executor uploads a timing report");
    let path = timings
        .get("with")
        .and_then(|with| with.get("path"))
        .and_then(Value::as_str)
        .expect("the upload names a path");
    assert_eq!(
        path.trim(),
        "${{ env.KITHARA_LANE_TIMINGS }}",
        "the timing report must be read from the job-owned directory: {path}"
    );
    let condition = timings
        .get("if")
        .and_then(Value::as_str)
        .expect("the upload is conditional");
    assert_eq!(
        condition, "${{ always() && env.KITHARA_LANE_TIMINGS != '' }}",
        "failed lanes still upload their report without a lane list; a job whose build wrote no report has nothing to upload: {condition}"
    );
    assert_eq!(
        timings
            .get("with")
            .and_then(|with| with.get("if-no-files-found"))
            .and_then(Value::as_str),
        Some("error"),
        "an announced timing report must exist when the job uploads it"
    );
}

// The executor's whole job is to run a lane the catalog named. A workflow that
// can be handed an arbitrary command is a second place for a command to live.
#[test]
fn the_lane_executor_runs_a_named_lane_and_nothing_else() {
    let workflow = github_workflow("lane.yml");
    let on = mapping_field(workflow.as_mapping().expect("workflow is a mapping"), "on")
        .as_mapping()
        .expect("on is a mapping");
    let workflow_call = mapping_field(on, "workflow_call")
        .as_mapping()
        .expect("workflow_call is a mapping");
    let inputs = mapping_field(workflow_call, "inputs")
        .as_mapping()
        .expect("inputs are a mapping");
    assert!(
        inputs.contains_key("lane"),
        "the executor takes a lane name"
    );
    assert!(!inputs.contains_key("run"), "the executor takes no command");

    let text = github_workflow_text("lane.yml");
    assert!(
        text.contains("just ci lane \"${{ inputs.lane }}\" --kind \"${{ inputs.kind }}\""),
        "the executor runs the named lane"
    );

    // A caller reaches this through `uses:`, and GitHub renders the callee's
    // job name under the caller's own. Without this every lane of an
    // eighteen-way fan-out reads `run`, and which lane failed is legible only
    // through the API.
    let job = workflow_job(workflow_jobs(&workflow), "run");
    assert_eq!(
        mapping_field(job, "name").as_str(),
        Some("${{ inputs.lane }}"),
        "the executor's job carries the lane's name"
    );
    assert_eq!(
        mapping_field(job, "runs-on").as_str(),
        Some(
            "${{ inputs.runner || (inputs.os == 'macos' && fromJSON(vars.KITHARA_MACOS_RUNNER_LABELS)) || fromJSON(vars.KITHARA_RUNNER_LABELS) }}"
        ),
        "a lane runner label overrides only the pool its operating system names"
    );
    let upload = named_step(job, "Upload the lane's report");
    let upload_inputs = mapping_field(upload, "with")
        .as_mapping()
        .expect("the lane upload has inputs");
    assert_eq!(
        mapping_field(upload_inputs, "name").as_str(),
        Some("${{ inputs.artifact-name }}-${{ github.run_id }}-${{ github.run_attempt }}")
    );
}

/// A report lane's executor names its job copy only after copying. The upload
/// reads that copy alone. A missing wanted report fails its step instead of
/// falling back. The lane step decides whether a report is wanted, and upload
/// uses the checked path.
#[cfg(unix)]
#[test]
fn a_report_lane_uploads_its_job_copy_and_fails_a_missing_one() -> anyhow::Result<()> {
    let workflow = github_workflow("lane.yml");
    let job = workflow_job(workflow_jobs(&workflow), "run");
    assert_eq!(
        mapping_field(named_step(job, "Run the lane"), "id").as_str(),
        Some("lane")
    );
    let check = named_step(job, "Check the lane's report");
    assert_eq!(mapping_field(check, "id").as_str(), Some("report"));
    let upload = named_step(job, "Upload the lane's report");
    let with = mapping_field(upload, "with")
        .as_mapping()
        .expect("the lane upload has inputs");
    assert_eq!(
        mapping_field(with, "if-no-files-found").as_str(),
        Some(
            "${{ inputs.artifact-report == '' && job.status == 'failure' && 'ignore' || 'error' }}"
        )
    );
    assert!(
        step_position(job, "Run the lane") < step_position(job, "Check the lane's report")
            && step_position(job, "Check the lane's report")
                < step_position(job, "Upload the lane's report")
    );
    for step in [check, upload] {
        assert!(
            !mapping_field(step, "if")
                .as_str()
                .is_some_and(|condition| condition.contains("inputs.lane")),
            "the executor picks a report by the catalog's field, not by a lane's name"
        );
    }

    let copy = "/runner/temp/web-chromium-report-a1B2c3.chromium";
    let mut cases = Vec::new();
    for (outcome, when, failure, checked, report, uploaded) in [
        // A failed lane wants its report and uploads only a copy that passed.
        ("failure", "failure", true, true, "success", Some(copy)),
        ("failure", "failure", true, true, "failure", None),
        // A passing lane discarded the report, even when a later upload failed.
        ("success", "failure", false, false, "skipped", None),
        ("success", "failure", true, false, "skipped", None),
        // A lane that never ran wrote nothing.
        ("skipped", "failure", true, false, "skipped", None),
        ("cancelled", "always", true, false, "skipped", None),
        // A report wanted always is wanted from a passing lane too.
        ("success", "always", false, true, "success", Some(copy)),
        ("success", "always", false, true, "failure", None),
        ("failure", "always", true, true, "success", Some(copy)),
    ] {
        cases.push(serde_json::json!({
            "context": {
                "inputs.plan": "",
                "steps.lane.outcome": outcome,
                "job.status": if failure { "failure" } else if outcome == "cancelled" { "cancelled" } else { "success" },
                "steps.report.outcome": report,
                "steps.report.outputs.path": if report == "success" { copy } else { "" },
                // A short write left an ancestor ending as a report's name;
                // only the check's own outcome and path decide the upload.
                "env.KITHARA_LANE_REPORT": "/runner/job.chromium",
                "inputs.artifact-when": when,
                "inputs.artifact-report": "chromium",
                "inputs.artifact-path": "",
            },
            "failure": failure,
            "check": checked,
            "uploaded": uploaded,
            "missing": "error",
        }));
    }
    // A path artifact keeps the job's failure as its signal.
    let path = Some("target/log");
    for (outcome, when, failure, status, uploaded, missing) in [
        ("success", "failure", false, "success", None, "error"),
        ("failure", "failure", true, "failure", path, "ignore"),
        ("success", "always", false, "success", path, "error"),
        ("failure", "always", true, "failure", path, "ignore"),
        ("skipped", "always", true, "failure", path, "ignore"),
        ("skipped", "always", false, "success", path, "error"),
        ("cancelled", "always", false, "cancelled", path, "error"),
    ] {
        cases.push(serde_json::json!({
            "context": {
                "inputs.plan": "",
                "steps.lane.outcome": outcome,
                "job.status": status,
                "steps.report.outcome": "skipped",
                "steps.report.outputs.path": "",
                "inputs.artifact-when": when,
                "inputs.artifact-report": "",
                "inputs.artifact-path": "target/log",
            },
            "failure": failure,
            "check": false,
            "uploaded": uploaded,
            "missing": missing,
        }));
    }
    let expression = |step: &Mapping, key: &str| {
        mapping_field(step, key)
            .as_str()
            .expect("a workflow expression")
            .trim_start_matches("${{ ")
            .trim_end_matches(" }}")
            .to_owned()
    };
    let output = Command::new("python3")
        .args([
            "-c",
            r#"import json
import os

for case in json.loads(os.environ["CASES"]):
    functions = {
        "always": lambda: True,
        "failure": lambda: case["failure"],
    }

    def evaluate(expression):
        for name, value in case["context"].items():
            expression = expression.replace(name, repr(value))
        expression = expression.replace("&&", " and ").replace("||", " or ")
        return eval(expression, {"__builtins__": {}, **functions})

    assert bool(evaluate(os.environ["CHECK"])) == case["check"], case
    assert evaluate(os.environ["MISSING_POLICY"]) == case["missing"], case
    uploads = bool(evaluate(os.environ["UPLOAD"]))
    assert uploads == (case["uploaded"] is not None), case
    if uploads:
        assert evaluate(os.environ["UPLOAD_PATH"]) == case["uploaded"], case
"#,
        ])
        .env("CHECK", expression(check, "if"))
        .env("UPLOAD", expression(upload, "if"))
        .env("UPLOAD_PATH", expression(with, "path"))
        .env("MISSING_POLICY", expression(with, "if-no-files-found"))
        .env("CASES", serde_json::to_string(&cases)?)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(())
}

/// The report check passes only the whole copy made in `RUNNER_TEMP`. Ancestor
/// directories can share a report's suffix, matching truncated values. An
/// unreadable copy is not whole. A `RUNNER_TEMP` matching a glob pattern is
/// escaped before passing to upload.
#[cfg(unix)]
#[test]
fn a_report_check_passes_only_the_whole_copy_in_the_jobs_storage() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let workflow = github_workflow("lane.yml");
    let job = workflow_job(workflow_jobs(&workflow), "run");
    let check = named_step(job, "Check the lane's report");
    let script = mapping_field(check, "run")
        .as_str()
        .expect("the report check runs a script");
    let root = tempfile::tempdir()?;
    let job_root = root.path().canonicalize()?.join("job.chromium");
    let temp = job_root.join("temp.chromium");
    let whole = temp.join("web-chromium-report-a1B2c3.chromium");
    fs::create_dir_all(whole.join("web-chromium-netlog"))?;
    fs::write(whole.join("web-chromium.log"), "driver")?;
    fs::write(whole.join("web-chromium-netlog/web_observer.jsonl"), "net")?;
    // In the job's own storage, named as a copy is, yet not a whole report.
    let shaped = |name: &str, files: &[(&str, &str)]| -> anyhow::Result<String> {
        let dir = temp.join(name);
        fs::create_dir(&dir)?;
        for (file, bytes) in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().expect("a file in the copy"))?;
            fs::write(path, bytes)?;
        }
        Ok(dir.display().to_string())
    };
    let unrelated = shaped("unrelated.chromium", &[("payload.txt", "payload")])?;
    let no_driver = shaped(
        "web-chromium-report-p6Q7r8.chromium",
        &[("web-chromium-netlog/web_observer.jsonl", "net")],
    )?;
    let empty_driver = shaped(
        "web-chromium-report-s9T0u1.chromium",
        &[
            ("web-chromium.log", ""),
            ("web-chromium-netlog/web_observer.jsonl", "net"),
        ],
    )?;
    let extra = shaped(
        "web-chromium-report-v2W3x4.chromium",
        &[
            ("web-chromium.log", "driver"),
            ("web-chromium-netlog/web_observer.jsonl", "net"),
            ("payload.txt", "payload"),
        ],
    )?;
    let empty_netlog = shaped(
        "web-chromium-report-y5Z6a7.chromium",
        &[
            ("web-chromium.log", "driver"),
            ("web-chromium-netlog/web_observer.jsonl", ""),
        ],
    )?;
    let empty = temp.join("web-chromium-report-d4E5f6.chromium");
    fs::create_dir(&empty)?;
    let linked = temp.join("web-chromium-report-g7H8i9.chromium");
    std::os::unix::fs::symlink(&whole, &linked)?;
    let missing = temp.join("web-chromium-report-m3N4o5.chromium");
    let foreign = root
        .path()
        .canonicalize()?
        .join("web-chromium-report-j0K1l2.chromium");
    fs::create_dir(&foreign)?;
    fs::write(foreign.join("web-chromium.log"), "foreign")?;
    // Unreadable to the check, though it holds a whole network log.
    let unreadable = shaped(
        "web-chromium-report-b8C9d0.chromium",
        &[
            ("web-chromium.log", "driver"),
            ("web-chromium-netlog/web_observer.jsonl", "net"),
        ],
    )?;
    let locked = Path::new(&unreadable).join("web-chromium-netlog");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    // A whole copy in a RUNNER_TEMP whose name the upload's glob would read
    // as a pattern, told escaped so the glob reads it back as written.
    let patterned = |name: &str, escaped: &str| -> anyhow::Result<_> {
        let runner_temp = root.path().canonicalize()?.join(name);
        let copy = runner_temp.join("web-chromium-report-e1F2g3.chromium");
        fs::create_dir_all(copy.join("web-chromium-netlog"))?;
        fs::write(copy.join("web-chromium.log"), "driver")?;
        fs::write(copy.join("web-chromium-netlog/web_observer.jsonl"), "net")?;
        let glob = format!(
            "path={}/{escaped}/web-chromium-report-e1F2g3.chromium\n",
            root.path().canonicalize()?.display()
        );
        Ok((runner_temp, copy.display().to_string(), Some(glob)))
    };
    let whole_text = whole.to_str().expect("a UTF-8 path").to_owned();
    let cases = [
        (whole_text.clone(), true),
        (String::new(), false),
        (
            whole_text[..whole_text.len() - ".chromium".len()].to_owned(),
            false,
        ),
        (whole_text[..whole_text.len() - 3].to_owned(), false),
        (temp.display().to_string(), false),
        (job_root.display().to_string(), false),
        (empty.display().to_string(), false),
        (missing.display().to_string(), false),
        (linked.display().to_string(), false),
        (foreign.display().to_string(), false),
        (unrelated, false),
        (no_driver, false),
        (empty_driver, false),
        (extra, false),
        (empty_netlog, false),
        (unreadable, false),
    ]
    .map(|(named, passes)| {
        let told = passes.then(|| format!("path={named}\n"));
        (temp.clone(), named, told)
    })
    .into_iter()
    .chain([
        patterned("temp[1]", "temp[[]1]")?,
        patterned(r"t*e?m\p[x] y", r"t[*]e[?]m\\p[[]x] y")?,
    ]);
    let github_output = root.path().join("output");
    let checked = cases
        .map(|(runner_temp, named, expected)| {
            fs::write(&github_output, "")?;
            let status = Command::new("bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-e",
                    "-o",
                    "pipefail",
                    "-c",
                    script,
                ])
                .env("REPORT", "chromium")
                .env("RUNNER_TEMP", &runner_temp)
                .env("GITHUB_OUTPUT", &github_output)
                .env("KITHARA_LANE_REPORT", &named)
                .output()?;
            Ok((named, expected, status, fs::read_to_string(&github_output)?))
        })
        .collect::<anyhow::Result<Vec<_>>>();
    // Readable again before any case is judged, so the fixture can go.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755))?;
    let wrong: Vec<_> = checked?
        .into_iter()
        .filter(|(_, expected, status, told)| {
            status.status.success() != expected.is_some()
                || told != expected.as_deref().unwrap_or_default()
        })
        .map(|(named, expected, status, told)| {
            format!("{named}: should tell {expected:?}, told {told:?}, {status:?}")
        })
        .collect();
    assert!(wrong.is_empty(), "judged wrongly:\n{}", wrong.join("\n"));
    Ok(())
}

#[test]
fn external_git_fetches_use_scoped_checkout_token() {
    let workflow = github_workflow("lane.yml");
    let steps = workflow["jobs"]["run"]["steps"]
        .as_sequence()
        .expect("lane steps");
    let lane = steps
        .iter()
        .find(|step| step["name"].as_str() == Some("Run the lane"))
        .expect("lane command");
    assert_eq!(
        lane["env"]["GITHUB_FETCH_TOKEN"].as_str(),
        Some("${{ github.token }}")
    );
    let script = lane["run"].as_str().expect("lane script");
    assert!(
        script.contains(
            "GIT_CONFIG_KEY_0=http.https://github.com/gerasim13/bevy_seedling.extraheader"
        )
    );
    assert!(script.contains("GIT_CONFIG_VALUE_0=\"AUTHORIZATION: basic $auth\""));
    assert!(script.contains("GIT_CONFIG_COUNT=2"));
    assert!(
        script.contains("GIT_CONFIG_KEY_1=http.https://github.com/RustSec/advisory-db.extraheader")
    );
    assert!(script.contains("GIT_CONFIG_VALUE_1=\"AUTHORIZATION: basic $auth\""));
    assert!(
        !script.contains("url.https://"),
        "the token must not enter a git remote URL"
    );
}

// The other half of the same tree. Each calling job has to be named, because
// an unnamed one falls back to its id plus every matrix value it passed and
// the level above each lane reads `run (deep-rtsan-file, 120, 0,
// rtsan-junit-file, ...)` - the parameters, where a name belongs. The name may
// not come from the matrix: a job skipped by its `if:` never expands one, and
// GitHub prints the expression instead of a name, which is how a run tree came
// to end in a skipped `Gate / matrix.lane`. The lane's own name comes from the
// callee, which is rendered only when the job runs, so the caller's name has to
// stand on its own when it does not.
#[test]
fn the_fan_out_names_each_branch_without_reading_the_matrix() {
    let workflow = github_workflow("run.yml");
    let jobs = workflow_jobs(&workflow);
    for job in ["run", "dependent", "dependent-final"] {
        let name = mapping_field(workflow_job(jobs, job), "name")
            .as_str()
            .unwrap_or_else(|| panic!("`{job}` is named"));
        assert!(
            !name.contains("matrix."),
            "`{job}` is named `{name}`, which a skipped job cannot resolve"
        );
    }
}

/// Caller and called workflows agree on inputs across two files. Nothing in
/// the repository checked that they still match. A renamed input fails at
/// GitHub validation, not compile or test time. The calling job never starts,
/// and the aggregate reports an unexplained failure.
fn called_workflow_inputs(name: &str) -> Option<Mapping> {
    let workflow = github_workflow(name);
    let on = workflow.as_mapping()?.get("on")?.as_mapping()?;
    // `workflow_call:` with nothing under it is a workflow that takes no
    // inputs, not a workflow that cannot be called.
    let Some(call) = on.get("workflow_call")?.as_mapping() else {
        return Some(Mapping::new());
    };
    call.get("inputs").map_or_else(
        || Some(Mapping::new()),
        |inputs| inputs.as_mapping().cloned(),
    )
}

fn local_workflow_calls() -> Vec<(String, String, String, Mapping)> {
    let mut calls = Vec::new();
    for name in workflow_file_names() {
        let workflow = github_workflow(&name);
        for (job_name, job) in workflow_jobs(&workflow) {
            let job_name = job_name.as_str().expect("workflow job name is a string");
            let Some(job) = job.as_mapping() else {
                continue;
            };
            let Some(uses) = job.get("uses").and_then(Value::as_str) else {
                continue;
            };
            let Some(called) = uses.strip_prefix("./.github/workflows/") else {
                continue;
            };
            let passed = job
                .get("with")
                .and_then(Value::as_mapping)
                .cloned()
                .unwrap_or_default();
            calls.push((name.clone(), job_name.to_owned(), called.to_owned(), passed));
        }
    }
    calls
}

#[test]
fn a_caller_never_passes_an_input_the_called_workflow_does_not_take() {
    for (caller, job, called, passed) in local_workflow_calls() {
        let declared = called_workflow_inputs(&called)
            .unwrap_or_else(|| panic!("{called} is called by {caller} but takes no workflow_call"));
        for key in passed.keys() {
            let key = key.as_str().expect("workflow input name is a string");
            assert!(
                declared.contains_key(key),
                "{caller} job `{job}` passes `{key}` to {called}, which does not take it"
            );
        }
    }
}

#[test]
fn a_caller_always_passes_every_input_the_called_workflow_requires() {
    for (caller, job, called, passed) in local_workflow_calls() {
        let declared = called_workflow_inputs(&called)
            .unwrap_or_else(|| panic!("{called} is called by {caller} but takes no workflow_call"));
        for (key, spec) in &declared {
            let key = key.as_str().expect("workflow input name is a string");
            let required = spec
                .as_mapping()
                .and_then(|spec| spec.get("required"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            assert!(
                !required || passed.contains_key(key),
                "{called} requires `{key}`, which {caller} job `{job}` does not pass"
            );
        }
    }
}

// One fan-out for every role. Five role workflows differing by one string is
// the duplication this catalog exists to remove.
#[test]
fn the_role_runner_reads_its_matrix_from_the_catalog() {
    let workflow = github_workflow("run.yml");
    let jobs = workflow_jobs(&workflow);
    assert_eq!(
        workflow_job_names(jobs),
        BTreeSet::from([
            "select".to_owned(),
            "run".to_owned(),
            "dependent".to_owned(),
            "dependent-final".to_owned()
        ])
    );
    let select = workflow_job(jobs, "select");
    assert_eq!(
        first_step(select)["with"]["fetch-depth"].as_u64(),
        Some(2147483647),
        "merge-base needs the checked-out branch's ancestry as well as the base"
    );
    let fetch = named_step(select, "Fetch the comparison base");
    assert_eq!(
        mapping_field(fetch, "if").as_str(),
        Some(
            "${{ inputs.base-sha != '' && (inputs.kind == 'branch' || inputs.kind == 'merge-request' || inputs.kind == 'quarantine') }}"
        ),
        "main must not fetch a comparison base it never reads"
    );
    let outputs = mapping_field(select, "outputs")
        .as_mapping()
        .expect("the selector publishes its matrices");
    for field in ["matrix", "dependent", "dependent_final"] {
        let expected =
            format!("${{{{ toJSON(fromJSON(steps.render.outputs.selection).{field}) }}}}");
        assert_eq!(
            mapping_field(outputs, field).as_str(),
            Some(expected.as_str()),
            "the selector must split `{field}` from one render"
        );
    }

    // The role and the kind reach the script as environment variables. A
    // workflow that pastes a caller's string into a shell command runs a
    // command the caller wrote, not one this repository reviewed.
    let render = named_step(select, "Render the jobs this role schedules");
    let env = mapping_field(render, "env")
        .as_mapping()
        .expect("the render step has an environment");
    assert_eq!(
        mapping_field(env, "ROLE").as_str(),
        Some("${{ inputs.role }}")
    );
    assert_eq!(
        mapping_field(env, "KIND").as_str(),
        Some("${{ inputs.manual-scope && inputs.only == 'all' && 'platforms' || inputs.kind }}")
    );
    assert_eq!(
        mapping_field(env, "ONLY").as_str(),
        Some("${{ inputs.only }}")
    );
    // A pool takes part only while its runner-label variable names runners,
    // and the profile decides which provider runs the catalog.
    for (name, value) in [
        (
            "LINUX_POOL",
            "${{ vars.KITHARA_RUNNER_LABELS && 'linux' || '' }}",
        ),
        (
            "MACOS_POOL",
            "${{ vars.KITHARA_MACOS_RUNNER_LABELS && 'macos' || '' }}",
        ),
        (
            "KITHARA_CI_PROFILE",
            "${{ vars.KITHARA_CI_PROFILE || 'split' }}",
        ),
    ] {
        assert_eq!(mapping_field(env, name).as_str(), Some(value), "{name}");
    }
    let render_script = mapping_field(render, "run").as_str().unwrap_or_default();
    assert!(
        render_script.contains(r#"--pool "${LINUX_POOL:-},${MACOS_POOL:-}""#),
        "the selection renders only lanes an enabled pool can run"
    );
    assert!(
        render_script.contains(r#"just ci lanes --role "$ROLE" --kind "$KIND""#),
        "the selection comes from the catalog"
    );
    assert!(render_script.starts_with("set -euo pipefail\n"));
    assert!(
        render_script.contains("set -- --base FETCH_HEAD") && !render_script.contains("${base[@]}"),
        "empty optional arguments must not use an array, which older Bash rejects under `set -u`"
    );
    assert!(
        render_script.contains("--base FETCH_HEAD"),
        "a fetched branch name must be read through the named FETCH_HEAD ref"
    );
    assert!(
        !render_script.contains("git diff"),
        "the Rust selector owns comparison failure semantics"
    );

    let text = github_workflow_text("run.yml");
    assert!(
        text.contains("uses: ./.github/workflows/lane.yml"),
        "the fan-out runs through the executor"
    );
    for job in ["run", "dependent", "dependent-final"] {
        let with = mapping_field(workflow_job(jobs, job), "with")
            .as_mapping()
            .expect("the lane call passes inputs");
        assert_eq!(
            mapping_field(with, "runner").as_str(),
            Some("${{ matrix.runner || '' }}"),
            "the fan-out loses the lane's runner affinity"
        );
        assert!(
            with.get("isolated-target").is_none(),
            "the fan-out still decides where a lane builds"
        );
        assert_eq!(
            mapping_field(with, "artifact-report").as_str(),
            Some("${{ matrix.artifact.report || '' }}"),
            "the fan-out loses the lane's report"
        );
    }
    assert_eq!(
        job_needs(workflow_job(jobs, "dependent")),
        BTreeSet::from(["select".to_owned(), "run".to_owned()]),
        "a dependent lane runs after the matrix it reads"
    );
    assert_eq!(
        job_needs(workflow_job(jobs, "dependent-final")),
        BTreeSet::from([
            "select".to_owned(),
            "run".to_owned(),
            "dependent".to_owned()
        ]),
        "a lane that reads a dependent lane runs after that turn, not beside it"
    );
    for job in ["dependent", "dependent-final"] {
        let dependent = workflow_job(jobs, job);
        let with = mapping_field(dependent, "with")
            .as_mapping()
            .expect("the dependent lane call passes inputs");
        for (name, value) in [
            ("artifact-name", "${{ matrix.artifact.name || '' }}"),
            ("artifact-path", "${{ matrix.artifact.path || '' }}"),
            ("artifact-when", "${{ matrix.artifact.when || 'always' }}"),
            ("download", "${{ join(matrix.download, '|') }}"),
        ] {
            assert_eq!(
                mapping_field(with, name).as_str(),
                Some(value),
                "the {job} lane loses `{name}`"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn failed_catalog_reads_publish_no_selection_outputs() -> anyhow::Result<()> {
    let workflow = github_workflow("run.yml");
    let render = named_step(
        workflow_job(workflow_jobs(&workflow), "select"),
        "Render the jobs this role schedules",
    );
    let script = mapping_field(render, "run")
        .as_str()
        .expect("the selection step runs a script");
    let temp = tempfile::tempdir()?;
    let outputs = temp.path().join("outputs");
    let calls = temp.path().join("calls");
    let arguments = temp.path().join("arguments");
    let selection = serde_json::json!({
        "matrix": [{"lane": "matrix", "artifact": {"path": "target/a b\"c"}}],
        "dependent": [{"lane": "dependent", "needs": ["matrix"]}]
    });
    for (frozen, priority, select_status) in [
        (false, "false", 0),
        (false, "true", 0),
        (false, "false", 73),
        (false, "true", 73),
        (true, "false", 0),
        (true, "true", 0),
        (true, "false", 73),
        (true, "true", 73),
    ] {
        fs::write(&outputs, "")?;
        fs::write(&calls, "")?;
        let output = Command::new("bash")
            .current_dir(temp.path())
            .args(["-euo", "pipefail", "-c"])
            .arg(format!(
                r#"just() {{
  printf 'call\n' >> "$CALLS"
  printf '%s\n' "$@" > "$SELECT_ARGS"
  printf '%s\n' "$SELECTION"
  return "$SELECT_STATUS"
}}
{script}"#
            ))
            .env("MANUAL_SCOPE", "true")
            .env("PRIORITY", priority)
            .env("PLAN_REQUEST", if frozen { "{}" } else { "" })
            .env("PLAN_POLICY", if frozen { "{}" } else { "" })
            .env("PLAN_GENERATION", if frozen { "generation" } else { "" })
            .env("BASE_SHA", "base")
            .env("ROLE", "quality")
            .env("KIND", "branch")
            .env("ONLY", "all")
            .env("SELECT_STATUS", select_status.to_string())
            .env("SELECTION", selection.to_string())
            .env("CALLS", &calls)
            .env("SELECT_ARGS", &arguments)
            .env("GITHUB_OUTPUT", &outputs)
            .output()?;
        assert_eq!(fs::read_to_string(&calls)?, "call\n");
        let arguments = fs::read_to_string(&arguments)?;
        let arguments: Vec<_> = arguments.lines().collect();
        assert_eq!(
            &arguments[..2],
            ["ci", if frozen { "plan" } else { "lanes" }]
        );
        assert_eq!(arguments.contains(&"--priority"), priority == "true");
        for ordinary_flag in ["--base", "--profile"] {
            assert_eq!(arguments.contains(&ordinary_flag), !frozen);
        }
        if select_status == 0 {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                fs::read_to_string(&outputs)?,
                format!("selection={selection}\n")
            );
        } else {
            assert_eq!(output.status.code(), Some(73), "{output:?}");
            assert_eq!(fs::read_to_string(&outputs)?, "");
        }
    }
    Ok(())
}

#[test]
fn ci_workflows_do_not_capture_or_upload_listening_audio() {
    for directory in [".github/workflows", ".gitlab/ci"] {
        for entry in fs::read_dir(workspace_root().join(directory)).unwrap() {
            let path = entry.unwrap().path();
            if !matches!(
                path.extension().and_then(|value| value.to_str()),
                Some("yml" | "yaml")
            ) {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("Upload test audio"), "{}", path.display());
            assert!(!text.contains(".ci-artifacts/audio"), "{}", path.display());
            assert!(
                !text.contains("KITHARA_AUDIO_ARTIFACT_DIR"),
                "{}",
                path.display()
            );
        }
    }
}

#[test]
fn the_windows_lane_runs_the_backend_the_platform_ships() {
    let workflow = github_workflow("windows.yml");
    let job = workflow_job(workflow_jobs(&workflow), "windows");
    let steps = mapping_field(job, "steps")
        .as_sequence()
        .expect("the lane lists steps");
    let tests = steps
        .iter()
        .filter_map(|step| step.get("run").and_then(Value::as_str))
        .find(|run| run.split_whitespace().any(|arg| arg == "windows-test"))
        .expect("the lane runs the suite");

    assert_eq!(
        tests, "just ci cache-exec windows-test just test run --net-backend=none",
        "the suite takes the default backend, which this guest cannot build"
    );
}

/// xtask builds itself before the lane's first phase. The guest wipes the
/// checkout every run, forcing full rebuilds there. Inside the kept build
/// directory, xtask is reused.
#[test]
fn the_windows_lane_keeps_the_xtask_build_the_guest_keeps() {
    let workflow = github_workflow("windows.yml");
    let env = mapping_field(workflow.as_mapping().expect("workflow is a mapping"), "env")
        .as_mapping()
        .expect("workflow env is a mapping");
    let kept = mapping_field(env, "CARGO_TARGET_DIR")
        .as_str()
        .expect("the lane names the build directory the guest keeps");
    let xtask = mapping_field(env, "KITHARA_XTASK_TARGET")
        .as_str()
        .expect("the lane names where xtask builds itself");
    let bootstrap = mapping_field(env, "KITHARA_BOOTSTRAP_TARGET")
        .as_str()
        .expect("the lane retains the lease-bootstrap build");

    assert!(
        xtask
            .strip_prefix(kept)
            .and_then(|rest| rest.strip_prefix('\\'))
            .is_some_and(|name| !name.is_empty()),
        "xtask builds in `{xtask}`, outside `{kept}`, so the wiped checkout takes it"
    );
    assert!(bootstrap.starts_with(&format!("{kept}\\")));
    assert_ne!(bootstrap, xtask);
    assert!(!bootstrap.starts_with(&format!("{xtask}\\")));
}

#[test]
fn filtered_android_runs_do_not_claim_baseline_acceptance() {
    let workflow = github_workflow("android.yml");
    let job = workflow_job(workflow_jobs(&workflow), "android");
    for label in [&workflow["run-name"], &job["name"]] {
        let label = label.as_str().expect("platform run declares its scope");
        assert!(label.contains("(inputs.filter || '') != ''"));
        assert!(label.contains("diagnostic"));
    }
    assert!(
        workflow["run-name"]
            .as_str()
            .unwrap()
            .contains("not acceptance")
    );
    assert!(
        job["name"]
            .as_str()
            .unwrap()
            .contains("Android baseline on an emulator")
    );
}

#[test]
fn windows_storage_inventory_does_not_require_a_bootstrap_build() {
    let workflow = github_workflow("windows.yml");
    let job = workflow_job(workflow_jobs(&workflow), "diagnostics");
    let storage = first_step(job);
    assert_eq!(
        storage["name"].as_str(),
        Some("Inspect Windows storage without bootstrap")
    );
    assert_eq!(storage["if"].as_str(), Some("${{ inputs.diagnostics }}"));
    let command = storage["run"].as_str().unwrap();
    assert!(command.contains("Get-PSDrive"));
    assert!(command.contains("Get-Process"));
    assert!(command.contains("du.exe"));
    assert!(command.contains("-P -x -h --max-depth=4 C:/kithara-ci"));
    assert!(!command.contains("Remove-Item"));
    for line in command.lines().map(str::trim) {
        assert!(!line.starts_with("just ") && !line.starts_with("cargo "));
    }
    let upload = named_step(job, "Preserve bootstrap storage inventory");
    assert_eq!(
        upload["if"].as_str(),
        Some("${{ always() && inputs.diagnostics }}")
    );
    assert_eq!(
        upload["with"]["path"].as_str(),
        Some("${{ runner.temp }}/windows-storage.txt")
    );
    assert!(
        step_position(job, "Preserve bootstrap storage inventory")
            < step_position(job, "Checkout diagnostics controller")
    );
}

#[test]
fn windows_diagnostics_cannot_schedule_the_acceptance_suite() {
    let workflow = github_workflow("windows.yml");
    let inputs = &workflow["on"]["workflow_dispatch"]["inputs"];
    assert_eq!(inputs["diagnostics"]["type"].as_str(), Some("boolean"));
    assert_eq!(inputs["diagnostics"]["default"].as_bool(), Some(false));
    assert_eq!(inputs["test-filter"]["default"].as_str(), Some(""));
    let suite = workflow_job(workflow_jobs(&workflow), "windows");
    let condition = suite["if"].as_str().unwrap();
    assert!(condition.contains("!inputs.diagnostics"));
    assert!(condition.contains("(inputs.test-filter || '') == ''"));
    let diagnostic = workflow_job(workflow_jobs(&workflow), "diagnostics");
    assert_ne!(diagnostic["name"], suite["name"]);
    let condition = diagnostic["if"].as_str().unwrap();
    assert!(condition.contains("github.actor == github.repository_owner"));
    assert!(condition.contains("vars.KITHARA_WINDOWS_RUNNER_LABELS != ''"));
    assert!(condition.contains("inputs.diagnostics"));
    assert!(
        workflow["run-name"]
            .as_str()
            .unwrap()
            .contains("diagnostics")
    );
}

#[test]
fn windows_runner_context_is_bound_only_after_runner_assignment() {
    let workflow = github_workflow("windows.yml");
    for job in workflow_jobs(&workflow).values() {
        if let Some(env) = job.get("env") {
            assert!(!serde_yaml_ng::to_string(env).unwrap().contains("runner."));
        }
    }
    for (job, step_name) in [
        ("windows", "Run tests"),
        ("diagnostics", "Run diagnostic test selection"),
    ] {
        let steps = workflow_job(workflow_jobs(&workflow), job)["steps"]
            .as_sequence()
            .unwrap();
        let step = steps
            .iter()
            .find(|step| step["name"].as_str() == Some(step_name))
            .unwrap();
        assert!(
            step["env"]["KITHARA_HANG_DUMP_DIR"]
                .as_str()
                .unwrap()
                .contains("runner.temp")
        );
    }
}

const HANG_DUMP_DIR: &str = "KITHARA_HANG_DUMP_DIR";
const HANG_PREKILL: &str = "KITHARA_HANG_PREKILL_SECS";

/// Why a Linux lane would lose its hang dumps or mix in another job's.
///
/// A step naming a dump directory or pre-kill dump writes dumps. They belong
/// in the job checkout and lane artifact. The checkout's `target` links into a
/// lane slot released before upload and reused later.
fn hang_dump_violations(name: &str, lane: &toml::Value) -> Vec<String> {
    let uploaded: Vec<&Path> = lane
        .get("artifact")
        .and_then(|artifact| artifact.get("path"))
        .and_then(toml::Value::as_str)
        .into_iter()
        .flat_map(str::lines)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(Path::new)
        .collect();
    let mut violations = Vec::new();
    for env in lane
        .get("steps")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|step| step.get("env"))
    {
        let Some(dir) = env.get(HANG_DUMP_DIR).and_then(toml::Value::as_str) else {
            if env.get(HANG_PREKILL).is_some() {
                violations.push(format!(
                    "`{name}` arms the pre-kill dump without {HANG_DUMP_DIR}"
                ));
            }
            continue;
        };
        let Some(relative) = dir.strip_prefix("{root}/").map(Path::new) else {
            violations.push(format!(
                "`{name}` writes hang dumps outside its checkout: {dir}"
            ));
            continue;
        };
        if relative.starts_with("target") {
            violations.push(format!(
                "`{name}` writes hang dumps into the shared build slot: {dir}"
            ));
        }
        if !uploaded.iter().any(|path| relative.starts_with(path)) {
            violations.push(format!(
                "`{name}` does not upload its hang dumps from {}",
                relative.display()
            ));
        }
    }
    violations
}

fn runs_on_linux(lane: &toml::Value) -> bool {
    match lane.get("os") {
        Some(toml::Value::String(os)) => os == "linux",
        Some(toml::Value::Array(os)) => os.iter().any(|os| os.as_str() == Some("linux")),
        _ => false,
    }
}

#[test]
fn every_linux_lane_uploads_its_own_hang_dumps() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("the catalog is a table");

    let mut writers = BTreeSet::new();
    let mut violations = Vec::new();
    for (name, lane) in lanes.iter().filter(|(_, lane)| runs_on_linux(lane)) {
        let writes = lane
            .get("steps")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|step| step.get("env"))
            .any(|env| env.get(HANG_DUMP_DIR).is_some() || env.get(HANG_PREKILL).is_some());
        if writes {
            writers.insert(name.as_str());
        }
        violations.extend(hang_dump_violations(name, lane));
    }

    assert!(!writers.is_empty(), "no Linux lane writes hang dumps");
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn a_linux_lane_that_loses_or_mixes_its_hang_dumps_is_named() {
    for (lane, expected) in [
        (
            r#"
            artifact = { name = "dumps", path = ".ci-artifacts/hang", when = "failure" }
            steps = [{ args = ["test", "run"], env = { KITHARA_HANG_DUMP_DIR = "{root}/.ci-artifacts/hang", KITHARA_HANG_PREKILL_SECS = "110" } }]
            "#,
            None,
        ),
        (
            r#"
            artifact = { name = "dumps", path = ".ci-artifacts/hang", when = "failure" }
            steps = [{ args = ["test", "run"], env = { KITHARA_HANG_PREKILL_SECS = "110" } }]
            "#,
            Some("arms the pre-kill dump without KITHARA_HANG_DUMP_DIR"),
        ),
        (
            r#"
            artifact = { name = "dumps", path = "target/hang", when = "failure" }
            steps = [{ args = ["test", "run"], env = { KITHARA_HANG_DUMP_DIR = "{root}/target/hang" } }]
            "#,
            Some("writes hang dumps into the shared build slot"),
        ),
        (
            r#"
            artifact = { name = "dumps", path = ".ci-artifacts/hang", when = "failure" }
            steps = [{ args = ["test", "run"], env = { KITHARA_HANG_DUMP_DIR = "/tmp/hang" } }]
            "#,
            Some("writes hang dumps outside its checkout"),
        ),
        (
            r#"
            artifact = { name = "dumps", path = ".ci-artifacts/junit", when = "failure" }
            steps = [{ args = ["test", "run"], env = { KITHARA_HANG_DUMP_DIR = "{root}/.ci-artifacts/hang" } }]
            "#,
            Some("does not upload its hang dumps"),
        ),
        (
            r#"
            steps = [{ args = ["test", "run"], env = { KITHARA_HANG_DUMP_DIR = "{root}/.ci-artifacts/hang" } }]
            "#,
            Some("does not upload its hang dumps"),
        ),
    ] {
        let lane: toml::Value = toml::from_str(lane).expect("the case is valid TOML");
        let violations = hang_dump_violations("case", &lane);
        match expected {
            None => assert!(violations.is_empty(), "{violations:#?}"),
            Some(expected) => assert!(
                violations
                    .iter()
                    .any(|violation| violation.contains(expected)),
                "expected `{expected}` in {violations:#?}"
            ),
        }
    }
}

#[test]
fn windows_filtered_probes_route_lane_load_and_repetitions_to_the_harness() {
    let workflow = github_workflow("windows.yml");
    let inputs = &workflow["on"]["workflow_dispatch"]["inputs"];
    for (name, kind, default) in [
        ("test-lane", "string", "workspace"),
        ("test-load", "choice", "off"),
    ] {
        assert_eq!(inputs[name]["type"].as_str(), Some(kind));
        assert_eq!(inputs[name]["default"].as_str(), Some(default));
    }
    assert_eq!(inputs["test-count"]["type"].as_str(), Some("number"));
    assert_eq!(inputs["test-count"]["default"].as_u64(), Some(1));
    assert_eq!(
        inputs["test-load"]["options"],
        serde_yaml_ng::to_value(["off", "on"]).unwrap()
    );
    let job = workflow_job(workflow_jobs(&workflow), "diagnostics");
    for (variable, input) in [
        ("TEST_LANE", "test-lane"),
        ("TEST_LOAD", "test-load"),
        ("TEST_COUNT", "test-count"),
    ] {
        assert_eq!(
            job["env"][variable].as_str(),
            Some(format!("${{{{ inputs.{input} }}}}").as_str())
        );
    }
    assert_eq!(
        job["env"]["TEST_THREADS"].as_str(),
        Some("${{ inputs.test-load == 'on' && '1' || 'num-cpus' }}")
    );
    let run = named_step(job, "Run diagnostic test selection")["run"]
        .as_str()
        .unwrap();
    for argument in [
        "\"--lane=$env:TEST_LANE\"",
        "\"--load=$env:TEST_LOAD\"",
        "\"--stress-count=$env:TEST_COUNT\"",
        "\"--test-threads=$env:TEST_THREADS\"",
        "--profile=ci",
        "--retries=0",
    ] {
        assert!(run.split_whitespace().any(|arg| arg == argument));
    }
    assert_eq!(
        named_step(
            workflow_job(workflow_jobs(&workflow), "windows"),
            "Run tests"
        )["run"]
            .as_str(),
        Some("just ci cache-exec windows-test just test run --net-backend=none")
    );
    let upload = named_step(job, "Upload probe evidence")["with"]["path"]
        .as_str()
        .unwrap();
    assert!(
        upload.contains(
            "${{ runner.temp }}/windows-diagnostics-controller/target/nextest/ci/junit.xml"
        )
    );
    assert!(
        upload.contains(
            "${{ runner.temp }}/windows-diagnostics-controller/.ci-artifacts/cache/github-"
        )
    );
}

#[test]
fn windows_jobs_explicitly_assign_review_trust_before_bootstrap() {
    let workflow = github_workflow("windows.yml");
    assert_eq!(
        workflow["env"]["KITHARA_CACHE_TRUST"].as_str(),
        Some("review")
    );
}

#[test]
fn windows_compiler_cache_installs_paired_kache_binaries() {
    let root = workflows_dir().join("../..");
    let cache = fs::read_to_string(root.join(".config/windows/cache.ps1")).unwrap();
    assert!(cache.contains("Expand-Archive -LiteralPath $archive -DestinationPath $extract"));
    for binary in [
        "kache.exe",
        "kache-engine.exe",
        "kache-cl.exe",
        "kache-clang-cl.exe",
    ] {
        assert!(cache.contains(&format!("'{binary}'")));
    }
    assert!(cache.contains("Copy-Item -LiteralPath \"$extract\\$binary\""));
    assert!(cache.contains("Test-Path -LiteralPath \"$bin\\$binary\" -PathType Leaf"));
    let version = cache.find("& \"$bin\\kache.exe\" --version").unwrap();
    let stats = cache.find("& \"$bin\\kache.exe\" stats --json").unwrap();
    assert!(version < stats);
    for key in [
        "RUSTC_WRAPPER",
        "CMAKE_C_COMPILER_LAUNCHER",
        "CMAKE_CXX_COMPILER_LAUNCHER",
    ] {
        assert!(cache.contains(&format!("$cacheEnvironment['{key}'] = 'kache'")));
    }
    let workflow = github_workflow("windows.yml");
    for key in [
        "CC",
        "CXX",
        "CC_x86_64_pc_windows_msvc",
        "CXX_x86_64_pc_windows_msvc",
        "CMAKE_C_COMPILER_LAUNCHER",
        "CMAKE_CXX_COMPILER_LAUNCHER",
    ] {
        assert!(workflow["env"][key].is_null());
        assert!(!cache.contains(&format!("$cacheEnvironment['{key}'] = 'sccache")));
    }
}

#[test]
fn windows_provision_enables_fallback_after_installing_cargo_tools() {
    let provision =
        fs::read_to_string(workflows_dir().join("../../.config/windows/provision.ps1")).unwrap();
    let tools = provision
        .find("foreach ($tool in $settings.cargo_tools.PSObject.Properties)")
        .unwrap();
    let verify = provision
        .find("}\n$sccacheVersion = & sccache --version")
        .unwrap();
    let machine = provision
        .find("SetEnvironmentVariable('KACHE_FALLBACK', 'sccache', 'Machine')")
        .unwrap();
    let process = provision
        .find("SetEnvironmentVariable('KACHE_FALLBACK', 'sccache', 'Process')")
        .unwrap();
    let stop = provision.find("& kache daemon stop").unwrap();
    assert!(tools < verify && verify < machine && machine < process && process < stop);
    assert!(
        provision[verify..machine]
            .contains("$sccacheVersion.Trim() -ne \"sccache $($settings.cargo_tools.sccache)\"")
    );
    assert!(provision[verify..machine].contains("$LASTEXITCODE -ne 0"));
}

#[test]
fn windows_and_other_hosts_install_the_compiler_cache_binary_pair() {
    let root = workflows_dir().join("../..");
    let image = fs::read_to_string(root.join("docker/ci.Dockerfile")).unwrap();
    let cache = fs::read_to_string(root.join("docker/ci-cache.Dockerfile")).unwrap();
    let mac = fs::read_to_string(root.join("xtask/src/ci/host/mac/toolchain.rs")).unwrap();
    let extract = image.find("tar -xzf /tmp/kache.tar.gz -C /usr/local/bin kache kache-engine kache-cl kache-clang-cl").unwrap();
    let version = image.find("&& kache --version").unwrap();
    assert!(extract < version);
    assert!(cache.contains("COPY --from=tools /usr/local/bin/kache* /usr/local/bin/"));
    let install = mac
        .split("fn install_cargo_tools(&self)")
        .nth(1)
        .unwrap()
        .split("fn install_android")
        .next()
        .unwrap();
    for binary in ["kache", "kache-engine", "kache-cl", "kache-clang-cl"] {
        assert!(install.contains(&format!("\"{binary}\"")));
    }
}

#[test]
fn windows_diagnostics_preserve_old_evidence_before_a_scoped_probe() {
    let workflow = github_workflow("windows.yml");
    let diagnostic = workflow_job(workflow_jobs(&workflow), "diagnostics");
    let steps = diagnostic["steps"].as_sequence().unwrap();
    let index = |name| {
        steps
            .iter()
            .position(|step| step["name"].as_str() == Some(name))
            .unwrap()
    };
    let capture = index("Capture existing Windows evidence");
    let upload = index("Preserve existing Windows evidence");
    let controller = index("Checkout diagnostics controller");
    let isolate = index("Isolate diagnostics Cargo workspace");
    let probe = index("Run diagnostic test selection");
    assert!(controller < isolate && isolate < capture && capture < upload && upload < probe);
    assert_eq!(
        steps[controller]["with"]["path"].as_str(),
        Some("diagnostics-controller")
    );
    assert_eq!(
        steps[controller]["with"]["persist-credentials"].as_bool(),
        Some(false)
    );
    assert_eq!(
        steps[isolate]["run"].as_str(),
        Some(
            "[System.IO.Directory]::Move(\"$env:GITHUB_WORKSPACE/diagnostics-controller\", \"$env:RUNNER_TEMP/windows-diagnostics-controller\")"
        )
    );
    assert_eq!(
        steps[capture]["run"].as_str(),
        Some("just ci windows-diagnostics --output \"$env:RUNNER_TEMP/windows-diagnostics\"")
    );
    assert_eq!(
        steps[probe]["run"].as_str(),
        Some(
            "just ci cache-exec windows-diagnostic just test run --net-backend=none \"--narrow=$env:TEST_FILTER\" \"--lane=$env:TEST_LANE\" \"--load=$env:TEST_LOAD\" \"--stress-count=$env:TEST_COUNT\" \"--test-threads=$env:TEST_THREADS\" --profile=ci --retries=0"
        )
    );
    assert_eq!(
        steps[probe]["env"]["KITHARA_FLASH_SYNC_TRACE"].as_str(),
        Some("1")
    );
    let acceptance = named_step(
        workflow_job(workflow_jobs(&workflow), "windows"),
        "Run tests",
    );
    assert!(acceptance["env"].get("KITHARA_FLASH_SYNC_TRACE").is_none());
    for index in [capture, index("Verify probe compiler cache"), probe] {
        assert_eq!(
            steps[index]["working-directory"].as_str(),
            Some("${{ runner.temp }}/windows-diagnostics-controller")
        );
    }
    for index in [index("Verify probe compiler cache"), probe] {
        assert!(
            steps[index]["if"]
                .as_str()
                .unwrap()
                .contains("inputs.test-filter")
        );
    }
    assert_eq!(
        steps
            .iter()
            .filter(|step| step
                .get("uses")
                .and_then(Value::as_str)
                .is_some_and(|uses| uses.starts_with("actions/checkout@")))
            .count(),
        1
    );
    assert_eq!(
        steps[index("Upload probe evidence")]["if"].as_str(),
        Some("always()")
    );
}

/// The guest carries `FFmpeg` and libclang, and the build scripts find them only
/// through these. Without `FFMPEG_DIR` the crate falls through to vcpkg and
/// then pkg-config, the guest has neither; without `LIBCLANG_PATH` bindgen
/// loads no library. Either way a build script panics before a single test
/// runs. Where they sit is decided by the script that installs them, so that
/// script says it, machine-wide, the way it says where Monkey's Audio is. The
/// libraries were once installed by hand and repository variables named
/// where; rebuilding the guest took the libraries and left the variables
/// pointing at nothing.
#[test]
fn the_guest_alone_says_where_its_libraries_are() {
    let workflow = github_workflow("windows.yml");
    let job = workflow_job(workflow_jobs(&workflow), "windows");
    let provision = fs::read_to_string(
        workflows_dir()
            .join("../../.config/windows/provision.ps1")
            .as_path(),
    )
    .expect("the guest's provisioning script is readable");

    for name in ["FFMPEG_DIR", "LIBCLANG_PATH"] {
        assert!(
            job.get("env").and_then(|env| env.get(name)).is_none(),
            "the lane restates `{name}`, which the guest already says"
        );
        assert!(
            provision.lines().any(|line| {
                line.contains(&format!("SetEnvironmentVariable('{name}',"))
                    && line.contains("'Machine'")
            }),
            "the guest's provisioning never says where `{name}` points"
        );
    }
}

/// Provisioning writes to the machine serving the fleet, so pushes never start
/// it. Operators start it by hand on that machine, one pass at a time.
#[test]
fn the_host_provisions_itself_only_when_someone_asks_it_to() {
    let workflow = github_workflow("host.yml");
    let triggers = mapping_field(workflow.as_mapping().expect("workflow is a mapping"), "on")
        .as_mapping()
        .expect("workflow triggers are a mapping");
    let triggers: BTreeSet<&str> = triggers
        .keys()
        .map(|key| key.as_str().expect("a trigger is named"))
        .collect();
    assert_eq!(triggers, BTreeSet::from(["workflow_dispatch"]));

    let job = workflow_job(workflow_jobs(&workflow), "provision");
    // A throwaway runner container holds neither the Docker daemon that keeps
    // the images nor the systemd that owns the units.
    assert_eq!(
        mapping_field(job, "runs-on").as_str(),
        Some("${{ vars.KITHARA_HOST_RUNNER_LABEL }}")
    );
    assert_eq!(
        workflow_concurrency(&workflow)
            .get("cancel-in-progress")
            .and_then(Value::as_bool),
        Some(false),
        "a second pass would rebuild what the first is installing against"
    );
}

#[test]
fn the_host_can_build_the_toolchain_without_provisioning_services() {
    let workflow = github_workflow("host.yml");
    let operation = &workflow["on"]["workflow_dispatch"]["inputs"]["operation"];
    assert_eq!(operation["type"].as_str(), Some("choice"));
    assert_eq!(operation["default"].as_str(), Some("provision"));
    assert_eq!(
        operation["options"],
        serde_yaml_ng::from_str::<Value>("[provision, toolchain-image, runner-image]").unwrap()
    );
    let job = workflow_job(workflow_jobs(&workflow), "provision");
    let steps = mapping_field(job, "steps").as_sequence().unwrap();
    for (command, condition) in [
        (
            "cargo run --locked -p xtask --bin xtask -- ci host provision",
            "${{ inputs.operation == 'provision' }}",
        ),
        (
            "cargo run --locked -p xtask --bin xtask -- ci host linux image toolchain",
            "${{ inputs.operation == 'toolchain-image' }}",
        ),
        (
            "cargo run --locked -p xtask --bin xtask -- ci host linux image runner",
            "${{ inputs.operation == 'runner-image' }}",
        ),
    ] {
        let step = steps
            .iter()
            .find(|step| step["run"].as_str() == Some(command))
            .expect("explicit host operation");
        assert_eq!(step["if"].as_str(), Some(condition));
    }
}

#[test]
fn declared_lanes_receive_zvuk_fixture_tokens_without_drm_cipher_key() {
    const FIXTURE_TOKENS: [&str; 2] = [
        "KITHARA_DRM_PROD_AUTH_TOKEN",
        "KITHARA_DRM_PROD_SP_ZV_TOKEN",
    ];
    const FORBIDDEN_KEY: &str = "KITHARA_DRM_PROD_KEY";

    for workflow_name in ["ci.yml", "run.yml", "lane.yml"] {
        let workflow = github_workflow(workflow_name);
        let call = mapping_field(
            mapping_field(workflow.as_mapping().expect("workflow mapping"), "on")
                .as_mapping()
                .expect("on mapping"),
            "workflow_call",
        )
        .as_mapping()
        .expect("workflow_call mapping");
        let secrets = mapping_field(call, "secrets")
            .as_mapping()
            .expect("workflow_call.secrets mapping");
        assert!(
            !secrets.contains_key(FORBIDDEN_KEY),
            "{workflow_name} must not accept {FORBIDDEN_KEY}"
        );
        for token in FIXTURE_TOKENS {
            let spec = mapping_field(secrets, token)
                .as_mapping()
                .unwrap_or_else(|| panic!("{workflow_name} secret `{token}` must be a mapping"));
            assert_eq!(
                spec.get("required").and_then(Value::as_bool),
                Some(false),
                "{workflow_name} secret `{token}` must be optional"
            );
        }
    }

    for (workflow_name, job_names) in [
        ("ci.yml", &["lanes", "deep", "platforms", "quality"][..]),
        (
            "dispatch.yml",
            &["gate", "platforms", "deep", "mutants", "quality"][..],
        ),
        ("run.yml", &["run", "dependent"][..]),
    ] {
        let workflow = github_workflow(workflow_name);
        let jobs = workflow_jobs(&workflow);
        for &job_name in job_names {
            let job = workflow_job(jobs, job_name);
            let secrets = mapping_field(job, "secrets")
                .as_mapping()
                .unwrap_or_else(|| panic!("{workflow_name} job `{job_name}` must map secrets"));
            assert!(
                !secrets.contains_key(FORBIDDEN_KEY),
                "{workflow_name} job `{job_name}` must not forward {FORBIDDEN_KEY}"
            );
            for token in FIXTURE_TOKENS {
                let expected = format!("${{{{ secrets.{token} }}}}");
                assert_eq!(
                    mapping_field(secrets, token).as_str(),
                    Some(expected.as_str()),
                    "{workflow_name} job `{job_name}` must forward {token}"
                );
            }
        }
    }

    let lane = github_workflow("lane.yml");
    let run_step = named_step(workflow_job(workflow_jobs(&lane), "run"), "Run the lane");
    let env = mapping_field(run_step, "env")
        .as_mapping()
        .expect("Run the lane env mapping");
    assert!(
        !env.contains_key(FORBIDDEN_KEY),
        "lane.yml must not expose {FORBIDDEN_KEY}"
    );
    for token in FIXTURE_TOKENS {
        let expected = format!("${{{{ secrets.{token} }}}}");
        assert_eq!(
            mapping_field(env, token).as_str(),
            Some(expected.as_str()),
            "lane.yml Run the lane must expose {token}"
        );
    }
}

#[test]
fn dispatch_verifies_the_plan_before_any_caller_admission_flags_are_used() {
    let workflow = github_workflow("dispatch.yml");
    let jobs = workflow_jobs(&workflow);
    let verify = workflow_job(jobs, "verify-plan");
    assert!(!verify.contains_key("if"));
    assert!(!verify.contains_key("needs"));
    assert_eq!(
        mapping_field(verify, "runs-on").as_str(),
        Some("ubuntu-latest")
    );
    let step = named_step(verify, "Verify frozen frontend admission");
    let step_if = mapping_field(step, "if").as_str().unwrap();
    for input in ["inputs.plan", "inputs.plan-request", "inputs.plan-policy"] {
        assert!(step_if.contains(input), "verify-plan must guard {input}");
    }
    let script = mapping_field(step, "run").as_str().unwrap();
    assert!(script.contains("--verify-projection .ci-artifacts/plan/supplied.json"));
    assert!(script.contains("--write-compact .ci-artifacts/plan/compact.json"));
    assert!(script.contains("--write-graph .ci-artifacts/plan/graph.md"));
    assert!(script.contains("cat .ci-artifacts/plan/graph.md >> \"$GITHUB_STEP_SUMMARY\""));
    assert!(script.contains(
        r#"if [ -z "$PLAN_REQUEST" ] || [ -z "$PLAN_POLICY" ] || [ -z "$PLAN_PROJECTION" ]; then"#
    ));
    let retain = named_step(verify, "Retain verified plan contract");
    assert_action_repository(retain, "actions/upload-artifact");
    let paths = mapping_field(mapping_field(retain, "with").as_mapping().unwrap(), "path")
        .as_str()
        .unwrap();
    assert!(
        paths
            .lines()
            .any(|path| path == ".ci-artifacts/plan/graph.md")
    );
    for job in workflow_job_names(jobs) {
        if job != "verify-plan" {
            let def = workflow_job(jobs, &job);
            assert!(job_needs(def).contains("verify-plan"), "{job}");
            let cond = mapping_field(def, "if").as_str().unwrap();
            assert!(
                cond.contains("needs.verify-plan.outputs.plan"),
                "{job} must derive admission from verify-plan output"
            );
            assert!(
                !cond.contains("inputs.plan"),
                "{job} must not read unverified inputs.plan directly"
            );
        }
    }
    let run_wf = github_workflow("run.yml");
    let select = workflow_job(workflow_jobs(&run_wf), "select");
    let render = named_step(select, "Render the jobs this role schedules");
    let render_script = mapping_field(render, "run").as_str().unwrap();
    assert!(render_script.contains(
        r#"if [ -z "$PLAN_REQUEST" ] || [ -z "$PLAN_POLICY" ] || [ -z "$PLAN_GENERATION" ]; then"#
    ));
    assert!(render_script.contains(r#"--generation "$PLAN_GENERATION""#));
}

fn assert_timeout_override_vars(env: &Mapping, context: &str) {
    for (name, expected) in [
        (
            "KITHARA_TEST_FLASH_TIMEOUT_SECS",
            "${{ vars.KITHARA_TEST_FLASH_TIMEOUT_SECS }}",
        ),
        (
            "KITHARA_TEST_QUICK_TIMEOUT_SECS",
            "${{ vars.KITHARA_TEST_QUICK_TIMEOUT_SECS }}",
        ),
        (
            "KITHARA_TEST_LONG_TIMEOUT_SECS",
            "${{ vars.KITHARA_TEST_LONG_TIMEOUT_SECS }}",
        ),
        (
            "KITHARA_TEST_HEAVY_TIMEOUT_SECS",
            "${{ vars.KITHARA_TEST_HEAVY_TIMEOUT_SECS }}",
        ),
        (
            "KITHARA_TEST_NETWORK_TIMEOUT_SECS",
            "${{ vars.KITHARA_TEST_NETWORK_TIMEOUT_SECS }}",
        ),
    ] {
        assert_eq!(
            mapping_field(env, name).as_str(),
            Some(expected),
            "{context} missing {name}"
        );
    }
}

#[test]
fn test_workflows_forward_timeout_override_vars() {
    for (workflow_name, job_name, step_name) in [
        ("lane.yml", "run", "Run the lane"),
        (
            "ui.yml",
            "test",
            "Run every UI test and photograph both hosts",
        ),
        ("windows.yml", "windows", "Run tests"),
        (
            "windows.yml",
            "diagnostics",
            "Run diagnostic test selection",
        ),
        (
            "android.yml",
            "android",
            "Run instrumentation and Rust tests",
        ),
        ("stress.yml", "execute", "Execute the stress run"),
    ] {
        let workflow = github_workflow(workflow_name);
        let job = workflow_job(workflow_jobs(&workflow), job_name);
        let step = named_step(job, step_name);
        let env = mapping_field(step, "env")
            .as_mapping()
            .expect("step env is a mapping");
        assert_timeout_override_vars(env, &format!("{workflow_name}::{job_name}::{step_name}"));
    }
}
