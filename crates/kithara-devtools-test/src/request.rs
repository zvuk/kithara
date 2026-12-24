use std::path::PathBuf;

use anyhow::{Context, Result, bail};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FilterOrigin {
    Explicit,
    Automatic,
}

#[derive(Debug)]
pub(super) struct TestRequest {
    pub(super) flash: Option<bool>,
    pub(super) loom: Option<bool>,
    pub(super) net_backend: Option<String>,
    pub(super) no_block: Option<bool>,
    pub(super) load: Option<bool>,
    /// Lanes named with `--lane`; one picks the lane to run, none the
    /// default lane.
    pub(super) lanes: Vec<String>,
    /// A filterset every lane the request runs is narrowed to. A
    /// passed-through `-E` is a union member, so it could widen a selection;
    /// this one only takes tests away.
    pub(super) narrow: Option<String>,
    /// Keep the original Cargo targets for an execution filter.
    pub(super) execution_only: bool,
    /// Origin of the requested filter.
    filter_origin: Option<FilterOrigin>,
    /// A configured platform the run is restricted to: only the tests
    /// declared for it, intersected with every other selection.
    pub(super) platform: Option<String>,
    pub(super) expected_tests: Option<PathBuf>,
    pub(super) selection_output: Option<PathBuf>,
    /// Write a nextest archive of the compiled suite and do not run tests.
    pub(super) archive_output: Option<PathBuf>,
    /// Run a nextest archive without compiling the suite.
    pub(super) replay_archive: Option<PathBuf>,
    pub(super) passthrough: Vec<String>,
    /// Run only the lane's share of the draft scope: the required packages and
    /// what the pull request names.
    pub(super) draft: bool,
    /// Run what a passed draft of the same merge left of the lane: the
    /// lane's tests outside the draft scope.
    pub(super) rest_of_draft: bool,
}

impl TestRequest {
    fn expect_tests(&mut self, value: Option<&str>) -> Result<()> {
        if self.expected_tests.is_some() {
            bail!("--expected-tests may be supplied only once");
        }
        match value {
            Some(path) if !path.trim().is_empty() => {
                self.expected_tests = Some(PathBuf::from(path));
                Ok(())
            }
            _ => bail!("--expected-tests needs a path to an exact identity TSV"),
        }
    }

    pub(super) fn parse(args: &[String]) -> Result<Self> {
        let mut request = Self {
            lanes: Vec::new(),
            net_backend: None,
            no_block: None,
            load: None,
            loom: None,
            narrow: None,
            execution_only: false,
            filter_origin: None,
            platform: None,
            expected_tests: None,
            selection_output: None,
            archive_output: None,
            replay_archive: None,
            passthrough: Vec::new(),
            flash: None,
            draft: false,
            rest_of_draft: false,
        };
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--" => {
                    request.passthrough.push(arg.clone());
                    request.passthrough.extend(iter.cloned());
                    break;
                }
                "--flash=off" | "--flash=false" | "--no-flash" => request.flash = Some(false),
                "--flash=on" | "--flash=true" => request.flash = Some(true),
                "--flash" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--flash requires a value"))?;
                    request.flash = Some(parse_toggle("flash", value)?);
                }
                "--no-block=off" | "--no-block=false" => request.no_block = Some(false),
                "--no-block=on" | "--no-block=true" => request.no_block = Some(true),
                "--no-block" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--no-block requires a value"))?;
                    request.no_block = Some(parse_toggle("no-block", value)?);
                }
                "--load=off" | "--load=false" => request.load = Some(false),
                "--load=on" | "--load=true" => request.load = Some(true),
                "--load" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--load requires a value"))?;
                    request.load = Some(parse_toggle("load", value)?);
                }
                "--draft" => request.draft = true,
                "--rest-of-draft" => request.rest_of_draft = true,
                "--loom=off" | "--loom=false" | "--no-loom" => request.loom = Some(false),
                "--loom=on" | "--loom=true" => request.loom = Some(true),
                "--loom" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--loom requires a value"))?;
                    request.loom = Some(parse_toggle("loom", value)?);
                }
                "--lane" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--lane requires a value"))?;
                    request.lanes.push(value.clone());
                }
                "--narrow" => {
                    request.set_filter(iter.next().map(String::as_str), false)?;
                }
                "--platform" => request.restrict_to(iter.next().map(String::as_str))?,
                "--expected-tests" => {
                    request.expect_tests(iter.next().map(String::as_str))?;
                }
                "--selection-output" => {
                    request.select_to(iter.next().map(String::as_str))?;
                }
                "--archive-output" => {
                    request.archive_to(iter.next().map(String::as_str))?;
                }
                "--replay-archive" => {
                    request.replay_from(iter.next().map(String::as_str))?;
                }
                "--net-backend" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--net-backend requires a value"))?;
                    request.net_backend = Some(value.clone());
                }
                _ if arg.starts_with("--flash=") => {
                    let value = arg.trim_start_matches("--flash=");
                    request.flash = Some(parse_toggle("flash", value)?);
                }
                _ if arg.starts_with("--no-block=") => {
                    let value = arg.trim_start_matches("--no-block=");
                    request.no_block = Some(parse_toggle("no-block", value)?);
                }
                _ if arg.starts_with("--load=") => {
                    let value = arg.trim_start_matches("--load=");
                    request.load = Some(parse_toggle("load", value)?);
                }
                _ if arg.starts_with("--loom=") => {
                    let value = arg.trim_start_matches("--loom=");
                    request.loom = Some(parse_toggle("loom", value)?);
                }
                _ if arg.starts_with("--lane=") => {
                    let value = arg.trim_start_matches("--lane=");
                    request.lanes.push(value.to_owned());
                }
                _ if arg.starts_with("--narrow=") => {
                    request.set_filter(arg.strip_prefix("--narrow="), false)?;
                }
                _ if arg.starts_with("--execution-filter=") => {
                    request.set_filter(arg.strip_prefix("--execution-filter="), true)?;
                }
                "--filter-origin" => {
                    request.set_origin(iter.next().map(String::as_str))?;
                }
                _ if arg.starts_with("--filter-origin=") => {
                    request.set_origin(arg.strip_prefix("--filter-origin="))?;
                }
                _ if arg.starts_with("--platform=") => {
                    request.restrict_to(arg.strip_prefix("--platform="))?;
                }
                _ if arg.starts_with("--expected-tests=") => {
                    request.expect_tests(arg.strip_prefix("--expected-tests="))?;
                }
                _ if arg.starts_with("--selection-output=") => {
                    request.select_to(arg.strip_prefix("--selection-output="))?;
                }
                _ if arg.starts_with("--archive-output=") => {
                    request.archive_to(arg.strip_prefix("--archive-output="))?;
                }
                _ if arg.starts_with("--replay-archive=") => {
                    request.replay_from(arg.strip_prefix("--replay-archive="))?;
                }
                _ if arg.starts_with("--net-backend=") => {
                    let value = arg.trim_start_matches("--net-backend=");
                    request.net_backend = Some(value.to_owned());
                }
                _ => request.passthrough.push(arg.clone()),
            }
        }
        if request.draft && request.rest_of_draft {
            bail!("--draft and --rest-of-draft name the two halves of one selection");
        }
        if request.archive_output.is_some() && request.replay_archive.is_some() {
            bail!("--archive-output and --replay-archive name opposite sides of one handoff");
        }
        if request.expected_tests.is_some() {
            request.validate_expected_selection()?;
        }
        if request.filter_origin.is_some() && request.narrow.is_none() {
            bail!("--filter-origin needs --narrow or --execution-filter");
        }
        if request.filter_origin == Some(FilterOrigin::Automatic) && !request.execution_only {
            bail!("--filter-origin=automatic requires --execution-filter");
        }
        Ok(request)
    }

    pub(super) fn execution_args(&self) -> Vec<String> {
        let mut args = self.passthrough.clone();
        let boundary = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        let explicit = args[..boundary]
            .iter()
            .any(|arg| arg == "--no-tests" || arg.starts_with("--no-tests="));
        let allow_empty = self.filter_origin == Some(FilterOrigin::Automatic)
            || (self.narrow.is_none() && (self.draft || self.rest_of_draft));
        if allow_empty && !explicit {
            args.insert(boundary, "--no-tests=pass".to_owned());
        }
        args
    }

    fn set_origin(&mut self, value: Option<&str>) -> Result<()> {
        if self.filter_origin.is_some() {
            bail!("supply --filter-origin only once");
        }
        match value.filter(|value| !value.trim().is_empty()) {
            Some("automatic") => {
                self.filter_origin = Some(FilterOrigin::Automatic);
                Ok(())
            }
            Some("explicit") => {
                self.filter_origin = Some(FilterOrigin::Explicit);
                Ok(())
            }
            Some(other) => bail!("unsupported filter origin: {other}"),
            None => bail!("--filter-origin needs automatic or explicit"),
        }
    }

    fn set_filter(&mut self, value: Option<&str>, execution_only: bool) -> Result<()> {
        if self.narrow.is_some() {
            bail!("supply only one test filter with --narrow or --execution-filter");
        }
        let Some(filter) = value.filter(|value| !value.trim().is_empty()) else {
            let flag = if execution_only {
                "--execution-filter"
            } else {
                "--narrow"
            };
            bail!("{flag} needs a filterset");
        };
        self.narrow = Some(filter.to_owned());
        self.execution_only = execution_only;
        Ok(())
    }

    fn restrict_to(&mut self, value: Option<&str>) -> Result<()> {
        if self.platform.is_some() {
            bail!("--platform may be supplied only once");
        }
        let platform = value
            .filter(|platform| !platform.trim().is_empty() && !platform.starts_with('-'))
            .context("--platform needs a platform name")?;
        self.platform = Some(platform.to_owned());
        Ok(())
    }

    fn select_to(&mut self, value: Option<&str>) -> Result<()> {
        if self.selection_output.is_some() {
            bail!("--selection-output may be supplied only once");
        }
        let path = value
            .filter(|path| !path.trim().is_empty() && !path.starts_with('-'))
            .context("--selection-output needs a path")?;
        self.selection_output = Some(PathBuf::from(path));
        Ok(())
    }

    fn archive_to(&mut self, value: Option<&str>) -> Result<()> {
        if self.archive_output.is_some() {
            bail!("--archive-output may be supplied only once");
        }
        self.archive_output = Some(archive_path("--archive-output", value)?);
        Ok(())
    }

    fn replay_from(&mut self, value: Option<&str>) -> Result<()> {
        if self.replay_archive.is_some() {
            bail!("--replay-archive may be supplied only once");
        }
        self.replay_archive = Some(archive_path("--replay-archive", value)?);
        Ok(())
    }

    fn validate_expected_selection(&self) -> Result<()> {
        if self.draft || self.rest_of_draft {
            bail!(
                "--expected-tests requires one lane and cannot be combined with --draft or \
                 --rest-of-draft"
            );
        }
        super::inventory::inventory_args(&self.passthrough)?;
        Ok(())
    }
}

fn archive_path(flag: &str, value: Option<&str>) -> Result<PathBuf> {
    let path = value
        .filter(|path| !path.trim().is_empty() && !path.starts_with('-'))
        .with_context(|| format!("{flag} needs a path"))?;
    Ok(PathBuf::from(path))
}

fn parse_toggle(name: &str, value: &str) -> Result<bool> {
    match value {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => bail!("unsupported {name} mode: {value}"),
    }
}

/// Cargo and nextest build flags that an archive already contains.
pub(super) fn archive_build_args(caller: &[String]) -> Result<Vec<String>> {
    filter_runner_args(caller, ArgSet::Archive)
}

/// Runtime nextest flags that a replay can apply without Cargo.
pub(super) fn replay_runtime_args(caller: &[String]) -> Result<Vec<String>> {
    filter_runner_args(caller, ArgSet::Replay)
}

#[derive(Clone, Copy)]
enum ArgSet {
    Archive,
    Replay,
}

fn filter_runner_args(caller: &[String], set: ArgSet) -> Result<Vec<String>> {
    const ARCHIVE_DROP_FLAGS: &[&str] = &[
        "--fail-fast",
        "--ff",
        "--no-fail-fast",
        "--nff",
        "--no-capture",
        "--no-output-indent",
        "--hide-progress-bar",
        "--no-input-handler",
        "--ignore-default-filter",
    ];
    const ARCHIVE_DROP_VALUES: &[&str] = &[
        "-j",
        "--test-threads",
        "--jobs",
        "--retries",
        "--flaky-result",
        "--max-fail",
        "--debugger",
        "--tracer",
        "--no-tests",
        "--stress-count",
        "--stress-duration",
        "--failure-output",
        "--success-output",
        "--status-level",
        "--final-status-level",
        "--show-progress",
        "--max-progress-running",
        "--message-format",
        "--message-format-version",
        "-E",
        "--filterset",
        "--filter-expr",
        "--run-ignored",
        "--partition",
        "--archive-file",
        "--archive-format",
    ];
    const REPLAY_DROP_FLAGS: &[&str] = &[
        "--workspace",
        "--all-targets",
        "--lib",
        "--bins",
        "--tests",
        "--examples",
        "--benches",
        "--locked",
        "--timings",
        "--no-run",
        "--release",
        "--offline",
        "--frozen",
        "--all-features",
        "--no-default-features",
    ];
    const REPLAY_DROP_VALUES: &[&str] = &[
        "-p",
        "--package",
        "--exclude",
        "--bin",
        "--example",
        "--test",
        "--bench",
        "-F",
        "--features",
        "--build-jobs",
        "--cargo-profile",
        "--target",
        "--target-dir",
        "--manifest-path",
        "--cargo-message-format",
        "--config",
        "-Z",
        "--archive-file",
        "--archive-format",
    ];
    let (drop_flags, drop_values) = match set {
        ArgSet::Archive => (ARCHIVE_DROP_FLAGS, ARCHIVE_DROP_VALUES),
        ArgSet::Replay => (REPLAY_DROP_FLAGS, REPLAY_DROP_VALUES),
    };
    let mut kept = Vec::new();
    let mut args = caller.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            if matches!(set, ArgSet::Replay) {
                kept.push(arg.clone());
                kept.extend(args.cloned());
            }
            break;
        }
        let (flag, attached) = arg
            .split_once('=')
            .map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        if drop_flags.contains(&flag) {
            continue;
        }
        if drop_values.contains(&flag) {
            if !attached {
                args.next()
                    .with_context(|| format!("`{arg}` needs a value"))?;
            }
            continue;
        }
        kept.push(arg.clone());
        if !attached && takes_value(flag) {
            kept.push(
                args.next()
                    .with_context(|| format!("`{arg}` needs a value"))?
                    .clone(),
            );
        }
    }
    Ok(kept)
}

fn takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-p" | "--package"
            | "--exclude"
            | "--bin"
            | "--example"
            | "--test"
            | "--bench"
            | "-F"
            | "--features"
            | "--build-jobs"
            | "--cargo-profile"
            | "--target"
            | "--target-dir"
            | "--manifest-path"
            | "--cargo-message-format"
            | "--config"
            | "-Z"
            | "--partition"
            | "--platform-filter"
            | "-E"
            | "--filterset"
            | "--filter-expr"
            | "-P"
            | "--profile"
            | "--config-file"
            | "--user-config-file"
            | "--tool-config-file"
            | "--archive-file"
            | "--archive-format"
            | "-j"
            | "--test-threads"
            | "--jobs"
            | "--retries"
            | "--no-tests"
            | "--color"
            | "--run-ignored"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_output_is_consumed_before_forwarding_runner_arguments() {
        for args in [
            vec!["--selection-output=selection.json", "--profile", "ci"],
            vec!["--selection-output", "selection.json", "--profile", "ci"],
        ] {
            let request =
                TestRequest::parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())
                    .unwrap();
            assert_eq!(
                request.selection_output,
                Some(PathBuf::from("selection.json"))
            );
            assert_eq!(request.passthrough, ["--profile", "ci"]);
        }
    }

    #[test]
    fn automatic_filter_origin_requires_an_execution_filter() {
        let automatic = TestRequest::parse(&[
            "--execution-filter=binary_id(=subject::excluded)".to_owned(),
            "--filter-origin=automatic".to_owned(),
        ])
        .unwrap();
        assert!(automatic.execution_only);
        assert_eq!(automatic.filter_origin, Some(FilterOrigin::Automatic));
        let explicit = TestRequest::parse(&[
            "--execution-filter=binary_id(=subject::excluded)".to_owned(),
            "--filter-origin=explicit".to_owned(),
        ])
        .unwrap();
        assert!(explicit.execution_only);
        assert_eq!(explicit.filter_origin, Some(FilterOrigin::Explicit));
        assert!(
            TestRequest::parse(&[
                "--narrow=binary_id(=subject::excluded)".to_owned(),
                "--filter-origin=automatic".to_owned(),
            ])
            .is_err()
        );
        assert!(TestRequest::parse(&["--filter-origin=automatic".to_owned()]).is_err());
    }

    #[test]
    fn automatic_empty_policy_stays_before_the_test_argument_separator() {
        for (extra, expected) in [
            (
                vec!["--", "--nocapture"],
                vec!["--no-tests=pass", "--", "--nocapture"],
            ),
            (
                vec!["--", "--no-tests=fail"],
                vec!["--no-tests=pass", "--", "--no-tests=fail"],
            ),
            (
                vec!["--", "--filter-origin=explicit"],
                vec!["--no-tests=pass", "--", "--filter-origin=explicit"],
            ),
            (
                vec!["--no-tests=fail", "--", "--nocapture"],
                vec!["--no-tests=fail", "--", "--nocapture"],
            ),
        ] {
            let args = [
                "--execution-filter=test(subject)",
                "--filter-origin=automatic",
            ]
            .into_iter()
            .chain(extra)
            .map(str::to_owned)
            .collect::<Vec<_>>();
            let request = TestRequest::parse(&args).unwrap();
            assert_eq!(request.execution_args(), expected);
        }
    }

    #[test]
    fn selection_output_requires_one_unambiguous_path() {
        for args in [
            vec!["--selection-output"],
            vec!["--selection-output="],
            vec!["--selection-output", " "],
            vec!["--selection-output", "--profile", "ci"],
            vec![
                "--selection-output=one.json",
                "--selection-output",
                "two.json",
            ],
            vec![
                "--selection-output",
                "one.json",
                "--selection-output=two.json",
            ],
        ] {
            assert!(
                TestRequest::parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())
                    .is_err()
            );
        }
    }
}
