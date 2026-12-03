use std::{collections::BTreeMap, env, process::Command};

use kithara_devtools_ratchet::{
    baseline::Baseline,
    report,
    violation::{Report, Violation},
};

fn fixture(case: &str) -> (Report, Baseline, Vec<&'static str>) {
    let mut report = Report::default();
    let mut baseline = Baseline::default();
    let ran = vec!["zeta", "alpha"];
    match case {
        "empty" => return (report, baseline, Vec::new()),
        "success" => {}
        "autofix" => {
            let command = "just lint example --check fixable --fix";
            report.extend_with_autofix(
                [
                    Violation::warn("fixable", "a.rs", "warning"),
                    Violation::deny("fixable", "b.rs", "error"),
                ],
                Some(command),
            );
            report.extend([Violation::warn("readonly", "c.rs", "manual repair")]);
        }
        "violations" => {
            let repeated = Violation::deny("alpha", "b.rs", "repeated deny");
            report.extend([
                Violation::warn("zeta", "c.rs", "last check"),
                Violation::deny("alpha", "z.rs", "new deny"),
                Violation::warn("alpha", "a.rs", "warn follows denies"),
                repeated.clone(),
                repeated,
            ]);
            baseline
                .checks
                .entry("alpha".into())
                .or_default()
                .insert("b.rs".into(), 1);
        }
        "improvements" => {
            baseline
                .checks
                .entry("removed".into())
                .or_default()
                .insert("gone.rs".into(), 2);
        }
        _ => panic!("unknown report fixture: {case}"),
    }
    (report, baseline, ran)
}

#[test]
fn reports_preserve_cli_output() {
    if let Ok(case) = env::var("KITHARA_REPORT_FIXTURE") {
        let (namespace, case) = case.split_once('.').expect("namespace and case");
        let (report, baseline, ran) = fixture(case);
        let diff = baseline.diff(&report.violations);
        println!("REPORT_START");
        report::print_report(
            &report,
            &ran,
            &diff,
            (namespace != "arch").then_some(namespace),
        );
        println!("REPORT_END");
        report::print_ratchet_failures(&diff);
        return;
    }

    let captured: BTreeMap<String, BTreeMap<String, String>> =
        serde_json::from_str(include_str!("fixtures/lint-reports.json"))
            .expect("captured prechange reports");
    for (case, expected) in captured {
        let (report, baseline, ran) = fixture(&case);
        let diff = baseline.diff(&report.violations);
        assert_eq!(report::render_json(&report, &ran, &diff), expected["json"]);
        assert_eq!(
            report::render_markdown(&report, &ran, &diff),
            expected["markdown"]
        );
        for namespace in ["arch", "style", "idioms"] {
            let output = Command::new(env::current_exe().expect("report test executable"))
                .args(["--exact", "reports_preserve_cli_output", "--nocapture"])
                .env("KITHARA_REPORT_FIXTURE", format!("{namespace}.{case}"))
                .env("NO_COLOR", "1")
                .output()
                .expect("run report fixture");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).expect("UTF-8 report");
            let report = stdout
                .split_once("REPORT_START\n")
                .expect("report start")
                .1
                .split_once("REPORT_END\n")
                .expect("report end")
                .0;
            assert_eq!(report, expected[namespace], "{namespace}.{case}");
        }
    }
}

#[test]
fn autofix_hints_reach_human_and_structured_reports() {
    let (report, baseline, ran) = fixture("autofix");
    let diff = baseline.diff(&report.violations);
    let command = report
        .violations
        .iter()
        .find_map(|finding| finding.autofix.as_deref())
        .unwrap();
    let json: serde_json::Value =
        serde_json::from_str(&report::render_json(&report, &ran, &diff)).unwrap();
    let findings = json["violations"].as_array().unwrap();
    for finding in findings {
        assert_eq!(
            finding.get("autofix").is_some(),
            finding["check"] == "fixable"
        );
        let decoded: Violation = serde_json::from_value(finding.clone()).unwrap();
        assert_eq!(decoded.autofix.is_some(), finding["check"] == "fixable");
        if finding["check"] == "fixable" {
            assert_eq!(decoded.autofix.as_deref(), Some(command));
        }
    }
    assert!(report::render_markdown(&report, &ran, &diff).contains(command));

    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", "reports_preserve_cli_output", "--nocapture"])
        .env("KITHARA_REPORT_FIXTURE", "style.autofix")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stdout.matches(command).count(),
        1,
        "one hint per check group"
    );
    assert_eq!(
        stderr.matches(command).count(),
        1,
        "denied finding keeps its hint"
    );
    assert_eq!(report.warn_count(), 2);
    assert_eq!(report.deny_count(), 1);
}

#[test]
fn autofix_guidance_is_not_stored_in_analysis_cache_records() {
    let mut report = Report::default();
    report.extend_with_autofix(
        [Violation::warn("example", "example.rs", "finding")],
        Some("just lint example --fix"),
    );
    let stored = serde_json::to_value(&report.violations[0]).unwrap();
    assert!(stored.get("autofix").is_none());
    let restored: Violation = serde_json::from_value(stored).unwrap();
    assert!(restored.autofix.is_none());
}
