use std::{collections::BTreeMap, fmt::Write, fs, path::Path};

use anyhow::{Context, Result, ensure};
use kithara_devtools_context::common::project::ProjectConfig;

use crate::{
    evidence,
    gecko::{ProfileSummary, summarize},
    lanes::RunPaths,
    profile::{
        IsolatedRun, expected_profile_identities, lane_slow_identities, read_profile_selection,
        validate_profiles,
    },
    slow,
    slow::SlowReport,
};

pub(crate) fn render_report(
    slow: &SlowReport,
    isolated: &[IsolatedRun],
    summaries: &BTreeMap<(String, String), ProfileSummary>,
    pilot: Option<(usize, usize, &str)>,
) -> String {
    let mut out = String::new();
    let _ = write!(out, "# Test-suite perf report - {}\n\n", slow.run_id);
    if let Some((selected, full, lane)) = pilot {
        let _ = write!(
            out,
            "Pilot profile selection: {selected} of {full} slow tests in {lane}. This report does not qualify full coverage.\n\n"
        );
    }
    let mut class_totals: BTreeMap<&str, f64> = BTreeMap::new();
    let (mut total_on, mut total_off) = (0.0, 0.0);
    for summary in summaries.values() {
        total_on += summary.on_cpu_ms;
        total_off += summary.off_cpu_ms;
        for wait in &summary.waits {
            *class_totals.entry(wait.class.as_str()).or_default() += wait.ms;
        }
    }
    out.push_str("## Totals across profiled tests\n\n");
    let _ = write!(
        out,
        "- on-CPU: {:.0}ms, off-CPU (waiting): {:.0}ms\n\n",
        total_on, total_off
    );
    out.push_str("| wait class | total ms |\n|---|---|\n");
    let mut classes: Vec<_> = class_totals.into_iter().collect();
    classes.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (class, ms) in classes {
        let _ = writeln!(out, "| {class} | {ms:.0} |");
    }
    let iso: BTreeMap<(String, String), &IsolatedRun> = isolated
        .iter()
        .map(|run| ((run.suite.clone(), run.name.clone()), run))
        .collect();
    out.push_str("\n## Top-20 cards\n");
    for test in slow.tests.iter().take(20) {
        let key = (test.suite.clone(), test.name.clone());
        let _ = write!(out, "\n### {} {}\n\n", test.suite, test.name);
        for (lane, stat) in &test.lanes {
            let _ = writeln!(
                out,
                "- {lane}: median {:.0}ms (min {:.0} / max {:.0}, {} reps{})",
                stat.median_ms,
                stat.min_ms,
                stat.max_ms,
                stat.repeats,
                if stat.failed > 0 { ", FAILURES" } else { "" }
            );
        }
        if let Some(run) = iso.get(&key) {
            let _ = writeln!(
                out,
                "- isolated: {:.1}s exit={:?}{}",
                run.secs,
                run.exit_code,
                if run.timed_out { " TIMED OUT" } else { "" }
            );
        }
        if let Some(summary) = summaries.get(&key) {
            let _ = writeln!(
                out,
                "- on-CPU {:.0}ms / off-CPU {:.0}ms",
                summary.on_cpu_ms, summary.off_cpu_ms
            );
            for wait in summary.waits.iter().take(5) {
                let _ = writeln!(
                    out,
                    "  - wait {} {:.0}ms @ {}",
                    wait.class, wait.ms, wait.attributed
                );
            }
            for frame in summary.cpu.iter().take(5) {
                let _ = writeln!(out, "  - cpu {:.0}ms @ {}", frame.ms, frame.frame);
            }
        } else {
            out.push_str("- (no profile captured)\n");
        }
    }
    out.push_str("\n## Ranked candidates\n\n| rank score | test |\n|---|---|\n");
    for test in &slow.tests {
        let _ = writeln!(
            out,
            "| {:.0} | {} {} |",
            test.rank_score, test.suite, test.name
        );
    }
    out
}

pub(crate) fn run(
    project: &ProjectConfig,
    data_dir: &Path,
    run_id: &str,
    lane: &str,
) -> Result<()> {
    let frame_prefix = project
        .perf
        .frame_prefix
        .as_deref()
        .unwrap_or(&project.project.name);
    let paths = RunPaths::new(data_dir, run_id);
    let slow = slow::load_report(&paths, run_id)?;
    let (plan, _) = evidence::read_matrix(&paths, run_id)?;
    ensure!(
        plan.lanes.iter().any(|measured| measured.name == lane),
        "lane {lane} has no measured inventory"
    );
    let (isolated, pilot) = load_qualified_profiles(&paths, &slow, lane)?;
    let mut summaries = BTreeMap::new();
    for run in &isolated {
        let json = fs::read_to_string(&run.profile_path)
            .with_context(|| format!("read profile {}", run.profile_path.display()))?;
        let summary = summarize(&json, 20, frame_prefix)
            .with_context(|| format!("summarize profile {}", run.profile_path.display()))?;
        summaries.insert((run.suite.clone(), run.name.clone()), summary);
    }
    fs::write(
        paths.report_md(),
        render_report(
            &slow,
            &isolated,
            &summaries,
            pilot.then_some((
                isolated.len(),
                lane_slow_identities(&slow, lane).len(),
                lane,
            )),
        ),
    )
    .context("write report.md")?;
    println!("[perf report] wrote {}", paths.report_md().display());
    Ok(())
}

fn load_qualified_profiles(
    paths: &RunPaths,
    slow: &SlowReport,
    lane: &str,
) -> Result<(Vec<IsolatedRun>, bool)> {
    let profiles = paths.profiles_dir(lane);
    let iso_path = profiles.join("isolated.json");
    let isolated: Vec<IsolatedRun> = serde_json::from_str(
        &fs::read_to_string(&iso_path).with_context(|| format!("read {}", iso_path.display()))?,
    )
    .context("parse isolated.json")?;
    let recorded = read_profile_selection(&profiles.join("selection.json"))?;
    let expected = expected_profile_identities(slow, lane, recorded.as_ref())?;
    validate_profiles(&isolated, &expected, &profiles)?;
    let full = lane_slow_identities(slow, lane);
    Ok((isolated, expected.len() < full.len()))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use super::*;
    use crate::{
        gecko::{ProfileSummary, WaitBucket},
        profile::{IsolatedRun, ProfileSelection, capture_path},
        slow::{LaneStat, SlowReport, SlowTest},
    };

    #[test]
    fn cached_slow_report_requires_raw_matrix_before_rendering() {
        let temp = tempfile::tempdir().expect("report fixture");
        let paths = RunPaths::new(temp.path(), "run");
        fs::create_dir(&paths.run_dir).expect("run directory");
        fs::write(
            paths.slow_json(),
            r#"{"run_id":"run","threshold_ms":1000,"primary_lane":"flash-on-http","tests":[]}"#,
        )
        .expect("cached slow report");

        let error = run(
            &ProjectConfig::default(),
            temp.path(),
            "run",
            "flash-on-http",
        )
        .expect_err("cached statistics cannot replace raw matrix evidence");

        assert!(format!("{error:#}").contains("matrix.json"));
        assert!(!paths.report_md().exists());
    }

    #[test]
    fn renders_cards_and_ranking() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "flash-on-http".to_owned(),
            LaneStat {
                median_ms: 2500.0,
                min_ms: 2000.0,
                max_ms: 3000.0,
                repeats: 3,
                failed: 0,
                clocks: BTreeMap::new(),
            },
        );
        let slow = SlowReport {
            run_id: "run-1".to_owned(),
            threshold_ms: 1000.0,
            primary_lane: "flash-on-http".to_owned(),
            tests: vec![SlowTest {
                suite: "s".to_owned(),
                name: "slow_t".to_owned(),
                lanes,
                rank_score: 2500.0,
            }],
        };
        let isolated = vec![IsolatedRun {
            suite: "s".to_owned(),
            name: "slow_t".to_owned(),
            secs: 2.1,
            exit_code: Some(0),
            timed_out: false,
            profile_path: "/p".into(),
        }];
        let mut summaries = BTreeMap::new();
        summaries.insert(
            ("s".to_owned(), "slow_t".to_owned()),
            ProfileSummary {
                on_cpu_ms: 100.0,
                off_cpu_ms: 2000.0,
                waits: vec![WaitBucket {
                    class: "condvar".to_owned(),
                    attributed: "demo_x::y".to_owned(),
                    ms: 1800.0,
                }],
                cpu: vec![],
            },
        );
        let out = render_report(&slow, &isolated, &summaries, None);

        assert!(out.contains("slow_t"));
        assert!(out.contains("condvar"));
        assert!(out.contains("demo_x::y"));
        assert!(out.contains("## Ranked candidates"));
        assert!(!out.contains("Pilot profile selection"));
    }

    #[test]
    fn pilot_report_does_not_qualify_full_coverage() {
        let mut lanes = BTreeMap::new();
        lanes.insert(
            "flash-on-http".to_owned(),
            LaneStat {
                median_ms: 2500.0,
                min_ms: 2000.0,
                max_ms: 3000.0,
                repeats: 3,
                failed: 0,
                clocks: BTreeMap::new(),
            },
        );
        let slow = SlowReport {
            run_id: "run-1".to_owned(),
            threshold_ms: 1000.0,
            primary_lane: "flash-on-http".to_owned(),
            tests: vec![SlowTest {
                suite: "s".to_owned(),
                name: "slow_t".to_owned(),
                lanes,
                rank_score: 2500.0,
            }],
        };
        let isolated = vec![IsolatedRun {
            suite: "s".to_owned(),
            name: "slow_t".to_owned(),
            secs: 2.1,
            exit_code: Some(0),
            timed_out: false,
            profile_path: "/p".into(),
        }];
        let out = render_report(
            &slow,
            &isolated,
            &BTreeMap::new(),
            Some((1, 2, "flash-on-http")),
        );

        assert!(out.contains(
            "Pilot profile selection: 1 of 2 slow tests in flash-on-http. This report does not qualify full coverage."
        ));
        assert!(out.contains("## Ranked candidates"));
    }

    fn lane_stat(max_ms: f64) -> LaneStat {
        LaneStat {
            median_ms: max_ms,
            min_ms: max_ms,
            max_ms,
            repeats: 3,
            failed: 0,
            clocks: BTreeMap::new(),
        }
    }

    fn slow_test(name: &str, max_ms: f64) -> SlowTest {
        let mut lanes = BTreeMap::new();
        lanes.insert("flash-on-http".to_owned(), lane_stat(max_ms));
        SlowTest {
            suite: "s".to_owned(),
            name: name.to_owned(),
            lanes,
            rank_score: max_ms,
        }
    }

    fn two_slow_report() -> SlowReport {
        SlowReport {
            run_id: "run".to_owned(),
            threshold_ms: 1000.0,
            primary_lane: "flash-on-http".to_owned(),
            tests: vec![slow_test("slow_a", 3000.0), slow_test("slow_b", 2000.0)],
        }
    }

    fn write_capture(dir: &Path, name: &str) -> IsolatedRun {
        let profile_path = capture_path(dir, "s", name);
        fs::create_dir_all(profile_path.parent().expect("suite directory"))
            .expect("suite directory");
        let profile = serde_json::json!({
            "meta": {"interval": 1.0},
            "threads": [{
                "name": name,
                "samples": {"stack": [0], "threadCPUDelta": [0]},
                "stackTable": {"frame": [0], "prefix": [null]},
                "frameTable": {"func": [0]},
                "funcTable": {"name": [0]},
                "stringArray": ["worker"]
            }]
        });
        fs::write(&profile_path, profile.to_string()).expect("sampled profile");
        IsolatedRun {
            suite: "s".to_owned(),
            name: name.to_owned(),
            secs: 2.1,
            exit_code: Some(0),
            timed_out: false,
            profile_path,
        }
    }

    #[test]
    fn report_qualification_rejects_empty_and_subset_without_pilot_provenance() {
        let temp = tempfile::tempdir().expect("report fixture");
        let paths = RunPaths::new(temp.path(), "run");
        let profiles = paths.profiles_dir("flash-on-http");
        fs::create_dir_all(&profiles).expect("profiles");
        let slow = two_slow_report();
        fs::write(profiles.join("isolated.json"), "[]").expect("empty isolated");
        assert!(load_qualified_profiles(&paths, &slow, "flash-on-http").is_err());

        let first = write_capture(&profiles, "slow_a");
        fs::write(
            profiles.join("isolated.json"),
            serde_json::to_vec(&vec![first]).expect("subset isolated"),
        )
        .expect("write subset");
        assert!(load_qualified_profiles(&paths, &slow, "flash-on-http").is_err());
    }

    #[test]
    fn report_qualification_accepts_full_and_explicit_pilot_selection() {
        let temp = tempfile::tempdir().expect("report fixture");
        let paths = RunPaths::new(temp.path(), "run");
        let profiles = paths.profiles_dir("flash-on-http");
        fs::create_dir_all(&profiles).expect("profiles");
        let slow = two_slow_report();
        let first = write_capture(&profiles, "slow_a");
        let second = write_capture(&profiles, "slow_b");
        fs::write(
            profiles.join("isolated.json"),
            serde_json::to_vec(&vec![first, second]).expect("full isolated"),
        )
        .expect("write full");
        let (isolated, pilot) =
            load_qualified_profiles(&paths, &slow, "flash-on-http").expect("full coverage");
        assert_eq!(isolated.len(), 2);
        assert!(!pilot);

        let first = write_capture(&profiles, "slow_a");
        fs::write(
            profiles.join("isolated.json"),
            serde_json::to_vec(&vec![first]).expect("pilot isolated"),
        )
        .expect("write pilot isolated");
        fs::write(
            profiles.join("selection.json"),
            serde_json::to_vec(&ProfileSelection {
                lane: "flash-on-http".to_owned(),
                limit: Some(1),
                selected: vec![("s".to_owned(), "slow_a".to_owned())],
            })
            .expect("pilot selection"),
        )
        .expect("write pilot selection");
        let (isolated, pilot) =
            load_qualified_profiles(&paths, &slow, "flash-on-http").expect("pilot coverage");
        assert_eq!(isolated.len(), 1);
        assert!(pilot);
    }
}
