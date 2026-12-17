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
    for (lanes, name, result, accepted) in [
        ("", "lanes", "success", true),
        ("", "lanes", "skipped", false),
        ("", "lanes", "failure", false),
        ("", "lanes", "cancelled", false),
        ("", "deep", "skipped", true),
        ("all", "deep", "skipped", false),
        ("", "deep", "failure", false),
        ("", "android", "skipped", true),
        ("android-test", "android", "skipped", false),
        ("all", "android", "skipped", false),
        ("", "unknown", "skipped", false),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
            .args(["github", "required"])
            .env("RESULTS", json!({name: {"result": result}}).to_string())
            .env("REQUIRED_LANES", lanes)
            .env("READY_UI_REQUIRED", "false")
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            accepted,
            "{lanes}/{name}/{result}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn unverified_caller_projection_cannot_authorize_skipped_validation() {
    let fake = json!({"provider":"github", "admission":{".github/workflows/ci.yml::lanes":false}, "plan":{"generation":"f".repeat(64), "providers":{"github":[]}}});
    let output = Command::new(env!("CARGO_BIN_EXE_ci-bootstrap"))
        .args(["github", "required"])
        .env(
            "RESULTS",
            json!({"authorize":{"result":"success"}, "lanes":{"result":"skipped"}}).to_string(),
        )
        .env("REQUIRED_LANES", "all")
        .env("READY_UI_REQUIRED", "false")
        .env("KITHARA_FRONTEND_PLAN", fake.to_string())
        .env_remove("KITHARA_VERIFIED_PLAN")
        .output()
        .unwrap();
    assert!(!output.status.success());
}
