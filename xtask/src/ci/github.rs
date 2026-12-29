use std::{env, fs::OpenOptions, io, io::Write};

use serde_json::Value;

#[derive(Clone, Copy)]
struct AuthorizeRequest<'a> {
    event: &'a str,
    actor: &'a str,
    owner: &'a str,
    labels: &'a str,
    head_sha: &'a str,
    expected_sha: &'a str,
    plan: &'a str,
}

/// Evaluate a hosted CI gate using the workflow's environment.
///
/// # Errors
/// Rejects missing or malformed inputs, unauthorized actors and unsuccessful required jobs.
pub fn run(mode: &str) -> io::Result<()> {
    match mode {
        "authorize" => authorize(AuthorizeRequest {
            event: &input("EVENT_NAME")?,
            actor: &input("ACTOR")?,
            owner: &input("OWNER")?,
            labels: &input("RUNNER_LABELS")?,
            head_sha: &input("GITHUB_SHA")?,
            expected_sha: &input("EXPECTED_SHA")?,
            plan: &verified_plan()?,
        }),
        "planned-kind" => {
            let plan = native_plan(&verified_plan()?)?
                .ok_or_else(|| io::Error::other("missing verified bridge plan"))?;
            let selection = planned_kind(
                &plan,
                &input("REPOSITORY")?,
                &input("GITHUB_SHA")?,
                &input("SOURCE_TREE")?,
            )?;
            publish_selection(
                selection,
                false,
                &input("BASE_REPOSITORY")?,
                &input("GITHUB_OUTPUT")?,
            )
        }
        "kind" => publish_kind(
            &input("PULLS")?,
            &input("BASE_REPOSITORY")?,
            &input("GITHUB_OUTPUT")?,
        ),
        "required" => required(
            &input("RESULTS")?,
            &input("REQUIRED_LANES")?,
            &input("READY_UI_REQUIRED")?,
            &verified_plan()?,
        ),
        _ => Err(io::Error::other(
            "expected GitHub gate authorize, kind, planned-kind or required",
        )),
    }
}

fn input(name: &str) -> io::Result<String> {
    env::var(name).map_err(|error| io::Error::other(format!("{name}: {error}")))
}

/// Only the hosted request/policy resolver writes this file. Workflow inputs
/// never become admission authority in the bootstrap gate.
fn verified_plan() -> io::Result<String> {
    let path = env::var("KITHARA_VERIFIED_PLAN").unwrap_or_default();
    if path.is_empty() {
        return Ok(String::new());
    }
    std::fs::read_to_string(path)
}

fn is_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn authorize(request: AuthorizeRequest<'_>) -> io::Result<()> {
    let authorized = match request.event {
        "push" => true,
        "workflow_dispatch" => request.actor == request.owner,
        _ => false,
    };
    if !authorized || request.actor.is_empty() || request.owner.is_empty() {
        return Err(io::Error::other(format!(
            "CI requires a repository push or an owner workflow_dispatch, \
             got {:?} by {:?} for {:?}",
            request.event, request.actor, request.owner
        )));
    }
    if request.head_sha.is_empty() {
        return Err(io::Error::other("CI requires non-empty GITHUB_SHA"));
    }
    if !request.expected_sha.is_empty() {
        if !is_sha(request.expected_sha) {
            return Err(io::Error::other(format!(
                "CI expected_sha {:?} is not a 40-character hexadecimal SHA",
                request.expected_sha
            )));
        }
        if request.head_sha != request.expected_sha {
            return Err(io::Error::other(format!(
                "CI expected commit {:?}, got {:?}",
                request.expected_sha, request.head_sha
            )));
        }
    }
    let plan = native_plan(request.plan)?;
    if plan.as_ref().is_some_and(|plan| {
        plan["plan"]["providers"]["github"]
            .as_array()
            .is_some_and(Vec::is_empty)
    }) {
        return Ok(());
    }
    let labels: Vec<String> = serde_json::from_str(request.labels)
        .map_err(|error| io::Error::other(format!("KITHARA_RUNNER_LABELS: {error}")))?;
    if labels.is_empty() || labels.iter().any(String::is_empty) {
        return Err(io::Error::other(
            "KITHARA_RUNNER_LABELS must be a non-empty JSON array of non-empty strings",
        ));
    }
    Ok(())
}

fn native_plan(raw: &str) -> io::Result<Option<Value>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let plan: Value = serde_json::from_str(raw).map_err(io::Error::other)?;
    if plan["provider"] != "github"
        || !plan["admission"].is_object()
        || !plan["plan"]["providers"]["github"].is_array()
        || !plan["plan"]["generation"].as_str().is_some_and(|value| {
            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    {
        return Err(io::Error::other("a frozen GitHub projection is required"));
    }
    Ok(Some(plan))
}

fn required(results: &str, lanes: &str, ready_ui: &str, raw_plan: &str) -> io::Result<()> {
    let results: serde_json::Map<String, Value> = serde_json::from_str(results)
        .map_err(|error| io::Error::other(format!("RESULTS: {error}")))?;
    let lanes: Vec<&str> = lanes.split_whitespace().collect();
    let ui = lanes.contains(&"all") || lanes.contains(&"deep-ui") || ready_ui == "true";
    let android = lanes.contains(&"all") || lanes.contains(&"android-test");
    let plan = native_plan(raw_plan)?;
    if let Some(plan) = &plan {
        for (binding, admitted) in plan["admission"].as_object().into_iter().flatten() {
            if let Some(job) = binding.strip_prefix(".github/workflows/ci.yml::")
                && admitted == true
                && !results.contains_key(job)
            {
                return Err(io::Error::other(format!(
                    "missing declared CI result {job}"
                )));
            }
        }
        if !results.contains_key("authorize") {
            return Err(io::Error::other("missing hosted authorization result"));
        }
    }
    let mut incomplete = Vec::new();
    for (name, job) in results {
        let result = job["result"]
            .as_str()
            .ok_or_else(|| io::Error::other(format!("missing result for CI job {name}")))?;
        let optional = if name != "authorize"
            && let Some(plan) = &plan
        {
            plan["admission"][format!(".github/workflows/ci.yml::{name}")].as_bool() == Some(false)
        } else {
            match name.as_str() {
                "deep" | "platforms" | "quality" => lanes.is_empty(),
                "ui" => !ui,
                "android" => !android,
                _ => false,
            }
        };
        if result != "success" && !(result == "skipped" && optional) {
            incomplete.push(format!("{name}={result}"));
        }
    }
    if !incomplete.is_empty() {
        return Err(io::Error::other(format!(
            "required CI jobs did not execute successfully: {}",
            incomplete.join(", ")
        )));
    }
    Ok(())
}

/// The contents of the one fenced block a pull request description marks
/// `kithara-tests`, or none when it carries no such block.
///
/// # Errors
/// Rejects a second block or an unclosed block. Either case means the author
/// asked for something this parser cannot read.
pub fn pr_tests_block(body: &str) -> io::Result<Option<String>> {
    let mut found = None;
    let mut lines = body.lines().map(|line| line.trim_end_matches('\r'));
    while let Some(line) = lines.next() {
        let Some(info) = line.trim_start().strip_prefix("```") else {
            continue;
        };
        let opened_here = info.trim() == "kithara-tests";
        let mut contents = Vec::new();
        let mut closed = false;
        for inner in lines.by_ref() {
            if inner.trim() == "```" {
                closed = true;
                break;
            }
            contents.push(inner);
        }
        if !opened_here {
            continue;
        }
        if !closed {
            return Err(io::Error::other(
                "the pull request's kithara-tests block is never closed",
            ));
        }
        if found.is_some() {
            return Err(io::Error::other(
                "the pull request carries a second kithara-tests block; keep one",
            ));
        }
        found = Some(contents.join("\n"));
    }
    Ok(found)
}

type PullSelection = (&'static str, Option<String>, Option<String>);

/// Computes the pipeline kind from open `pulls` (GitHub API JSON), draft test
/// block, and base revision. A ready pull request is `merge-request`; a draft
/// or none is `branch`.
fn pull_kind(pulls: &[Value]) -> io::Result<PullSelection> {
    if let Some(ready) = pulls
        .iter()
        .find(|pull| pull["draft"] == Value::Bool(false))
    {
        return Ok(("merge-request", None, Some(pull_base_sha(ready)?)));
    }
    let base = pulls.first().map(pull_base_sha).transpose()?;
    let mut block = None;
    for pull in pulls {
        let body = pull["body"].as_str().unwrap_or_default();
        if let Some(found) = pr_tests_block(body)? {
            if block.is_some() {
                return Err(io::Error::other(
                    "more than one open pull request for this branch carries a kithara-tests block",
                ));
            }
            block = Some(found);
        }
    }
    Ok(("branch", block, base))
}

fn pull_base_sha(pull: &Value) -> io::Result<String> {
    pull.pointer("/base/sha")
        .and_then(Value::as_str)
        .filter(|sha| !sha.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("open pull request has no base SHA"))
}

fn planned_kind(
    projection: &Value,
    repository: &str,
    head: &str,
    tree: &str,
) -> io::Result<PullSelection> {
    let plan = &projection["plan"];
    let request = &plan["request"];
    let identity = &request["identity"];
    let base = identity["base"]
        .as_str()
        .filter(|sha| is_sha(sha))
        .ok_or_else(|| io::Error::other("missing recorded base"))?;
    if identity["repository"] != repository
        || identity["head"] != head
        || !is_sha(head)
        || identity["policy_revision"] != base
    {
        return Err(io::Error::other(
            "bridge plan does not match the authorized source",
        ));
    }
    let source = &identity["expected_trees"]["source-head"];
    let assigned = plan["providers"]["github"]
        .as_array()
        .is_some_and(|jobs| !jobs.is_empty());
    if (assigned || !source.is_null()) && (!is_sha(tree) || source != tree) {
        return Err(io::Error::other(
            "bridge source tree does not match the checkout",
        ));
    }
    let (kind, block) = match request["kind"].as_str() {
        Some("branch") => ("branch", request["draft_tests"].as_str().map(str::to_owned)),
        Some("merge-request") if request["draft_tests"].is_null() => ("merge-request", None),
        _ => return Err(io::Error::other("invalid bridge review scope")),
    };
    Ok((kind, block, Some(base.to_owned())))
}

/// Writes the kind, priority, draft test block, and comparison base as step outputs.
fn publish_kind(pulls: &str, upstream: &str, output: &str) -> io::Result<()> {
    let pulls: Vec<Value> =
        serde_json::from_str(pulls).map_err(|error| io::Error::other(format!("PULLS: {error}")))?;
    let selection = pull_kind(&pulls)?;
    let priority = pulls.iter().any(|pull| {
        pull["labels"]
            .as_array()
            .is_some_and(|labels| labels.iter().any(|label| label["name"] == "ci-priority"))
    });
    publish_selection(selection, priority, upstream, output)
}

fn publish_selection(
    (kind, block, base): PullSelection,
    priority: bool,
    upstream: &str,
    output: &str,
) -> io::Result<()> {
    let block = block.unwrap_or_default();
    let base_repository = base
        .as_ref()
        .map(|_| format!("base-repository={upstream}\n"))
        .unwrap_or_default();
    let base = base.unwrap_or_default();
    let delimiter = format!("KITHARA_PR_TESTS_{}", block.len());
    if block.lines().any(|line| line == delimiter) {
        return Err(io::Error::other(
            "draft block contains the output delimiter",
        ));
    }
    let mut file = OpenOptions::new().append(true).open(output)?;
    write!(
        file,
        "kind={kind}\npriority={priority}\nbase-sha={base}\n{base_repository}pr-tests<<{delimiter}\n{block}\n{delimiter}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_scope_uses_the_recorded_base_and_exact_source() {
        let head = "a".repeat(40);
        let base = "b".repeat(40);
        let tree = "c".repeat(40);
        let mut projection = serde_json::json!({"plan":{
            "providers":{"github":[]},
            "request":{"identity":{"repository":"owner/repo","head":head,"base":base,
                "policy_revision":base,"expected_trees":{"merge":"d".repeat(40)}},
                "kind":"branch","draft_tests":"suite"}
        }});
        let select = |value: &Value| planned_kind(value, "owner/repo", &head, &tree);
        assert_eq!(
            select(&projection).unwrap(),
            ("branch", Some("suite".into()), Some(base.clone()))
        );
        projection["plan"]["providers"]["github"] = serde_json::json!([{"check":"lint"}]);
        assert!(select(&projection).is_err());
        projection["plan"]["request"]["identity"]["expected_trees"]["source-head"] =
            tree.clone().into();
        assert!(select(&projection).is_ok());
        assert!(planned_kind(&projection, "owner/repo", &base, &tree).is_err());
        assert!(planned_kind(&projection, "owner/repo", &head, &base).is_err());
        assert!(planned_kind(&projection, "other/repo", &head, &tree).is_err());
        projection["plan"]["request"]["kind"] = "merge-request".into();
        assert!(select(&projection).is_err());
        projection["plan"]["request"]["draft_tests"] = Value::Null;
        assert_eq!(
            select(&projection).unwrap(),
            ("merge-request", None, Some(base))
        );
    }

    #[test]
    fn delegated_execution_still_requires_successful_hosted_authorization() {
        let plan = serde_json::json!({"provider":"github", "admission":{
            ".github/workflows/ci.yml::lanes":false,
            ".github/workflows/ci.yml::deep":true
        }, "plan":{"generation":"a".repeat(64), "providers":{"github":[]}}})
        .to_string();
        let authorized = AuthorizeRequest {
            event: "workflow_dispatch",
            actor: "owner",
            owner: "owner",
            labels: "",
            head_sha: "a",
            expected_sha: "",
            plan: &plan,
        };
        assert!(authorize(authorized).is_ok());
        assert!(
            authorize(AuthorizeRequest {
                actor: "stranger",
                ..authorized
            })
            .is_err()
        );
        let results = serde_json::json!({"authorize":{"result":"success"}, "lanes":{"result":"skipped"}, "deep":{"result":"success"}});
        assert!(required(&results.to_string(), "all", "true", &plan).is_ok());
        for status in ["skipped", "failure", "cancelled"] {
            let mut failed = results.clone();
            failed["authorize"]["result"] = status.into();
            assert!(required(&failed.to_string(), "all", "true", &plan).is_err());
        }
        let mut missing = results;
        missing.as_object_mut().unwrap().remove("authorize");
        assert!(required(&missing.to_string(), "all", "true", &plan).is_err());
        assert!(native_plan("{}").is_err());
    }

    #[test]
    fn a_description_without_a_block_names_nothing() {
        assert_eq!(
            pr_tests_block("Fixes seek.\n```rust\nlet x = 1;\n```").unwrap(),
            None
        );
    }

    #[test]
    fn the_block_contents_are_returned_without_the_fences() {
        let body =
            "Text\r\n```kithara-tests\r\npackages = [\"a\"]\r\nfilter = \"test(b)\"\r\n```\r\n";

        assert_eq!(
            pr_tests_block(body).unwrap().as_deref(),
            Some("packages = [\"a\"]\nfilter = \"test(b)\"")
        );
    }

    #[test]
    fn a_fence_inside_another_block_is_not_a_block() {
        let body = "```text\n```kithara-tests\n```\n";

        assert_eq!(pr_tests_block(body).unwrap(), None);
    }

    #[test]
    fn a_second_block_is_rejected() {
        let body = "```kithara-tests\n```\n```kithara-tests\n```\n";

        assert!(pr_tests_block(body).is_err());
    }

    #[test]
    fn an_unclosed_block_is_rejected() {
        assert!(pr_tests_block("```kithara-tests\npackages = []\n").is_err());
    }

    #[test]
    fn a_ready_pull_request_runs_full_and_ignores_the_block() {
        let pulls = r#"[{"draft": false, "body": "```kithara-tests\nfilter = 1\n```", "base": {"sha": "base"}}]"#;

        assert_eq!(
            pull_kind(&serde_json::from_str::<Vec<Value>>(pulls).unwrap()).unwrap(),
            ("merge-request", None, Some("base".to_owned()))
        );
    }

    #[test]
    fn a_draft_runs_its_block() {
        let pulls = r#"[{"draft": true, "body": "```kithara-tests\npackages = [\"a\"]\n```", "base": {"sha": "base"}}]"#;

        assert_eq!(
            pull_kind(&serde_json::from_str::<Vec<Value>>(pulls).unwrap()).unwrap(),
            (
                "branch",
                Some("packages = [\"a\"]".to_owned()),
                Some("base".to_owned())
            )
        );
    }

    #[test]
    fn a_branch_without_a_pull_request_is_a_draft_with_no_block() {
        assert_eq!(pull_kind(&[]).unwrap(), ("branch", None, None));
    }

    #[test]
    fn a_draft_without_a_description_has_no_block() {
        assert_eq!(
            pull_kind(
                &serde_json::from_str::<Vec<Value>>(
                    r#"[{"draft": true, "body": null, "base": {"sha": "base"}}]"#
                )
                .unwrap()
            )
            .unwrap(),
            ("branch", None, Some("base".to_owned()))
        );
    }

    #[test]
    fn base_repository_is_published_only_with_a_pull_request_base() {
        for (pulls, upstream_is_published) in [
            ("[]", false),
            (
                r#"[{"draft": false, "body": null, "base": {"sha": "base"}}]"#,
                true,
            ),
        ] {
            let output = tempfile::NamedTempFile::new().expect("temporary GitHub output");
            publish_kind(
                pulls,
                "zvuk/kithara",
                output.path().to_str().expect("UTF-8 temporary path"),
            )
            .expect("kind outputs are written");
            let text = std::fs::read_to_string(output.path()).expect("kind outputs are readable");
            assert_eq!(
                text.contains("base-repository=zvuk/kithara"),
                upstream_is_published,
                "{text}"
            );
        }
    }

    #[test]
    fn pull_request_priority_is_published_from_labels() {
        for (pulls, priority) in [
            (
                r#"[{"draft":false,"base":{"sha":"base"},"labels":[{"name":"ci-priority"}]}]"#,
                true,
            ),
            (
                r#"[{"draft":true,"base":{"sha":"base"},"labels":[{"name":"ci-priority"}]}]"#,
                true,
            ),
            (
                r#"[{"draft":false,"base":{"sha":"base"},"labels":[]}]"#,
                false,
            ),
            (
                r#"[{"draft":false,"base":{"sha":"base"},"labels":[{"name":"other"}]}]"#,
                false,
            ),
            (r#"[{"draft":false,"base":{"sha":"base"}}]"#, false),
            (
                r#"[{"draft":false,"base":{"sha":"base"}},{"draft":true,"base":{"sha":"base"},"labels":[{"name":"ci-priority"}]}]"#,
                true,
            ),
            ("[]", false),
        ] {
            let output = tempfile::NamedTempFile::new().unwrap();
            publish_kind(pulls, "zvuk/kithara", output.path().to_str().unwrap()).unwrap();
            let text = std::fs::read_to_string(output.path()).unwrap();
            assert!(
                text.lines()
                    .any(|line| line == format!("priority={priority}")),
                "{text}"
            );
        }
    }
}
