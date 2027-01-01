use super::shell::argv0;

pub(super) fn subcommand_index(
    tokens: &[String],
    mut idx: usize,
    mut advance: impl FnMut(&str) -> Option<usize>,
) -> usize {
    while let Some(arg) = tokens.get(idx) {
        if arg == "--" {
            return idx + 1;
        }
        let Some(step) = advance(arg) else {
            break;
        };
        idx += step;
    }
    idx
}

pub(super) fn cargo_subcommand(tokens: &[String]) -> Option<(&str, &[String])> {
    const CARGO_VALUE_FLAGS: &[&str] = &[
        "--color",
        "--config",
        "--manifest-path",
        "--message-format",
        "--target",
        "--target-dir",
        "-C",
        "-Z",
        "-j",
        "--jobs",
    ];
    if argv0(tokens)? != "cargo" {
        return None;
    }
    let mut idx = 1;
    if tokens.get(idx).is_some_and(|arg| arg.starts_with('+')) {
        idx += 1;
    }
    idx = subcommand_index(tokens, idx, |arg| {
        if CARGO_VALUE_FLAGS.contains(&arg) {
            Some(2)
        } else if arg.starts_with('-') {
            Some(1)
        } else {
            None
        }
    });
    let subcommand = tokens.get(idx)?.as_str();
    Some((subcommand, &tokens[idx + 1..]))
}

pub(super) fn is_full_test_harness(tokens: &[String]) -> bool {
    match argv0(tokens) {
        Some("just") => tokens.get(1).is_some_and(|arg| arg == "test"),
        Some("cargo") => {
            let Some((subcommand, rest)) = cargo_subcommand(tokens) else {
                return false;
            };
            subcommand == "xtask" && rest.first().is_some_and(|arg| arg == "test")
        }
        _ => false,
    }
}

pub(super) fn is_broad_cargo_test(args: &[String]) -> bool {
    !has_scoping_flag(args) && !has_test_filter(args)
}

pub(super) fn is_broad_nextest(args: &[String]) -> bool {
    let Some((run_idx, _)) = args.iter().enumerate().find(|(_, arg)| *arg == "run") else {
        return false;
    };
    let run_args = &args[run_idx + 1..];
    !has_nextest_scope(run_args)
}

fn has_scoping_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-m" | "--manifest-path"
                | "-p"
                | "--package"
                | "--test"
                | "--tests"
                | "--bin"
                | "--bins"
                | "--lib"
                | "--example"
                | "--examples"
                | "--bench"
                | "--benches"
        ) || arg.starts_with("--manifest-path=")
            || arg.starts_with("--package=")
            || arg.starts_with("--test=")
            || arg.starts_with("--bin=")
            || arg.starts_with("--example=")
            || arg.starts_with("--bench=")
            || ((arg.starts_with("-m") || arg.starts_with("-p")) && arg.len() > 2)
    })
}

fn has_nextest_scope(args: &[String]) -> bool {
    const NEXTEST_VALUE_FLAGS: &[&str] = &[
        "--archive-file",
        "--archive-format",
        "--binaries-metadata",
        "--build-jobs",
        "--cargo-profile",
        "--cargo-metadata",
        "--color",
        "--config",
        "--config-file",
        "--exclude",
        "--extract-to",
        "--failure-output",
        "--final-status-level",
        "-F",
        "--features",
        "--max-fail",
        "--message-format",
        "--message-format-version",
        "--no-tests",
        "-P",
        "--partition",
        "--platform-filter",
        "--profile",
        "--retries",
        "--run-ignored",
        "--show-progress",
        "--status-level",
        "--stress-count",
        "--stress-duration",
        "--success-output",
        "--target",
        "--target-dir",
        "--target-dir-remap",
        "--test-threads",
        "--tool-config-file",
        "--workspace-remap",
        "-Z",
        "-j",
        "--jobs",
    ];
    args_end_with_filter_target(args, NEXTEST_VALUE_FLAGS, |idx, arg| {
        has_scoping_flag(&args[idx..=idx])
            || matches!(arg, "-E" | "--filter-expr" | "--filterset")
            || (arg.starts_with("-E") && arg.len() > 2)
            || arg.starts_with("--filter-expr=")
            || arg.starts_with("--filterset=")
    })
}

fn has_test_filter(args: &[String]) -> bool {
    const TEST_VALUE_FLAGS: &[&str] = &[
        "--color",
        "--config",
        "--exclude",
        "-F",
        "--profile",
        "--features",
        "--message-format",
        "--target",
        "--target-dir",
        "-Z",
        "-j",
        "--jobs",
    ];
    args_end_with_filter_target(args, TEST_VALUE_FLAGS, |_, _| false)
}

fn args_end_with_filter_target(
    args: &[String],
    value_flags: &[&str],
    mut scope_hit: impl FnMut(usize, &str) -> bool,
) -> bool {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if scope_hit(idx, arg) {
            return true;
        }
        if arg == "--" {
            return has_harness_filter(&args[idx + 1..]);
        }
        if value_flags.contains(&arg.as_str()) {
            idx += 2;
            continue;
        }
        if arg.starts_with('-') {
            idx += 1;
            continue;
        }
        return true;
    }
    false
}

fn has_harness_filter(args: &[String]) -> bool {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if matches!(arg.as_str(), "--format" | "--skip" | "--test-threads") {
            idx += 2;
            continue;
        }
        if arg.starts_with("--format=")
            || arg.starts_with("--skip=")
            || arg.starts_with("--test-threads=")
            || arg.starts_with('-')
        {
            idx += 1;
            continue;
        }
        if !arg.is_empty() {
            return true;
        }
        idx += 1;
    }
    false
}
