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
