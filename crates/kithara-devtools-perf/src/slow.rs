use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use kithara_devtools_context::{consts::MAX_JUNIT_BYTES, io, junit::CaseTiming};
use serde::{Deserialize, Serialize};

use super::{
    evidence::{self, LaneCases},
    lanes::RunPaths,
};

type TestKey = (String, String);
type TestSamples = BTreeMap<TestKey, BTreeMap<String, Samples>>;

#[derive(Default)]
struct Samples {
    secs: Vec<f64>,
    failed: u32,
    clocks: BTreeMap<Clock, ClockStat>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Clock {
    Flash,
    Real,
    Unmeasured,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct ClockStat {
    samples: u32,
    max_wall_ms: f64,
    max_elapsed_ns: Option<u128>,
}

#[derive(Deserialize)]
struct ClockReceipt<'a> {
    test: &'a str,
    mode: Clock,
    elapsed_ns: u128,
}

fn clock_receipt<'a>(case: &'a CaseTiming, expected: &str) -> Option<ClockReceipt<'a>> {
    if case.flaky || case.output_truncated {
        return None;
    }
    let mut receipts = case
        .output
        .lines()
        .filter_map(|line| line.strip_prefix("KITHARA_TEST_CLOCK "));
    let receipt: ClockReceipt<'_> = serde_json::from_str(receipts.next()?).ok()?;
    let (_, name) = receipt.test.split_once("::")?;
    (receipt.test == expected
        && name == case.name
        && receipt.mode != Clock::Unmeasured
        && receipts.next().is_none())
    .then_some(receipt)
}

/// Require receipts for identities declared instrumented before test execution.
fn validate_clock_receipts(runs: &[LaneCases]) -> Result<()> {
    for (lane, cases, declarations) in runs {
        for case in cases {
            let expected = declarations
                .get(&(case.suite.clone(), case.name.clone()))
                .with_context(|| {
                    format!("missing clock declaration for {} {}", case.suite, case.name)
                })?;
            ensure!(
                !expected.instrumented || clock_receipt(case, &expected.identity).is_some(),
                "missing or invalid clock receipt for {} {} in {lane}",
                case.suite,
                case.name
            );
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct LaneStat {
    pub(crate) max_ms: f64,
    pub(crate) median_ms: f64,
    pub(crate) min_ms: f64,
    pub(crate) failed: u32,
    pub(crate) repeats: u32,
    pub(crate) clocks: BTreeMap<Clock, ClockStat>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SlowTest {
    pub(crate) lanes: BTreeMap<String, LaneStat>,
    pub(crate) name: String,
    pub(crate) suite: String,
    pub(crate) rank_score: f64,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SlowReport {
    pub(crate) primary_lane: String,
    pub(crate) run_id: String,
    pub(crate) tests: Vec<SlowTest>,
    pub(crate) threshold_ms: f64,
}

pub(crate) fn median_ms(sorted_secs: &[f64]) -> f64 {
    let n = sorted_secs.len();
    let ms = |s: f64| s * 1000.0;
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        ms(sorted_secs[n / 2])
    } else {
        ms((sorted_secs[n / 2 - 1] + sorted_secs[n / 2]) / 2.0)
    }
}

pub(crate) fn aggregate(
    runs: &[LaneCases],
    run_id: &str,
    threshold_ms: f64,
    primary_lane: &str,
) -> SlowReport {
    let mut by_test: TestSamples = BTreeMap::new();
    for (lane, cases, declarations) in runs {
        for case in cases {
            let key = (case.suite.clone(), case.name.clone());
            let receipt = declarations
                .get(&key)
                .and_then(|expected| clock_receipt(case, &expected.identity));
            let entry = by_test
                .entry(key)
                .or_default()
                .entry(lane.clone())
                .or_default();
            entry.secs.push(case.secs);
            if case.failing() {
                entry.failed += 1;
            }
            let clock = receipt.as_ref().map_or(Clock::Unmeasured, |row| row.mode);
            let stat = entry.clocks.entry(clock).or_default();
            stat.samples += 1;
            stat.max_wall_ms = stat.max_wall_ms.max(case.secs * 1000.0);
            if let Some(row) = receipt {
                stat.max_elapsed_ns = stat.max_elapsed_ns.max(Some(row.elapsed_ns));
            }
        }
    }
    let mut tests = Vec::new();
    for ((suite, name), lanes_raw) in by_test {
        let mut lanes = BTreeMap::new();
        for (
            lane,
            Samples {
                mut secs,
                failed,
                clocks,
            },
        ) in lanes_raw
        {
            secs.sort_by(f64::total_cmp);
            lanes.insert(
                lane,
                LaneStat {
                    failed,
                    median_ms: median_ms(&secs),
                    min_ms: secs.first().copied().unwrap_or(0.0) * 1000.0,
                    max_ms: secs.last().copied().unwrap_or(0.0) * 1000.0,
                    repeats: u32::try_from(secs.len()).unwrap_or(u32::MAX),
                    clocks,
                },
            );
        }
        let over = lanes
            .values()
            .filter(|stat| stat.max_ms >= threshold_ms)
            .count();
        if over == 0 {
            continue;
        }
        let over = u32::try_from(over).unwrap_or(u32::MAX);
        let primary = lanes.get(primary_lane).map_or(0.0, |stat| stat.median_ms);
        tests.push(SlowTest {
            suite,
            name,
            lanes,
            rank_score: primary * f64::from(over),
        });
    }
    tests.sort_by(|a, b| {
        b.rank_score
            .total_cmp(&a.rank_score)
            .then_with(|| a.name.cmp(&b.name))
    });
    SlowReport {
        threshold_ms,
        tests,
        run_id: run_id.to_owned(),
        primary_lane: primary_lane.to_owned(),
    }
}

pub(crate) fn render_md(report: &SlowReport) -> String {
    let mut out = String::new();
    let _ = write!(
        out,
        "# Slow tests (maximum >= {}ms in any lane) - {}\n\nSelection, source, host and invocation configuration: [matrix.json](matrix.json).\n\nClock labels come from runtime receipts. Unmeasured samples have no unambiguous receipt. The threshold applies to the declared selection.\n\n",
        report.threshold_ms, report.run_id
    );
    let lane_names: Vec<String> = report
        .tests
        .iter()
        .flat_map(|test| test.lanes.keys().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let header = |out: &mut String| {
        out.push_str("| test | rank |");
        for lane in &lane_names {
            let _ = write!(out, " {lane} med/min/max ms and clocks |");
        }
        out.push('\n');
        out.push_str("|---|---|");
        for _ in &lane_names {
            out.push_str("---|");
        }
        out.push('\n');
    };
    let row = |out: &mut String, test: &SlowTest| {
        let _ = write!(
            out,
            "| {} {} | {:.0} |",
            test.suite, test.name, test.rank_score
        );
        for lane in &lane_names {
            match test.lanes.get(lane) {
                Some(stat) => {
                    let _ = write!(
                        out,
                        " {:.0}/{:.0}/{:.0}{}",
                        stat.median_ms,
                        stat.min_ms,
                        stat.max_ms,
                        if stat.failed > 0 { " FAIL" } else { "" }
                    );
                    for (mode, observations) in &stat.clocks {
                        let label = match mode {
                            Clock::Flash => "flash",
                            Clock::Real => "real",
                            Clock::Unmeasured => "unmeasured",
                        };
                        let _ = write!(
                            out,
                            " / {label} (n={}, max {:.3} ms)",
                            observations.samples, observations.max_wall_ms
                        );
                    }
                    out.push_str(" |");
                }
                None => out.push_str(" - |"),
            }
        }
        out.push('\n');
    };
    let _ = write!(out, "## Top 20 of {}\n\n", report.tests.len());
    header(&mut out);
    for test in report.tests.iter().take(20) {
        row(&mut out, test);
    }
    out.push_str("\n## Full list\n\n");
    header(&mut out);
    for test in &report.tests {
        row(&mut out, test);
    }
    out
}

pub(crate) fn run(data_dir: &Path, run_id: &str, threshold_ms: f64, check: bool) -> Result<()> {
    validate_threshold(threshold_ms)?;
    let paths = RunPaths::new(data_dir, run_id);
    let (plan, runs) = evidence::read_matrix(&paths, run_id)?;
    validate_clock_receipts(&runs)?;
    let report = aggregate(&runs, run_id, threshold_ms, &plan.primary_lane);
    fs::write(paths.slow_json(), serde_json::to_vec_pretty(&report)?).context("write slow.json")?;
    fs::write(paths.slow_md(), render_md(&report)).context("write slow.md")?;
    println!(
        "[perf slow] complete declared selection: {} lanes, {} invocations per lane; {} tests reached {}ms -> {}",
        plan.lanes.len(),
        plan.repeats,
        report.tests.len(),
        threshold_ms,
        paths.slow_md().display()
    );
    println!(
        "[perf slow] selection and provenance: {}",
        paths.run_dir.join("matrix.json").display()
    );
    if check {
        for test in &report.tests {
            for (lane, stat) in &test.lanes {
                if stat.max_ms >= threshold_ms {
                    println!(
                        "[perf check] {} {} in {}: maximum {:.6}ms",
                        test.suite, test.name, lane, stat.max_ms
                    );
                }
            }
        }
        ensure!(
            report.tests.is_empty(),
            "selected measurement threshold was reached or exceeded"
        );
    }
    Ok(())
}

fn validate_threshold(threshold_ms: f64) -> Result<()> {
    ensure!(
        threshold_ms.is_finite() && threshold_ms > 0.0,
        "performance threshold must be finite and greater than zero"
    );
    Ok(())
}

pub(crate) fn load_report(paths: &RunPaths, run_id: &str) -> Result<SlowReport> {
    evidence::component(run_id)?;
    let cached: SlowReport = serde_json::from_str(&io::read_bounded_utf8(
        &paths.slow_json(),
        MAX_JUNIT_BYTES,
        "slow report",
    )?)
    .context("parse slow report settings")?;
    ensure!(cached.run_id == run_id, "slow report run identity mismatch");
    validate_threshold(cached.threshold_ms)?;
    let (plan, runs) = evidence::read_matrix(paths, run_id)?;
    validate_clock_receipts(&runs)?;
    Ok(aggregate(
        &runs,
        run_id,
        cached.threshold_ms,
        &plan.primary_lane,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock_inventory::ClockDeclaration;

    fn case(suite: &str, name: &str, secs: f64) -> CaseTiming {
        let mut timing = CaseTiming::default();
        timing.secs = secs;
        timing.suite = suite.into();
        timing.name = name.into();
        timing
    }

    fn run_cases(lane: &str, cases: Vec<CaseTiming>) -> LaneCases {
        let declarations = cases
            .iter()
            .map(|case| {
                (
                    (case.suite.clone(), case.name.clone()),
                    ClockDeclaration {
                        identity: format!("{}::{}", case.suite.replace('-', "_"), case.name),
                        instrumented: true,
                    },
                )
            })
            .collect();
        (lane.to_owned(), cases, declarations)
    }

    #[test]
    fn clock_receipts_cannot_cross_crate_namespaces() {
        const WRONG: &str =
            r#"KITHARA_TEST_CLOCK {"test":"wrong_crate::tests::foo","mode":"real","elapsed_ns":1}"#;
        let mut actual = case("actual-crate", "tests::foo", 0.1);
        actual.output = WRONG.to_owned();
        let mut other = case("wrong-crate", "tests::foo", 0.1);
        other.output = WRONG.to_owned();
        let mut runs = vec![run_cases("lane", vec![actual, other])];
        validate_clock_receipts(&runs).expect_err("another crate cannot supply the receipt");
        runs[0].1[0].output = WRONG.replace("wrong_crate", "actual_crate");
        validate_clock_receipts(&runs).expect("each receipt belongs to its own crate");
    }

    #[test]
    fn clock_validation_accepts_mixed_instrumented_and_plain_cases() {
        let mut measured = case("suite", "measured", 0.1);
        measured.output =
            r#"KITHARA_TEST_CLOCK {"test":"suite::measured","mode":"real","elapsed_ns":1}"#
                .to_owned();
        let runs: Vec<_> = (0..3)
            .map(|_| {
                let mut run = run_cases(
                    "lane",
                    vec![measured.clone(), case("suite", "property_test", 0.1)],
                );
                run.2
                    .get_mut(&("suite".to_owned(), "property_test".to_owned()))
                    .expect("declared plain case")
                    .instrumented = false;
                run
            })
            .collect();
        validate_clock_receipts(&runs).expect("ordinary tests have no clock instrumentation");
    }

    #[test]
    fn clock_validation_rejects_complete_receipt_loss_for_one_identity() {
        let mut measured = case("suite", "measured", 0.1);
        measured.output =
            r#"KITHARA_TEST_CLOCK {"test":"suite::measured","mode":"real","elapsed_ns":1}"#
                .to_owned();
        let runs: Vec<_> = (0..3)
            .map(|_| {
                run_cases(
                    "lane",
                    vec![measured.clone(), case("suite", "missing", 0.1)],
                )
            })
            .collect();
        let error = validate_clock_receipts(&runs)
            .expect_err("each inventory identity requires receipts in all three repeats");
        assert!(error.to_string().contains("suite missing"), "{error:#}");
    }

    #[test]
    fn aggregates_median_and_ranks() {
        let primary = "flash-on-http";
        let runs = vec![
            run_cases(
                primary,
                vec![case("s", "slow_t", 2.0), case("s", "fast_t", 0.1)],
            ),
            run_cases(
                primary,
                vec![case("s", "slow_t", 3.0), case("s", "fast_t", 0.1)],
            ),
            run_cases(
                primary,
                vec![case("s", "slow_t", 2.5), case("s", "fast_t", 0.1)],
            ),
            run_cases("flash-off-http", vec![case("s", "slow_t", 4.0)]),
        ];
        let report = aggregate(&runs, "run-1", 1000.0, primary);

        assert_eq!(report.tests.len(), 1);
        let t = &report.tests[0];
        assert_eq!(t.name, "slow_t");
        let on = &t.lanes[primary];
        assert!((on.median_ms - 2500.0).abs() < 1e-6);
        assert!((on.min_ms - 2000.0).abs() < 1e-6);
        assert_eq!(on.repeats, 3);
        assert!((t.rank_score - 5000.0).abs() < 1e-6);
    }

    #[test]
    fn median_even_count_averages() {
        assert!((median_ms(&[1.0, 3.0]) - 2000.0).abs() < 1e-6);
        assert!((median_ms(&[1.0, 2.0, 4.0]) - 2000.0).abs() < 1e-6);
    }

    #[test]
    fn a_slow_repetition_is_retained_behind_a_fast_median() {
        let lane = "flash-on-http";
        let runs =
            [0.1, 0.1, 1.5].map(|seconds| run_cases(lane, vec![case("s", "outlier", seconds)]));
        let report = aggregate(&runs, "run-1", 1000.0, lane);

        assert_eq!(report.tests.len(), 1);
        let measured = &report.tests[0].lanes[lane];
        assert_eq!(measured.repeats, 3);
        assert_eq!(measured.min_ms, 100.0);
        assert_eq!(measured.median_ms, 100.0);
        assert_eq!(measured.max_ms, 1500.0);
    }

    #[test]
    fn an_exact_threshold_repetition_is_retained() {
        let lane = "flash-on-http";
        let runs =
            [0.1, 0.1, 1.0].map(|seconds| run_cases(lane, vec![case("s", "boundary", seconds)]));
        let report = aggregate(&runs, "run-1", 1000.0, lane);

        assert_eq!(report.tests.len(), 1);
        assert_eq!(report.tests[0].lanes[lane].max_ms, 1000.0);
    }

    #[test]
    fn a_retried_slow_case_is_not_counted_as_clean() {
        let lane = "flash-on-http";
        let mut retried = case("s", "retried", 2.0);
        retried.flaky = true;
        let report = aggregate(&[run_cases(lane, vec![retried])], "run-1", 1000.0, lane);

        assert_eq!(report.tests[0].lanes[lane].failed, 1);
    }

    #[test]
    fn slow_report_keeps_wall_maxima_separate_by_observed_clock() {
        let lane = "flash-on-http";
        let mut flash = case("suite", "tests::test", 0.25);
        flash.output = r#"KITHARA_TEST_CLOCK {"test":"suite::tests::test","pid":1,"mode":"flash","elapsed_ns":10000000000}"#.into();
        let mut real = case("suite", "tests::test", 1.25);
        real.output = r#"KITHARA_TEST_CLOCK {"test":"suite::tests::test","pid":2,"mode":"real","elapsed_ns":1100000000}"#.into();
        let unknown = case("suite", "tests::test", 1.1);
        let runs = [flash, real, unknown].map(|case| run_cases(lane, vec![case]));
        let report = aggregate(&runs, "run-1", 1000.0, lane);
        let clocks = &report.tests[0].lanes[lane].clocks;

        assert_eq!(clocks[&Clock::Flash].samples, 1);
        assert_eq!(clocks[&Clock::Flash].max_wall_ms, 250.0);
        assert_eq!(clocks[&Clock::Flash].max_elapsed_ns, Some(10_000_000_000));
        assert_eq!(clocks[&Clock::Real].max_wall_ms, 1250.0);
        assert_eq!(clocks[&Clock::Unmeasured].max_elapsed_ns, None);
        assert!(render_md(&report).contains("real (n=1, max 1250.000 ms)"));
    }

    #[test]
    fn clock_receipt_must_belong_to_the_case_and_be_unambiguous() {
        const RECEIPT: &str =
            r#"KITHARA_TEST_CLOCK {"test":"suite::tests::test","mode":"flash","elapsed_ns":0}"#;

        let mut timing = case("suite", "tests::test_other", 1.0);
        timing.output = RECEIPT.into();
        assert!(clock_receipt(&timing, "suite::tests::test").is_none());

        timing.name = "tests::test".into();
        timing.output = format!("{RECEIPT}\n{RECEIPT}");
        assert!(clock_receipt(&timing, "suite::tests::test").is_none());

        timing.output = RECEIPT.into();
        timing.flaky = true;
        assert!(clock_receipt(&timing, "suite::tests::test").is_none());

        timing.flaky = false;
        timing.output_truncated = true;
        assert!(clock_receipt(&timing, "suite::tests::test").is_none());
    }

    #[test]
    fn an_empty_matrix_does_not_establish_complete_evidence() {
        let temp = tempfile::tempdir().expect("matrix fixture");
        let paths = RunPaths::new(temp.path(), "empty");
        fs::create_dir_all(paths.matrix_dir()).expect("empty matrix directory");
        let outcome = run(temp.path(), "empty", 1000.0, false);

        assert!(outcome.is_err(), "an empty matrix must not look complete");
        assert!(!paths.slow_json().exists());
    }
}
