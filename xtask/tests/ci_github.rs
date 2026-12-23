use std::process::Command;

use serde_json::json;

fn authorize_output(
    event: Option<&str>,
    actor: &str,
    owner: &str,
    labels: &str,
    head_sha: &str,
    expected_sha: Option<&str>,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"));
    command
        .args(["github", "authorize"])
        .env_remove("EVENT_NAME")
        .env_remove("EXPECTED_SHA")
        .env("ACTOR", actor)
        .env("OWNER", owner)
        .env("RUNNER_LABELS", labels)
        .env("GITHUB_SHA", head_sha);
    if let Some(event) = event {
        command.env("EVENT_NAME", event);
    }
    if let Some(expected_sha) = expected_sha {
        command.env("EXPECTED_SHA", expected_sha);
    }
    command.output().expect("run the hosted authorization gate")
}

fn authorize(event: Option<&str>, actor: &str, owner: &str, labels: &str) -> bool {
    authorize_output(event, actor, owner, labels, &"a".repeat(40), Some(""))
        .status
        .success()
}

#[test]
fn hosted_authorization_accepts_repository_pushes_from_maintainers() {
    for actor in ["owner", "maintainer"] {
        assert!(authorize(
            Some("push"),
            actor,
            "owner",
            r#"["self-hosted","linux"]"#,
        ));
    }
}

#[test]
fn hosted_authorization_keeps_manual_execution_owner_only() {
    for (actor, accepted) in [("owner", true), ("maintainer", false)] {
        assert_eq!(
            authorize(
                Some("workflow_dispatch"),
                actor,
                "owner",
                r#"["self-hosted"]"#,
            ),
            accepted,
        );
    }
}

#[test]
fn hosted_authorization_rejects_untrusted_unsupported_and_missing_events() {
    for actor in ["owner", "maintainer"] {
        for event in [
            None,
            Some(""),
            Some("pull_request"),
            Some("pull_request_target"),
            Some("repository_dispatch"),
            Some("workflow_call"),
            Some("schedule"),
            Some("unknown"),
        ] {
            assert!(
                !authorize(event, actor, "owner", r#"["self-hosted"]"#),
                "{event:?}/{actor}",
            );
        }
    }
}

#[test]
fn hosted_authorization_requires_actor_and_repository_owner() {
    for event in ["push", "workflow_dispatch"] {
        for (actor, owner) in [("", "owner"), ("owner", ""), ("", "")] {
            assert!(!authorize(Some(event), actor, owner, r#"["self-hosted"]"#));
        }
    }
}

#[test]
fn hosted_authorization_requires_nonempty_string_labels() {
    for (event, actor) in [("push", "maintainer"), ("workflow_dispatch", "owner")] {
        for labels in [
            "",
            "{",
            "null",
            "{}",
            "[]",
            r#"[""]"#,
            "[42]",
            r#"["ok",false]"#,
        ] {
            assert!(!authorize(Some(event), actor, "owner", labels), "{labels}");
        }
    }
}

#[test]
fn hosted_authorization_rejects_workflow_dispatch_when_sha_differs_from_expected_sha() {
    let head = "a".repeat(40);
    let other = "b".repeat(40);
    let labels = r#"["self-hosted","linux"]"#;

    let matched = authorize_output(
        Some("workflow_dispatch"),
        "owner",
        "owner",
        labels,
        &head,
        Some(&head),
    );
    assert!(
        matched.status.success(),
        "{}",
        String::from_utf8_lossy(&matched.stderr)
    );

    let mismatched = authorize_output(
        Some("workflow_dispatch"),
        "owner",
        "owner",
        labels,
        &other,
        Some(&head),
    );
    assert!(!mismatched.status.success());
    let stderr = String::from_utf8_lossy(&mismatched.stderr);
    assert!(stderr.contains("expected commit"), "{stderr}");

    for bad_expected in ["not-a-sha", "   "] {
        let bad = authorize_output(
            Some("workflow_dispatch"),
            "owner",
            "owner",
            labels,
            &head,
            Some(bad_expected),
        );
        assert!(!bad.status.success(), "{bad_expected}");
    }

    let missing_expected = authorize_output(
        Some("workflow_dispatch"),
        "owner",
        "owner",
        labels,
        &head,
        None,
    );
    assert!(!missing_expected.status.success());

    let empty_head = authorize_output(
        Some("workflow_dispatch"),
        "owner",
        "owner",
        labels,
        "",
        Some(""),
    );
    assert!(!empty_head.status.success());

    let push = authorize_output(Some("push"), "maintainer", "owner", labels, &head, Some(""));
    assert!(
        push.status.success(),
        "{}",
        String::from_utf8_lossy(&push.stderr)
    );
}

#[test]
fn hosted_verdict_never_accepts_failed_cancelled_or_required_skipped_jobs() {
    for (lanes, ready, name, result, accepted) in [
        ("", false, "authorize", None, false),
        ("", false, "lanes", None, false),
        ("", false, "lanes", Some("success"), true),
        ("", false, "lanes", Some("skipped"), false),
        ("", false, "lanes", Some("failure"), false),
        ("", false, "lanes", Some("cancelled"), false),
        ("", false, "deep", Some("skipped"), true),
        ("all", false, "deep", Some("skipped"), false),
        ("", false, "deep", Some("failure"), false),
        ("", false, "android", Some("skipped"), true),
        ("android-test", false, "android", Some("skipped"), false),
        ("all", false, "android", None, false),
        ("", false, "unknown", Some("skipped"), false),
        ("", true, "ui", None, false),
        ("", true, "ui", Some("skipped"), false),
        ("", true, "ui", Some("success"), true),
        ("", false, "ui", Some("skipped"), true),
        ("deep-ui", false, "ui", Some("skipped"), false),
    ] {
        let mut results = json!({});
        for job in [
            "authorize",
            "lanes",
            "deep",
            "platforms",
            "quality",
            "ui",
            "android",
        ] {
            if job != name {
                results[job] = json!({"result":"success"});
            }
        }
        if let Some(result) = result {
            results[name] = json!({"result":result});
        }
        let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
            .args(["github", "required"])
            .env("RESULTS", results.to_string())
            .env("REQUIRED_LANES", lanes)
            .env("READY_UI_REQUIRED", ready.to_string())
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            accepted,
            "{lanes}/{name}/{result:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
