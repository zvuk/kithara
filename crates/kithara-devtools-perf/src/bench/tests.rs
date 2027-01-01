use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use clap::Parser;
use kithara_devtools_context::Ctx;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    AllocatorPolicy, BenchArgs, BenchCommand, BenchMode, Binary, Log, PREFLIGHT_BINARY_DIR,
    PREFLIGHT_BINARY_FORMAT, Preflight, Request, Sources, Target, build_targets, callback_ids,
    ensure_no_criterion_results, execute, host_identity, metadata, run, run_measurements, select,
    select_targets, sha256, targets,
};
use crate::bench::source;

pub(in super::super) fn command(root: &Path, program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

const KERNEL_SOURCE: &str = r#"
use std::{env, fs::{self, OpenOptions}, io::Write};
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let ids = include_str!("../ids");
    assert!(
        args.iter().any(|arg| arg == "--criterion" || arg == "--allocations"),
        "fixture requires an explicit Metabench engine selector"
    );
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .expect("runner must pass CARGO_TARGET_DIR for unit-dir executables");
    assert!(
        fs::canonicalize(env::current_exe().unwrap())
            .unwrap()
            .starts_with(fs::canonicalize(target_dir).unwrap()),
        "CARGO_TARGET_DIR must own the benchmark executable"
    );
    let mut filter = String::new();
    let mut first = true;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--criterion-arg" && index + 1 < args.len() {
            if first {
                filter = args[index + 1].clone();
                first = false;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    let (ids, filter) = match filter.strip_prefix("inventory/") {
        Some(case) => {
            let (index, filter) = case.split_once('/').unwrap();
            (ids.split("\n---\n").nth(index.parse().unwrap()).unwrap(), filter)
        }
        None => (ids, filter.as_str()),
    };
    let list = args.iter().any(|arg| arg == "--list");
    let test = args.iter().any(|arg| arg == "--test");
    let preflight_filter = if filter == "paired" {
        Some((true, None))
    } else if filter == "head-only" {
        Some((false, None))
    } else if let Some(case_id) = filter.strip_prefix("paired/") {
        Some((true, Some(case_id)))
    } else if let Some(case_id) = filter.strip_prefix("head-only/") {
        Some((false, Some(case_id)))
    } else {
        None
    };
    if let Some((paired, case_id)) = preflight_filter {
        if list || test {
            let invoked = env::args_os().next().unwrap();
            assert_eq!(
                fs::canonicalize(&invoked).unwrap(),
                fs::canonicalize(env::current_exe().unwrap()).unwrap()
            );
            let mode = if test { "--test" } else { "--list" };
            let mut events = OpenOptions::new().create(true).append(true).open(EVENTS).unwrap();
            writeln!(events, "{mode}:{filter}:{}", invoked.to_str().unwrap()).unwrap();
            let mut selected: Vec<_> = ids.lines()
                .filter(|id| !paired || !id.starts_with("forms/"))
                .filter(|id| case_id.is_none_or(|wanted| *id == wanted || id.starts_with("forms/")))
                .collect();
            if test && selected.contains(&"group/reverse") {
                selected.reverse();
            }
            for id in selected {
                match mode {
                    "--list" => println!("{id}: benchmark"),
                    "--test" => {
                        println!("Testing {id}");
                        match id {
                            "group/exit" => std::process::exit(2),
                            "group/no-success" => return,
                            "group/duplicate" => println!("Success\nTesting {id}"),
                            "group/artifact" => {
                                let home = env::var("CRITERION_HOME").unwrap();
                                fs::write(std::path::Path::new(&home).join("sample.json"), "{}").unwrap();
                            }
                            _ => {}
                        }
                        println!("Success");
                    }
                    _ => unreachable!(),
                }
            }
            return;
        }
        let mut events = OpenOptions::new().create(true).append(true).open(EVENTS).unwrap();
        writeln!(events, "timing").unwrap();
        std::process::exit(4);
    }
    if list {
        for id in ids.lines() { println!("{id}: benchmark"); }
        return;
    }
    if args.iter().any(|arg| arg == "--allocations") {
        let output = args.windows(2)
            .find(|pair| pair[0] == "--export-json")
            .map(|pair| pair[1].clone())
            .unwrap();
        let entries: Vec<_> = ids.lines()
            .filter(|id| *id != "group/missing")
            .map(|id| format!(
                "{{\"identity\":{id:?},\"results\":{{\"alloc_tracker\":{{\"metrics\":{{\"Allocations\":{{\"value\":2}},\"Allocated bytes\":{{\"value\":128}}}},\"raw_artifacts\":[\"runs/1/allocations/0.json\"]}}}}}}"
            ))
            .collect();
        fs::write(output, format!("{{\"entries\":[{}]}}", entries.join(","))).unwrap();
        if let Some(path) = env::var_os("KITHARA_BENCH_OBSERVATIONS") {
            let observations: Vec<_> = ids.lines()
                .filter(|id| *id != "group/missing")
                .map(|id| format!(
                    "{{\"identity\":{id:?},\"observation\":{{\"heap\":{{\"held_bytes\":0,\"peak_bytes\":0,\"baseline_bytes\":64,\"window\":\"reset; action; read\",\"policy\":\"counting\",\"inner_backend\":\"system\"}}}}}}"
                ))
                .collect();
            fs::write(path, format!("{}\n", observations.join("\n"))).unwrap();
        }
        let mut events = OpenOptions::new().create(true).append(true).open(EVENTS).unwrap();
        writeln!(events, "allocation:{}", include_str!("../arm").trim()).unwrap();
        return;
    }
    let mut events = OpenOptions::new().create(true).append(true).open(EVENTS).unwrap();
    writeln!(events, "run:{}", include_str!("../arm").trim()).unwrap();
    println!("{args:?}");
}
"#;

fn fixture(base_ids: &str, head_ids: &str) -> (TempDir, Ctx, String) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repository");
    fs::create_dir_all(root.join("benches")).unwrap();
    fs::create_dir(root.join(".config")).unwrap();
    let events = format!("{:?}", temp.path().join("events"));
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"
[workspace]
[workspace.package]
repository = {repository:?}
[package]
name = "fixture-bench"
version = "0.1.0"
edition = "2024"
[features]
spectrum = []
portable = []
[[bench]]
name = "kernel"
harness = false
required-features = ["spectrum", "portable"]
"#,
            repository = root.to_str().unwrap()
        ),
    )
    .unwrap();
    fs::write(
        root.join("benches/kernel.rs"),
        KERNEL_SOURCE.replace("EVENTS", &events),
    )
    .unwrap();
    let config = "[tools.critcmp]\nprogram = 'missing-benchmark-comparison-tool'\n";
    fs::write(root.join(".config/xtask.toml"), config).unwrap();
    fs::write(root.join("arm"), "base").unwrap();
    fs::write(root.join("ids"), base_ids).unwrap();
    command(&root, "cargo", &["generate-lockfile", "--offline"]);
    command(&root, "git", &["init", "--quiet"]);
    command(&root, "git", &["config", "user.name", "bench fixture"]);
    command(
        &root,
        "git",
        &["config", "user.email", "bench@example.invalid"],
    );
    command(&root, "git", &["add", "."]);
    command(
        &root,
        "git",
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    let base = command(&root, "git", &["rev-parse", "HEAD"]);
    fs::write(root.join("arm"), "head").unwrap();
    fs::write(root.join("ids"), head_ids).unwrap();
    command(&root, "git", &["add", "."]);
    command(
        &root,
        "git",
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "head",
        ],
    );
    let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).unwrap();
    (temp, ctx, base)
}

const FIXTURE_CHILD: &str = "KITHARA_TEST_BENCH_FIXTURE_CHILD";

fn run_fixture_child(child: &mut Command) {
    let sandbox = tempfile::tempdir().expect("private Cargo home");
    let output = child
        .env(FIXTURE_CHILD, "1")
        .env("CARGO_HOME", sandbox.path())
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .expect("run the benchmark fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn in_fixture_child(name: &str) -> bool {
    if std::env::var_os(FIXTURE_CHILD).is_some() {
        return true;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    run_fixture_child(
        Command::new(std::env::current_exe().unwrap())
            .arg(format!("{module}::{name}"))
            .args(["--exact", "--nocapture"]),
    );
    false
}

#[cfg(unix)]
mod native {
    use std::{
        fs::{self, File},
        path::{Path, PathBuf},
        process::Command,
    };

    use super::{
        super::stream_output, Log, command,
        multiple_bench_targets_share_an_arm_and_keep_their_executables, run_fixture_child,
    };

    #[test]
    fn symlinked_target_preserves_shared_bench_executables() {
        const CHILD: &str = "KITHARA_TEST_BENCH_SYMLINK_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let target = PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
            assert!(target.symlink_metadata().unwrap().file_type().is_symlink());
            multiple_bench_targets_share_an_arm_and_keep_their_executables();
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let physical = temp.path().join("physical");
        let alias = temp.path().join("target");
        fs::create_dir(&physical).unwrap();
        std::os::unix::fs::symlink(&physical, &alias).unwrap();
        run_fixture_child(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "bench::command::tests::native::symlinked_target_preserves_shared_bench_executables",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("CARGO_TARGET_DIR", &alias),
        );
    }

    /// A child that writes to stdout and stderr before exiting, used to prove the
    /// bench build path streams stderr while keeping stdout as parseable JSON.
    fn stream_fixture(root: &Path) -> PathBuf {
        let source = root.join("stream_child.rs");
        fs::write(
            &source,
            r#"
use std::io::Write;
fn main() {
    let exit_code = std::env::args().nth(1).unwrap().parse().unwrap();
    if let Some(pid_file) = std::env::args_os().nth(2) {
        std::fs::write(pid_file, std::process::id().to_string()).unwrap();
    }
    std::io::stdout().write_all(b"{\"json\":true}").unwrap();
    std::io::stderr().write_all(b"stderr-before-exit\n").unwrap();
    std::process::exit(exit_code);
}
"#,
        )
        .unwrap();
        let binary = root.join("stream_child");
        command(
            root,
            "rustc",
            &[source.to_str().unwrap(), "-o", binary.to_str().unwrap()],
        );
        binary
    }

    #[test]
    fn bench_output_streams_stderr_and_keeps_stdout_json() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("bench-results.txt");
        let mut log = Log(File::create(&log_path).unwrap());
        let child = stream_fixture(temp.path());
        for exit_code in [0, 1] {
            let mut command = Command::new(&child);
            command.arg(exit_code.to_string());
            let result = log.output(&mut command, true);
            assert_eq!(
                result.is_ok(),
                exit_code == 0,
                "exit {exit_code} must propagate as failure"
            );
            if let Ok(output) = result {
                // stdout stays intact JSON even though stderr was streamed.
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap(),
                    r#"{"json":true}"#
                );
            }
        }
        // stderr reached the bench-results log file exactly once per run.
        let log = fs::read_to_string(&log_path).unwrap();
        assert_eq!(log.matches("stderr-before-exit").count(), 2);
    }

    /// A child that fills stdout beyond the pipe buffer while writing a stderr
    /// marker first. Proves the parent drains both pipes concurrently: a
    /// sequential stderr-then-stdout reader would block on the full stdout pipe and
    /// deadlock unless stdout is drained concurrently.
    fn pipe_pressure_fixture(root: &Path) -> PathBuf {
        let source = root.join("pipe_pressure_child.rs");
        fs::write(
            &source,
            r#"
use std::io::Write;
fn main() {
    std::io::stderr().write_all(b"pressure-stderr-before-exit\n").unwrap();
    let mut stdout = std::io::stdout().lock();
    // 8 MiB > any OS pipe buffer, so the child blocks unless the parent drains
    // stdout concurrently. Line-delimited JSON stays parseable.
    for index in 0..8 * 1024 * 1024 / 13 {
        writeln!(stdout, "{{\"i\":{index}}}").unwrap();
    }
}
"#,
        )
        .unwrap();
        let binary = root.join("pipe_pressure_child");
        command(
            root,
            "rustc",
            &[source.to_str().unwrap(), "-o", binary.to_str().unwrap()],
        );
        binary
    }

    #[test]
    fn bench_output_drains_full_stdout_pipe_without_deadlock() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("bench-results.txt");
        let mut log = Log(File::create(&log_path).unwrap());
        let child = pipe_pressure_fixture(temp.path());
        let mut command = Command::new(&child);
        let output = log.output(&mut command, true).unwrap();
        // stdout is fully drained (more than any OS pipe buffer) and stays
        // line-delimited JSON.
        assert!(
            output.stdout.len() >= 1024 * 1024,
            "expected stdout well beyond the pipe buffer, got {}",
            output.stdout.len()
        );
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            assert!(line.starts_with('{') && line.ends_with('}'), "{line:?}");
        }
        // stderr marker reached the log file even though stdout filled the pipe.
        assert!(
            fs::read_to_string(&log_path)
                .unwrap()
                .contains("pressure-stderr-before-exit")
        );
    }

    /// A read-only file yields EBADF on write, exercising the helper's error path.
    /// The helper must return the write error while still reaping the child, so the
    /// child is not left running (its drop neither kills nor reaps).
    #[test]
    fn bench_output_preserves_error_and_reaps_child() {
        let temp = tempfile::tempdir().unwrap();
        let mut read_only = File::open(temp.path()).unwrap();
        let child = stream_fixture(temp.path());
        let pid_file = temp.path().join("stream-child.pid");
        let mut command = Command::new(&child);
        command.arg("0").arg(&pid_file);
        let error = stream_output(&mut command, &mut read_only).unwrap_err();
        assert!(
            error.to_string().contains("Bad file descriptor"),
            "expected EBADF, got {error}"
        );
        let pid = fs::read_to_string(pid_file).unwrap();
        let child_state = Command::new("ps")
            .args(["-p", pid.trim(), "-o", "ppid="])
            .output()
            .unwrap();
        assert!(child_state.status.success() || child_state.status.code() == Some(1));
        let parent = String::from_utf8(child_state.stdout).unwrap();
        assert_ne!(parent.trim(), std::process::id().to_string());
    }
}

fn request(base: &str) -> Request {
    Request {
        target: "fixture-bench:kernel:portable,spectrum".into(),
        base: base.into(),
        ..Request::default()
    }
}

#[test]
fn bench_metadata_owns_targets_and_required_features() {
    let (_temp, ctx, _) = fixture("group/a", "group/a");
    let metadata = ctx.metadata().unwrap();
    assert_eq!(
        targets(metadata).iter().map(Target::id).collect::<Vec<_>>(),
        ["fixture-bench:kernel:portable,spectrum"]
    );
    assert_eq!(
        select(metadata, "fixture-bench:kernel:spectrum,portable").unwrap(),
        targets(metadata)
    );
    for invalid in [
        "fixture-bench",
        "other:kernel",
        "fixture-bench:kernel:spectrum",
        "fixture-bench:kernel:unknown",
    ] {
        assert!(select(metadata, invalid).is_err(), "{invalid}");
    }
}

#[test]
fn allocator_candidate_flags_extend_required_features() {
    let (_temp, ctx, _) = fixture("group/a", "group/a");
    let manifest = ctx.root.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("name = \"kernel\"", "name = \"kernel_mimalloc\"\npath = \"benches/kernel.rs\"")
            .replace("portable = []", "portable = []\nbench-mimalloc = []\nbench-mimalloc-v2 = []\nbench-mimalloc-override = []"),
    )
    .unwrap();
    let ctx = Ctx::load_from_manifest(&manifest).unwrap();
    let metadata = ctx.metadata().unwrap();
    let selected = select(metadata, "fixture-bench:kernel_mimalloc:portable,spectrum,bench-mimalloc,bench-mimalloc-v2,bench-mimalloc-override").unwrap();
    assert_eq!(selected[0].features.len(), 5);
    for features in ["portable,bench-mimalloc", "portable,spectrum,unknown"] {
        assert!(
            select(
                metadata,
                &format!("fixture-bench:kernel_mimalloc:{features}")
            )
            .is_err()
        );
    }
}

#[test]
fn native_manifest_companions_do_not_join_ordinary_bench_selection() {
    let (temp, ctx, _) = fixture("group/a", "group/a");
    let mut log = Log::create(&temp.path().join("source-pin.log")).unwrap();
    assert!(source::clean_commit(&ctx.root, &mut log).unwrap().is_some());
    let path = ctx.root.join("Cargo.toml");
    let mut manifest = fs::read_to_string(&path).unwrap();
    manifest.push_str("\n[package.metadata.kithara.bench.kernel]\nmode = 'native-decode'\n");
    fs::write(&path, manifest).unwrap();
    assert!(source::clean_commit(&ctx.root, &mut log).unwrap().is_none());
    let metadata = metadata(&ctx.root, "cargo").unwrap();
    assert!(select(&metadata, "").unwrap().is_empty());
    assert!(select(&metadata, "fixture-bench:kernel").is_err());
    assert_eq!(
        source::select_native(&metadata, "fixture-bench:kernel").unwrap(),
        targets(&metadata)
    );
}

#[test]
fn bench_builds_precede_measurements_and_head_only_needs_no_critcmp() {
    if !in_fixture_child("bench_builds_precede_measurements_and_head_only_needs_no_critcmp") {
        return;
    }
    let (temp, ctx, base) = fixture("group/a", "group/a");
    let filter = "group/.*(a|b)$; $(false)";
    let mut head = request("");
    head.filter = filter.into();
    for _ in 0..2 {
        fs::write(temp.path().join("events"), "").unwrap();
        execute(&ctx, &head, true, None).unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join("events")).unwrap(),
            "run:head\n"
        );
        let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
        assert!(log.contains(&format!("os={}", std::env::consts::OS)));
        assert!(log.contains(&format!("arch={}", std::env::consts::ARCH)));
        assert!(!log.contains("missing-benchmark-comparison-tool"));
        assert!(log.contains(&format!("{:?}", filter)));
        assert_builds_before_measurements(&log, 1);
    }

    fs::write(temp.path().join("events"), "").unwrap();
    let error = execute(&ctx, &request(&base), true, None).unwrap_err();
    assert_eq!(error.to_string(), "start benchmark command");
    assert_eq!(
        fs::read_to_string(temp.path().join("events")).unwrap(),
        "run:base\nrun:head\n"
    );
    let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
    assert_builds_before_measurements(&log, 2);
    assert!(log.contains("missing-benchmark-comparison-tool"));
}

fn assert_builds_before_measurements(log: &str, builds: usize) {
    let before_measurement = log.split_once("\"--save-baseline\"").unwrap().0;
    let directories: BTreeSet<_> = before_measurement
        .lines()
        .filter_map(|line| line.split_once("CARGO_TARGET_DIR=\""))
        .map(|(_, path)| path.split('"').next().unwrap())
        .collect();
    assert_eq!(
        directories.len(),
        builds,
        "builds need distinct owned directories"
    );
    assert_eq!(log.matches("\"--no-run\"").count(), builds);
    assert!(!before_measurement.contains("\"-v\""));
    assert_eq!(before_measurement.matches("\"--no-run\"").count(), builds);
}

#[test]
fn multiple_bench_targets_share_an_arm_and_keep_their_executables() {
    if !in_fixture_child("multiple_bench_targets_share_an_arm_and_keep_their_executables") {
        return;
    }
    let (temp, ctx, _) = fixture("group/a", "group/a");
    let manifest = ctx.root.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{text}\n[[bench]]\nname = 'alternate'\nharness = false\nrequired-features = ['portable']\n")).unwrap();
    let identities = temp.path().join("identities");
    let source = KERNEL_SOURCE
        .replace("EVENTS", &format!("{:?}", temp.path().join("events")))
        .replace(
            "fn main() {",
            &format!(
                r#"fn main() {{
    let mut identities = OpenOptions::new().create(true).append(true).open({identities:?}).unwrap();
    let target = std::fs::canonicalize(env::var_os("CARGO_TARGET_DIR").unwrap()).unwrap();
    let executable = std::fs::canonicalize(env::current_exe().unwrap()).unwrap();
    writeln!(identities, "{{}}|{{}}", target.display(), executable.display()).unwrap();
"#
            ),
        );
    for bench in ["kernel", "alternate"] {
        fs::write(ctx.root.join(format!("benches/{bench}.rs")), &source).unwrap();
    }
    let mut all = request("");
    all.target.clear();
    all.filter.clear();
    execute(&ctx, &all, true, None).unwrap();
    let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
    let builds: Vec<_> = log
        .lines()
        .filter(|line| line.contains("\"--no-run\""))
        .collect();
    assert_eq!(builds.len(), 2, "every target is still built");
    for (bench, features) in [("kernel", "portable,spectrum"), ("alternate", "portable")] {
        let build = builds
            .iter()
            .find(|line| line.contains(&format!("\"--bench\" \"{bench}\"")))
            .unwrap();
        assert!(build.contains(&format!("\"--features\" \"{features}\"")));
        assert!(build.contains("\"--locked\"") && build.contains("\"--message-format=json\""));
    }
    let raw = fs::read_to_string(&identities).unwrap();
    let invocations: Vec<_> = raw
        .lines()
        .map(|line| line.split_once('|').unwrap())
        .collect();
    let targets: BTreeSet<_> = invocations.iter().map(|(target, _)| *target).collect();
    let executables: BTreeSet<_> = invocations
        .iter()
        .map(|(_, executable)| *executable)
        .collect();
    assert_eq!(
        targets.len(),
        1,
        "one source arm shares its target directory"
    );
    assert_eq!(
        executables.len(),
        2,
        "each bench keeps its executable identity"
    );
    for executable in executables {
        assert!(Path::new(executable).starts_with(targets.first().unwrap()));
    }

    let base = command(&ctx.root, "git", &["rev-parse", "HEAD"]);
    let mut paired = request(&base);
    paired.filter.clear();
    execute(&ctx, &paired, false, None).unwrap();
    let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
    let directories: BTreeSet<_> = log
        .lines()
        .filter(|line| line.contains("\"--no-run\""))
        .map(|line| {
            line.split_once("CARGO_TARGET_DIR=\"")
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap()
        })
        .collect();
    assert_eq!(directories.len(), 2, "base and head targets stay separate");
}

#[test]
fn bench_allocation_mode_retains_raw_and_canonical_case_results() {
    if !in_fixture_child("bench_allocation_mode_retains_raw_and_canonical_case_results") {
        return;
    }
    let (temp, ctx, _) = fixture("group/a", "group/a");
    let mut request = request("");
    request.mode = BenchMode::Allocation;
    request.allocator_policy = AllocatorPolicy::Counting;
    execute(&ctx, &request, true, None).unwrap();
    assert_eq!(
        fs::read_to_string(temp.path().join("events")).unwrap(),
        "allocation:head\n"
    );
    let results = fs::read_dir(ctx.root.join("bench-results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let host: Value =
        serde_json::from_slice(&fs::read(results.join("host.json")).unwrap()).unwrap();
    assert_eq!(host["os"], std::env::consts::OS);
    assert_eq!(host["arch"], std::env::consts::ARCH);
    assert!(host["host"].as_str().is_some_and(|name| !name.is_empty()));
    let raw: Value =
        serde_json::from_slice(&fs::read(results.join("kernel-head-allocation.json")).unwrap())
            .unwrap();
    assert_eq!(raw["entries"][0]["identity"], "group/a");
    let canonical: Value =
        serde_json::from_slice(&fs::read(results.join("kernel-head-canonical.json")).unwrap())
            .unwrap();
    assert_eq!(
        canonical["target"],
        "fixture-bench:kernel:portable,spectrum"
    );
    assert_eq!(canonical["allocator_policy"], "counting");
    assert_eq!(canonical["inner_backend"], "system");
    assert_eq!(canonical["cases"][0]["allocations"], 2);
    let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
    assert!(log.contains("\"--allocations\""));
    assert!(!log.contains("\"--save-baseline\""));
}

#[test]
fn bench_allocation_mode_rejects_missing_collection_results() {
    run_fixture_child(Command::new(std::env::current_exe().unwrap()).args(
        kithara_devtools_context::common::child_test_args(
            module_path!(),
            "missing_allocation_results_child",
        ),
    ));
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::command::tests::bench_allocation_mode_rejects_missing_collection_results)'"]
fn missing_allocation_results_child() {
    let (temp, ctx, _) = fixture("group/missing", "group/missing");
    let mut request = request("");
    request.mode = BenchMode::Allocation;
    let error = execute(&ctx, &request, true, None).unwrap_err();
    assert!(
        format!("{error:#}").contains("allocation report has no cases"),
        "{error:#}"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("events")).unwrap(),
        "allocation:head\n"
    );
}

#[test]
fn bench_refuses_empty_or_unpaired_ids_before_measurement() {
    if !in_fixture_child("bench_refuses_empty_or_unpaired_ids_before_measurement") {
        return;
    }
    let cases = [
        ("group/a", "", false),
        ("", "group/a", true),
        ("group/a", "group/b", true),
    ];
    let (temp, ctx, base) = inventory_fixture(&cases);
    let mut build_log = Log::create(&ctx.root.join("build.txt")).unwrap();
    let paired = request(&base);
    let sources = Sources::prepare(&ctx, &paired, false, &mut build_log).unwrap();
    let head_only = Sources::prepare(&ctx, &request(""), false, &mut build_log).unwrap();
    let targets = select_targets(&ctx, &sources, &paired.target).unwrap();
    let binaries = build_targets(&ctx, &sources, &targets, None, &mut build_log).unwrap();
    let [(Some(base_binary), head_binary)] = binaries.as_slice() else {
        panic!("expected one paired benchmark target");
    };
    for (index, &(base_ids, head_ids, compared)) in cases.iter().enumerate() {
        let mut case = request(if compared { &base } else { "" });
        case.filter = format!("inventory/{index}/");
        let mut log = Log::create(&ctx.root.join("bench-results.txt")).unwrap();
        let mut reuse = |binary: &Binary, root: &Path| {
            let (path, target) = binary.native_artifact();
            Binary::native_reuse(path, target, root, &ctx, &mut log).unwrap()
        };
        let source = if compared { &sources } else { &head_only };
        let baseline = source.base.as_ref().map(|root| reuse(base_binary, root));
        let head = reuse(head_binary, &source.head);
        let error = run_measurements(
            &ctx,
            &case,
            &host_identity(),
            source,
            &targets,
            vec![(baseline, head)],
            &mut log,
        )
        .unwrap_err();
        if base_ids == "group/a" && head_ids == "group/b" {
            assert_eq!(
                error.to_string(),
                "base/head Criterion IDs do not match; only in base: [\"group/a\"]; only in head: [\"group/b\"]"
            );
        } else {
            assert!(
                error.to_string().contains("selected no Criterion IDs"),
                "{error:#}"
            );
        }
        assert!(!temp.path().join("events").exists());
        assert!(
            !fs::read_to_string(ctx.root.join("bench-results.txt"))
                .unwrap()
                .contains("missing-benchmark-comparison-tool")
        );
    }
}

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    args: BenchArgs,
}

#[test]
fn bench_rejects_unknown_mode_and_allocator_policy() {
    for (option, value) in [
        ("--bench-mode", "gungraun"),
        ("--bench-allocator-policy", "unknown"),
    ] {
        assert!(Cli::try_parse_from(["bench", "run", option, value]).is_err());
    }
}

#[test]
fn bench_accepts_the_published_candidate_policy() {
    let cli =
        Cli::try_parse_from(["bench", "run", "--bench-allocator-policy", "mimalloc"]).unwrap();
    let BenchCommand::Run(request) = cli.args.command else {
        panic!("expected run command");
    };
    assert_eq!(request.allocator_policy, AllocatorPolicy::Mimalloc);
}

#[test]
fn bench_target_admission_explains_manifest_feature_differences() {
    let (temp, ctx, base) = fixture("group/a", "group/a");
    let manifest = ctx.root.join("Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest).unwrap().replace(
            "required-features = [\"spectrum\", \"portable\"]",
            "required-features = [\"portable\"]",
        ),
    )
    .unwrap();
    let mut request = request(&base);
    request.target = "fixture-bench:kernel".into();
    let error = execute(&ctx, &request, true, None).unwrap_err();
    assert_eq!(
        error.to_string(),
        "base/head benchmark targets or required features differ; only in base: [\"fixture-bench:kernel:portable,spectrum\"]; only in head: [\"fixture-bench:kernel:portable\"]"
    );
    assert!(!temp.path().join("events").exists());
    assert!(
        !fs::read_to_string(ctx.root.join("bench-results.txt"))
            .unwrap()
            .contains("\"--no-run\"")
    );
}

#[test]
fn bench_cli_preserves_target_source_mode_and_policy_parameters() {
    let cli = Cli::try_parse_from([
        "bench",
        "run",
        "--bench-target",
        "p:b:f",
        "--bench-filter",
        "group/(a|b)$",
        "--bench-ref",
        "feature/branch",
        "--bench-base-ref",
        "main",
    ])
    .unwrap();
    let BenchCommand::Run(request) = cli.args.command else {
        panic!("run command")
    };
    assert_eq!(
        (
            request.target.as_str(),
            request.filter.as_str(),
            request.head.as_str(),
            request.base.as_str()
        ),
        ("p:b:f", "group/(a|b)$", "feature/branch", "main")
    );
    assert_eq!(
        request.parameters(),
        [
            ("BENCH_TARGET", "p:b:f"),
            ("BENCH_FILTER", "group/(a|b)$"),
            ("BENCH_REF", "feature/branch"),
            ("BENCH_BASE_REF", "main"),
            ("BENCH_MODE", "timing"),
            ("BENCH_ALLOCATOR_POLICY", "system")
        ]
    );
}

fn case(id: &str) -> Value {
    json!({
        "id": id,
        "parameters": {"input": "shared"},
        "boundary": {
            "setup": "outside the measured action",
            "action": "one completed operation",
            "drop": "inside the measured action",
            "async_completion": "synchronous; no outstanding work",
        }
    })
}

fn preflight_request(ctx: &Ctx, base: &str, id: &str) -> (Request, Value) {
    preflight_request_with_filters(ctx, base, id, "paired", "head-only")
}

fn preflight_request_with_filters(
    ctx: &Ctx,
    base: &str,
    id: &str,
    paired_filter: &str,
    head_only_filter: &str,
) -> (Request, Value) {
    let mut request = request(base);
    request.head = command(&ctx.root, "git", &["rev-parse", "HEAD"]);
    let declaration = json!({
        "head": request.head,
        "baseline": "irrelevant-to-controller",
        "collections": {
            "z-paired": {
                "filter": paired_filter,
                "expected_base_ids": [id],
                "expected_head_ids": [id],
                "base_cases": [case(id)],
                "cases": [case(id)],
            },
            "a-forms": {
                "filter": head_only_filter,
                "expected_head_ids": [id, "forms/b"],
                "cases": [case(id), case("forms/b")],
            },
        },
    });
    (request, declaration)
}

#[test]
fn bench_preflight_builds_lists_then_executes_only_untimed_callbacks() {
    if !in_fixture_child("bench_preflight_builds_lists_then_executes_only_untimed_callbacks") {
        return;
    }
    let (temp, ctx, base) = fixture("group/a", "forms/b\ngroup/a");
    let (request, declaration) = preflight_request(&ctx, &base, "group/a");
    let raw = format!("{declaration}\n");
    execute(&ctx, &request, false, Some(&raw)).unwrap();

    let events = fs::read_to_string(temp.path().join("events")).unwrap();
    let calls: Vec<_> = events.lines().collect();
    assert_eq!(calls.len(), 6);
    for (actual, expected) in calls.iter().zip([
        "--list:paired:",
        "--list:paired:",
        "--list:head-only:",
        "--test:paired:",
        "--test:paired:",
        "--test:head-only:",
    ]) {
        assert!(actual.starts_with(expected), "{actual}");
    }
    let executable = |index: usize| calls[index].splitn(3, ':').nth(2).unwrap();
    assert_ne!(executable(0), executable(1));
    for index in [2, 4, 5] {
        assert_eq!(executable(1), executable(index));
    }
    assert_eq!(executable(0), executable(3));

    let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
    let builds: Vec<_> = log
        .lines()
        .filter(|line| line.contains("\"--no-run\""))
        .collect();
    assert_eq!(builds.len(), 2);
    assert_ne!(builds[0], builds[1]);
    for build in builds {
        assert!(build.contains("CARGO_PROFILE_BENCH_STRIP=\"none\""));
        assert!(build.contains("CARGO_TARGET_DIR="));
        assert!(build.contains("\"-v\""));
    }
    for marker in [
        "--sample-size",
        "--save-baseline",
        "missing-benchmark-comparison-tool",
    ] {
        assert!(!log.contains(marker), "{marker}");
    }
    assert!(log.contains(&sha256(raw.as_bytes())));
    let results = fs::read_dir(ctx.root.join("bench-results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        fs::read_to_string(results.join("a-forms/head/test.txt")).unwrap(),
        "Testing forms/b\nSuccess\nTesting group/a\nSuccess\n"
    );
    let admitted: Value =
        serde_json::from_slice(&fs::read(results.join("a-forms/head/cases.json")).unwrap())
            .unwrap();
    assert_eq!(admitted[0]["id"], "group/a");
    assert_eq!(admitted[1]["id"], "forms/b");
    assert_eq!(admitted[0]["parameters"]["input"], "shared");
    assert_eq!(
        admitted[0]["boundary"]["async_completion"],
        "synchronous; no outstanding work"
    );
    assert_eq!(admitted[0]["fingerprint"].as_str().unwrap().len(), 64);
    assert_ne!(admitted[0]["fingerprint"], admitted[1]["fingerprint"]);
    ensure_no_criterion_results(&results).unwrap();
    let proof = fs::read_to_string(results.join("provenance.txt")).unwrap();
    assert!(proof.contains(&format!("parent {base}")));
    assert!(proof.contains("CARGO_PROFILE_BENCH_STRIP=none"));
    for (arm, call) in [("base", 0), ("head", 1)] {
        let binary_dir = results.join(PREFLIGHT_BINARY_DIR);
        let digest = sha256(&fs::read(binary_dir.join(arm)).unwrap());
        let cargo_json = fs::read_to_string(binary_dir.join(format!("{arm}.cargo.json"))).unwrap();
        assert!(cargo_json.lines().any(|line| {
            let entry: Value = serde_json::from_str(line).unwrap();
            entry["reason"] == "compiler-artifact" && entry["executable"] == executable(call)
        }));
        assert!(proof.contains(&format!("{arm} {PREFLIGHT_BINARY_FORMAT} SHA-256 {digest}")));
        assert!(log.contains(&digest));
    }
}

#[test]
fn bench_preflight_rejects_inherited_criterion_debug() {
    if std::env::var_os("CRITERION_DEBUG").is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("bench_preflight_rejects_inherited_criterion_debug")
            .arg("--nocapture")
            .env("CRITERION_DEBUG", "")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let (temp, ctx, base) = fixture("group/a", "group/a\nforms/b");
    let (request, declaration) = preflight_request(&ctx, &base, "group/a");
    let actual = execute(&ctx, &request, false, Some(&declaration.to_string())).unwrap_err();
    assert!(actual.to_string().contains("CRITERION_DEBUG"), "{actual:#}");
    assert!(!ctx.root.join("bench-results.txt").exists());
    assert!(!temp.path().join("events").exists());
}

#[test]
fn bench_preflight_rejects_callback_reordering_for_the_same_binary() {
    if !in_fixture_child("bench_preflight_rejects_callback_reordering_for_the_same_binary") {
        return;
    }
    let (temp, ctx, base) = fixture("group/reverse\ngroup/a", "group/reverse\ngroup/a");
    let (request, mut declaration) = preflight_request(&ctx, &base, "group/a");
    let cases = json!(["group/a", "group/reverse"]);
    declaration["collections"] = json!({"paired": {
        "filter": "paired",
        "expected_base_ids": cases,
        "expected_head_ids": cases,
        "base_cases": [case("group/a"), case("group/reverse")],
        "cases": [case("group/a"), case("group/reverse")],
    }});
    let actual = execute(&ctx, &request, false, Some(&declaration.to_string())).unwrap_err();
    assert!(
        actual.to_string().contains("differ from inventory order"),
        "{actual:#}"
    );
    let events = fs::read_to_string(temp.path().join("events")).unwrap();
    let modes: Vec<_> = events
        .lines()
        .map(|line| line.split_once(':').unwrap().0)
        .collect();
    assert_eq!(modes, ["--list", "--list", "--test"]);
}

#[test]
fn bench_preflight_rejects_invalid_requests_before_children() {
    let (temp, ctx, base) = fixture("group/a", "group/a\nforms/b");
    let (request, declaration) = preflight_request(&ctx, &base, "group/a");
    let raw = declaration.to_string();
    let mut short = request.clone();
    short.base = "abc".into();
    let mut no_base = request.clone();
    no_base.base.clear();
    let mut no_target = request.clone();
    no_target.target.clear();
    let mut filtered = request.clone();
    filtered.filter = "another".into();
    for (input, raw, measure, error) in [
        (&request, raw.as_str(), true, "timing enabled"),
        (&short, &raw, false, "full lowercase"),
        (&no_base, &raw, false, "full lowercase"),
        (&no_target, &raw, false, "bench target must"),
        (&filtered, &raw, false, "filters belong"),
        (&request, "{", false, "parse preflight declaration"),
    ] {
        let actual = execute(&ctx, input, measure, Some(raw)).unwrap_err();
        assert!(actual.to_string().contains(error), "{actual}");
    }

    for (pointer, value, error) in [
        ("/head", json!("different"), "head does not match"),
        ("/collections", json!({}), "no collections"),
        (
            "/collections/z-paired/expected_base_ids",
            json!([]),
            "empty or duplicate",
        ),
        (
            "/collections/z-paired/expected_head_ids",
            json!(["a", "a"]),
            "empty or duplicate",
        ),
        (
            "/collections/z-paired/filter",
            json!("--test"),
            "valid filter",
        ),
        (
            "/collections/a-forms/cases",
            json!([]),
            "no case declarations",
        ),
        (
            "/collections/a-forms/cases",
            json!([case("group/a"), case("group/a")]),
            "duplicate case declarations",
        ),
        (
            "/collections/a-forms/cases/0/parameters",
            json!({}),
            "non-empty named parameters",
        ),
        (
            "/collections/a-forms/cases/0/boundary/drop",
            json!(""),
            "non-empty drop boundary",
        ),
        (
            "/collections/z-paired/base_cases/0/parameters/input",
            json!("different"),
            "different base/head parameters or boundaries",
        ),
    ] {
        let mut invalid = declaration.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        let actual = execute(&ctx, &request, false, Some(&invalid.to_string())).unwrap_err();
        assert!(format!("{actual:#}").contains(error), "{actual:#}");
    }
    for name in [
        "",
        ".",
        "..",
        "/absolute",
        "../escape",
        "a/b",
        "a\\b",
        "x:\n",
        "elf",
        "Mach-O",
        "PROVENANCE.TXT",
        "provenance.txt",
    ] {
        let mut invalid = declaration.clone();
        invalid["collections"] = json!({(name): declaration["collections"]["z-paired"]});
        let actual = execute(&ctx, &request, false, Some(&invalid.to_string())).unwrap_err();
        assert!(
            actual.to_string().contains("safe path component"),
            "{actual}"
        );
    }
    assert!(!ctx.root.join("bench-results.txt").exists());
    assert!(!temp.path().join("events").exists());
}

#[test]
fn bench_preflight_collection_directories_are_distinct_on_the_host() {
    if !in_fixture_child("bench_preflight_collection_directories_are_distinct_on_the_host") {
        return;
    }
    let (temp, ctx, base) = fixture("group/a", "group/a");
    let (request, mut declaration) = preflight_request(&ctx, &base, "group/a");
    let paired = declaration["collections"]["z-paired"].clone();
    declaration["collections"] = json!({"Paired": paired, "paired": paired});
    fs::create_dir(temp.path().join("CaseProbe")).unwrap();
    let aliases = temp.path().join("caseprobe").exists();
    let outcome = execute(&ctx, &request, false, Some(&declaration.to_string()));
    if aliases {
        let error = outcome.unwrap_err();
        assert!(error.to_string().contains("create preflight collection"));
        assert!(!temp.path().join("events").exists());
        let log = fs::read_to_string(ctx.root.join("bench-results.txt")).unwrap();
        assert!(!log.contains("\"--no-run\""));
    } else {
        outcome.unwrap();
        let events = fs::read_to_string(temp.path().join("events")).unwrap();
        assert_eq!(events.lines().count(), 8);
    }
}

fn inventory_fixture<T>(cases: &[(&str, &str, T)]) -> (TempDir, Ctx, String) {
    let base = cases
        .iter()
        .map(|case| case.0)
        .collect::<Vec<_>>()
        .join("\n---\n");
    let head = cases
        .iter()
        .map(|case| case.1)
        .collect::<Vec<_>>()
        .join("\n---\n");
    fixture(&base, &head)
}

struct PreflightPair {
    events: PathBuf,
    sources: Sources,
    binaries: [Binary; 2],
}

impl PreflightPair {
    fn build(temp: &TempDir, ctx: &Ctx, base: &str) -> Self {
        let mut build_request = request(base);
        build_request.head = command(&ctx.root, "git", &["rev-parse", "HEAD"]);
        let build_log_path = ctx.root.join("bench-results.txt");
        let mut build_log = Log::create(&build_log_path).unwrap();
        let sources = Sources::prepare(ctx, &build_request, true, &mut build_log).unwrap();
        let targets = select_targets(ctx, &sources, &build_request.target).unwrap();
        let shared_binary_dir = temp.path().join("shared-preflight-binaries");
        fs::create_dir(&shared_binary_dir).unwrap();
        let binaries = build_targets(
            ctx,
            &sources,
            &targets,
            Some(&shared_binary_dir),
            &mut build_log,
        )
        .unwrap();
        let Ok([(Some(base_binary), head_binary)]) = <[_; 1]>::try_from(binaries) else {
            panic!("expected one paired preflight target");
        };
        let build_output = fs::read_to_string(&build_log_path).unwrap();
        let builds: Vec<_> = build_output
            .lines()
            .filter(|line| line.contains("\"--no-run\""))
            .collect();
        assert_eq!(builds.len(), 2);
        assert_ne!(builds[0], builds[1]);
        for build_line in builds {
            assert!(build_line.contains("CARGO_PROFILE_BENCH_STRIP=\"none\""));
            assert!(build_line.contains("\"-v\""));
        }

        Self {
            events: temp.path().join("events"),
            sources,
            binaries: [base_binary, head_binary],
        }
    }

    fn reject(
        &self,
        ctx: &Ctx,
        index: usize,
        request: &Request,
        declaration: &Value,
        error: &str,
    ) -> String {
        if self.events.exists() {
            fs::remove_file(&self.events).unwrap();
        }
        let raw = declaration.to_string();
        let digest = sha256(raw.as_bytes());
        let preflight = Preflight::parse(request, &raw, false).unwrap();
        let results = preflight.prepare_results(ctx).unwrap();
        let case_log_path = ctx.root.join(format!("bench-results-{index}.txt"));
        let mut case_log = Log::create(&case_log_path).unwrap();
        let actual = preflight
            .collect(
                ctx,
                &self.sources,
                self.binaries.each_ref(),
                &digest,
                &results,
                &mut case_log,
            )
            .unwrap_err();
        assert!(format!("{actual:#}").contains(error), "{actual:#}");
        let log = fs::read_to_string(&case_log_path).unwrap();
        assert!(!log.contains("Untimed benchmark preflight evidence:"));
        assert!(!results.join("provenance.txt").exists());
        fs::read_to_string(&self.events).unwrap()
    }
}

#[test]
fn bench_preflight_rejects_bad_inventory_before_callbacks() {
    if !in_fixture_child("bench_preflight_rejects_bad_inventory_before_callbacks") {
        return;
    }
    let cases = [
        (
            "group/a",
            "group/a\nforms/b\nforms/extra",
            "Criterion IDs do not match",
        ),
        ("group/a", "group/a", "Criterion IDs do not match"),
        (
            "group/a",
            "group/a\ngroup/a\nforms/b",
            "duplicate Criterion ID",
        ),
        ("group/b", "group/a\nforms/b", "Criterion IDs do not match"),
    ];
    let (temp, ctx, base) = inventory_fixture(&cases);
    let pair = PreflightPair::build(&temp, &ctx, &base);
    for (index, &(_, _, error)) in cases.iter().enumerate() {
        let (request, declaration) = preflight_request_with_filters(
            &ctx,
            &base,
            "group/a",
            &format!("inventory/{index}/paired"),
            &format!("inventory/{index}/head-only"),
        );
        let events = pair.reject(&ctx, index, &request, &declaration, error);
        assert!(!events.is_empty());
        assert!(
            events.lines().all(|line| line.starts_with("--list:")),
            "{events}"
        );
    }
}

fn event_executable(line: &str) -> &str {
    line.splitn(3, ':').nth(2).unwrap()
}

#[test]
fn bench_preflight_requires_successful_callbacks_without_criterion_files() {
    if !in_fixture_child("bench_preflight_requires_successful_callbacks_without_criterion_files") {
        return;
    }
    let cases = [
        ("group/exit", "benchmark command"),
        ("group/no-success", "did not report Success"),
        ("group/duplicate", "duplicate Criterion callback"),
        ("group/artifact", "unexpected Criterion output"),
    ];
    let base_ids = cases
        .iter()
        .map(|(id, _)| *id)
        .collect::<Vec<_>>()
        .join("\n");
    let head_ids = format!("{base_ids}\nforms/b");
    let (temp, ctx, base) = fixture(&base_ids, &head_ids);
    let pair = PreflightPair::build(&temp, &ctx, &base);
    for (index, &(id, error)) in cases.iter().enumerate() {
        let paired_filter = format!("paired/{id}");
        let head_only_filter = format!("head-only/{id}");
        let (case_request, declaration) =
            preflight_request_with_filters(&ctx, &base, id, &paired_filter, &head_only_filter);
        let events = pair.reject(&ctx, index, &case_request, &declaration, error);
        let lists: Vec<_> = events
            .lines()
            .filter(|line| line.starts_with("--list:"))
            .collect();
        let tests: Vec<_> = events
            .lines()
            .filter(|line| line.starts_with("--test:"))
            .collect();
        assert_eq!(lists.len(), 3, "{events}");
        assert_eq!(tests.len(), 1, "{events}");
        assert!(lists[0].starts_with(&format!("--list:{paired_filter}:")));
        assert!(lists[1].starts_with(&format!("--list:{paired_filter}:")));
        assert!(lists[2].starts_with(&format!("--list:{head_only_filter}:")));
        assert!(tests[0].starts_with(&format!("--test:{paired_filter}:")));
        assert_ne!(event_executable(lists[0]), event_executable(lists[1]));
        assert_eq!(event_executable(lists[0]), event_executable(tests[0]));
        assert_eq!(event_executable(lists[1]), event_executable(lists[2]));
    }
}

#[test]
fn bench_preflight_callback_parser_accepts_diagnostics_between_records() {
    let recorded = concat!(
        "crossover_geometry rate=48000 channels=2 bands=3 frequencies=[249.70744, 4325.059] backend=portable target=x86_64\n",
        "Testing crossover_df1_svf/df1_3band/128\n",
        "Success\n",
        "crossover_delta bands=3 block=512 candidate=svf case=retirement_bits moving=true finite_pairs=8 max_abs_finite=1.0141204801825835e31 bit_differences=5 nonfinite_df1=16398 nonfinite_candidate=16398 subnormal_df1=0 subnormal_candidate=0 last_nonzero_df1=Some(8202) last_nonzero_candidate=Some(8202)\n",
        "Testing crossover_df1_svf/df1_3band/512\n",
        "Success\n",
    );
    assert_eq!(
        callback_ids(recorded.as_bytes()).unwrap(),
        [
            "crossover_df1_svf/df1_3band/128",
            "crossover_df1_svf/df1_3band/512",
        ],
    );
}

#[test]
fn bench_preflight_callback_parser_rejects_malformed_records() {
    for (malformed, expected) in [
        ("diagnostic only\n", "no Criterion callbacks were reported"),
        ("Success\n", "unexpected Criterion callback record"),
        ("Testing\n", "unexpected Criterion callback record"),
        (
            "Testing\tcase\nSuccess\n",
            "unexpected Criterion callback record",
        ),
        ("Testing \nSuccess\n", "Criterion callback needs an ID"),
        (
            "Testing case\ndiagnostic\nSuccess\n",
            "did not report Success",
        ),
        (
            "Testing case\nSuccess\nSuccess extra\n",
            "unexpected Criterion callback record",
        ),
        (
            "Testing case\nSuccess\nTesting case\nSuccess\n",
            "duplicate Criterion callback",
        ),
    ] {
        let actual = callback_ids(malformed.as_bytes()).unwrap_err();
        assert!(
            actual.to_string().contains(expected),
            "{malformed:?}: {actual:#}"
        );
    }
}

#[test]
fn bench_staged_sources_keep_own_config_and_target_owned_outputs() {
    let (temp, ctx, _) = fixture("group/a", "forms/b\ngroup/a");
    fs::create_dir(ctx.root.join(".cargo")).unwrap();
    fs::write(
        ctx.root.join(".cargo/config.toml"),
        "[env]\nKITHARA_TEST_BENCH_SOURCE_CONFIG = { value = 'tracked', force = true }\n",
    )
    .unwrap();
    let bench = ctx.root.join("benches/kernel.rs");
    fs::write(&bench, format!(
        "const _: &str = env!(\"KITHARA_TEST_BENCH_SOURCE_CONFIG\");\nconst _: () = assert!(option_env!(\"KITHARA_TEST_BENCH_HOST_CONFIG\").is_none());\n{}",
        fs::read_to_string(&bench).unwrap(),
    )).unwrap();
    command(
        &ctx.root,
        "git",
        &["add", ".cargo/config.toml", "benches/kernel.rs"],
    );
    command(
        &ctx.root,
        "git",
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "source config",
        ],
    );
    let host = temp.path().join("host");
    fs::create_dir_all(host.join(".cargo")).unwrap();
    fs::create_dir(host.join("outputs")).unwrap();
    fs::write(
        host.join(".cargo/config.toml"),
        "[env]\nKITHARA_TEST_BENCH_HOST_CONFIG = { value = 'inherited', force = true }\n",
    )
    .unwrap();
    run_fixture_child(
        Command::new(std::env::current_exe().unwrap())
            .args(kithara_devtools_context::common::child_test_args(
                module_path!(),
                "staged_config_child",
            ))
            .env(
                "KITHARA_TEST_BENCH_ROOT",
                temp.path().canonicalize().unwrap(),
            )
            .env(
                "CARGO_TARGET_DIR",
                host.join("outputs").canonicalize().unwrap(),
            )
            .env_remove("KITHARA_TEST_BENCH_SOURCE_CONFIG")
            .env_remove("KITHARA_TEST_BENCH_HOST_CONFIG"),
    );
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::command::tests::bench_staged_sources_keep_own_config_and_target_owned_outputs)'"]
fn staged_config_child() {
    let root = PathBuf::from(std::env::var_os("KITHARA_TEST_BENCH_ROOT").unwrap());
    let ctx = Ctx::load_from_manifest(&root.join("repository/Cargo.toml")).unwrap();
    let commit = command(&ctx.root, "git", &["rev-parse", "HEAD"]);
    let (request, declaration) = preflight_request(&ctx, &commit, "group/a");
    let target = ctx.metadata().unwrap().target_directory.as_std_path();
    let host = root.join("host");
    let host_config = fs::read(host.join(".cargo/config.toml")).unwrap();
    let source_config = fs::read(ctx.root.join(".cargo/config.toml")).unwrap();
    let locked = fs::read(ctx.root.join("Cargo.lock")).unwrap();
    execute(&ctx, &request, false, Some(&declaration.to_string())).unwrap();
    let results = fs::read_dir(ctx.root.join("bench-results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join(PREFLIGHT_BINARY_DIR);
    let mut binaries = BTreeSet::new();
    for arm in ["base", "head"] {
        let raw = fs::read_to_string(results.join(format!("{arm}.cargo.json"))).unwrap();
        let artifact = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|entry| entry["executable"].is_string())
            .unwrap();
        let binary = PathBuf::from(artifact["executable"].as_str().unwrap());
        let manifest = PathBuf::from(artifact["manifest_path"].as_str().unwrap());
        let source = manifest.parent().unwrap();
        assert!(
            !source.starts_with(&host),
            "source inherited host config ancestry: {source:?}"
        );
        assert!(
            binary.starts_with(target),
            "build escaped configured target: {binary:?}"
        );
        assert!(!source.exists(), "source owner did not release {source:?}");
        assert!(!binary.exists(), "build owner did not release {binary:?}");
        assert!(
            !source.parent().unwrap().exists(),
            "source scratch was not released"
        );
        let build_root = target.join(
            binary
                .strip_prefix(target)
                .unwrap()
                .components()
                .next()
                .unwrap()
                .as_os_str(),
        );
        assert!(!build_root.exists(), "build scratch was not released");
        eprintln!("{arm}: source {source:?}; build {binary:?}; both released");
        binaries.insert(binary);
    }
    assert_eq!(binaries.len(), 2);
    assert!(target.is_dir());
    assert_eq!(
        fs::read(host.join(".cargo/config.toml")).unwrap(),
        host_config
    );
    assert_eq!(
        fs::read(ctx.root.join(".cargo/config.toml")).unwrap(),
        source_config
    );
    assert_eq!(fs::read(ctx.root.join("Cargo.lock")).unwrap(), locked);
}

pub(in super::super) fn qualification_fixture(ids: &str) -> (TempDir, Ctx) {
    const QUALIFICATION_KERNEL_SOURCE: &str = r#"
use std::{env, fs, io::Write};
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    assert!(
        args.iter().any(|arg| arg == "--criterion" || arg == "--allocations"),
        "fixture requires an explicit Metabench engine selector"
    );
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .expect("runner must pass CARGO_TARGET_DIR for unit-dir executables");
    assert!(
        fs::canonicalize(env::current_exe().unwrap())
            .unwrap()
            .starts_with(fs::canonicalize(target_dir).unwrap()),
        "CARGO_TARGET_DIR must own the benchmark executable"
    );
    let mut filter = String::new();
    let mut first = true;
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--criterion-arg" && index + 1 < args.len() {
            if first {
                filter = args[index + 1].clone();
                first = false;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    let list = args.iter().any(|arg| arg == "--list");
    let test = args.iter().any(|arg| arg == "--test");
    let mode = if list { "list" } else if test { "test" } else { "allocation" };
    let mut events = fs::OpenOptions::new().create(true).append(true)
        .open(include_str!("../events-path").trim()).unwrap();
    writeln!(events, "{mode}:QUAL_POLICY").unwrap();
    if test {
        for id in include_str!("../ids").lines() { println!("Testing {id}\nSuccess"); }
        return;
    }
    if list {
        for id in include_str!("../ids").lines() { println!("{id}: benchmark"); }
        return;
    }
    if args.iter().any(|arg| arg == "--allocations") {
        let output = args.windows(2)
            .find(|pair| pair[0] == "--export-json")
            .map(|pair| pair[1].clone())
            .unwrap();
        let ids: Vec<_> = include_str!("../ids").lines().collect();
        let entries: Vec<_> = ids.iter()
            .map(|id| format!(
                "{{\"identity\":{id:?},\"results\":{{\"alloc_tracker\":{{\"metrics\":{{\"Allocations\":{{\"value\":2}},\"Allocated bytes\":{{\"value\":128}}}},\"raw_artifacts\":[]}}}}}}"
            ))
            .collect();
        fs::write(output, format!("{{\"entries\":[{}]}}", entries.join(","))).unwrap();
        if let Some(path) = env::var_os("KITHARA_BENCH_OBSERVATIONS") {
            let contract = include_str!("../case.json").trim();
            let observations: Vec<_> = ids.iter()
                .map(|id| format!(
                    "{{\"identity\":{id:?},\"observation\":{{\"case\":{contract},\"host\":{{\"power_source\":\"ac\",\"thermal_state\":\"nominal\",\"competing_cpu_percent\":1.0}},\"timing\":{{\"policy\":\"QUAL_POLICY\",\"inner_backend\":\"QUAL_BACKEND\"}},\"phases\":{{\"ready\":10}},\"cpu\":{{\"user_seconds\":0.5,\"system_seconds\":0.25}},\"frames\":{{\"rendered\":512}},\"os_memory\":{{\"rss_bytes\":1024,\"physical_footprint_bytes\":2048}}}}}}"
                ))
                .collect();
            fs::write(path, format!("{}\n", observations.join("\n"))).unwrap();
        }
        if "QUAL_POLICY" == "mimalloc" && QUAL_FAIL_CANDIDATE {
            std::process::exit(7);
        }
        return;
    }
    println!("{args:?}");
}
"#;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repository");
    fs::create_dir_all(root.join("benches")).unwrap();
    fs::create_dir(root.join(".config")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"
[workspace]
[workspace.package]
repository = {repository:?}
[package]
name = "fixture-bench"
version = "0.1.0"
edition = "2024"
[features]
spectrum = []
portable = []
[[bench]]
name = "kernel"
harness = false
required-features = ["spectrum", "portable"]
[[bench]]
name = "alt"
harness = false
required-features = ["spectrum", "portable"]
"#,
            repository = root.to_str().unwrap()
        ),
    )
    .unwrap();
    let system_source = QUALIFICATION_KERNEL_SOURCE
        .replace("QUAL_POLICY", "system")
        .replace("QUAL_BACKEND", "system")
        .replace("QUAL_FAIL_CANDIDATE", "false");
    let candidate_source = QUALIFICATION_KERNEL_SOURCE
        .replace("QUAL_POLICY", "mimalloc")
        .replace("QUAL_BACKEND", "mimalloc")
        .replace("QUAL_FAIL_CANDIDATE", "false");
    fs::write(root.join("benches/kernel.rs"), system_source).unwrap();
    fs::write(root.join("benches/alt.rs"), candidate_source).unwrap();
    let config = "[tools.critcmp]\nprogram = 'missing-benchmark-comparison-tool'\n";
    fs::write(root.join(".config/xtask.toml"), config).unwrap();
    fs::write(root.join("ids"), ids).unwrap();
    fs::write(root.join("case.json"), case("g/a").to_string()).unwrap();
    fs::write(
        root.join("events-path"),
        temp.path().join("events").to_str().unwrap(),
    )
    .unwrap();
    command(&root, "cargo", &["generate-lockfile", "--offline"]);
    command(&root, "git", &["init", "--quiet"]);
    command(&root, "git", &["config", "user.name", "bench fixture"]);
    command(
        &root,
        "git",
        &["config", "user.email", "bench@example.invalid"],
    );
    command(&root, "git", &["add", "."]);
    command(
        &root,
        "git",
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "head",
        ],
    );
    let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).unwrap();
    (temp, ctx)
}

#[test]
fn bench_qualify_command_routes_without_arguments() {
    let cli = Cli::try_parse_from(["bench", "qualify"]).unwrap();
    assert!(
        matches!(cli.args.command, BenchCommand::Qualify),
        "bench qualify must route to the Qualify command"
    );
}

#[test]
fn bench_qualify_requires_a_frozen_declaration() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(kithara_devtools_context::common::child_test_args(
            module_path!(),
            "qualify_requires_declaration_child",
        ))
        .env_remove("BENCH_QUALIFICATION")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::command::tests::bench_qualify_requires_a_frozen_declaration)'"]
fn qualify_requires_declaration_child() {
    let (_temp, ctx, _) = fixture("group/a", "group/a");
    let error = run(
        &BenchArgs {
            command: BenchCommand::Qualify,
        },
        &ctx,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("BENCH_QUALIFICATION"),
        "{error:#}"
    );
    assert!(!ctx.root.join("bench-results.txt").exists());
}

pub(in super::super) fn qualification_declaration() -> Value {
    json!({
        "format_version": 1,
        "system": {
            "target": "fixture-bench:kernel:spectrum,portable",
            "policy": "system",
            "cases": [case("g/a")]
        },
        "candidate": {
            "target": "fixture-bench:alt:portable,spectrum",
            "policy": "mimalloc",
            "cases": [case("g/a")]
        },
        "filter": "g",
        "pairs": 2,
        "warmup_pairs": 0,
        "pair_order": [["system", "candidate"], ["candidate", "system"]],
        "confidence": 0.95,
        "metrics": {
            "allocated_bytes": {
                "primary": true,
                "useful_gain": 0.05,
                "non_regression": 0.05
            }
        },
        "host_policy": {
            "power_source": "ac",
            "thermal_state": "nominal",
            "max_competing_cpu_percent": 10.0
        }
    })
}

#[test]
fn bench_qualify_retains_paired_evidence_and_publishes_a_decision() {
    run_qualification_child("qualify_retains_evidence_child");
}

#[test]
fn bench_qualify_retains_failed_attempts_without_retries() {
    run_qualification_child("qualify_retains_failure_child");
}

fn run_qualification_child(child: &str) {
    run_fixture_child(
        Command::new(std::env::current_exe().unwrap())
            .args(kithara_devtools_context::common::child_test_args(
                module_path!(),
                child,
            ))
            .env(
                "BENCH_QUALIFICATION",
                qualification_declaration().to_string(),
            ),
    );
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::command::tests::bench_qualify_retains_paired_evidence_and_publishes_a_decision)'"]
fn qualify_retains_evidence_child() {
    let (_temp, ctx) = qualification_fixture("g/a");
    run(
        &BenchArgs {
            command: BenchCommand::Qualify,
        },
        &ctx,
    )
    .unwrap();

    let results_dir = fs::read_dir(ctx.root.join("bench-results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();

    let receipt: Value =
        serde_json::from_slice(&fs::read(results_dir.join("receipt.json")).unwrap()).unwrap();
    assert_eq!(receipt["format_version"], 1);

    let saved: Value =
        serde_json::from_slice(&fs::read(results_dir.join("declaration.json")).unwrap()).unwrap();
    assert_eq!(
        saved["system"]["target"],
        "fixture-bench:kernel:spectrum,portable"
    );
    assert_eq!(
        saved["candidate"]["target"],
        "fixture-bench:alt:portable,spectrum"
    );

    let decision: Value =
        serde_json::from_slice(&fs::read(results_dir.join("decision.json")).unwrap()).unwrap();
    assert_eq!(
        decision["system_target"],
        "fixture-bench:kernel:spectrum,portable"
    );
    assert_eq!(
        decision["candidate_target"],
        "fixture-bench:alt:portable,spectrum"
    );
    assert_eq!(decision["system_policy"], "system");
    assert_eq!(decision["candidate_policy"], "mimalloc");
    assert_eq!(decision["pairs"], 2);
    assert_eq!(decision["warmup_pairs"], 0);
    assert_eq!(decision["retained_pairs"], 2);
    assert_eq!(decision["confidence"], 0.95);
    assert_eq!(decision["host_policy"]["power_source"], "ac");

    assert!(results_dir.join("binaries/system").exists());
    assert!(results_dir.join("binaries/candidate").exists());

    for pair in 1..=2 {
        let pair_dir = results_dir.join(format!("pair-{pair:03}"));
        for arm in ["system", "candidate"] {
            let arm_dir = pair_dir.join(arm);
            let meta: Value =
                serde_json::from_slice(&fs::read(arm_dir.join("meta.json")).unwrap()).unwrap();
            assert_eq!(meta["pair"], pair);
            assert_eq!(meta["arm"], arm);
            assert_eq!(meta["exit_code"], 0);
            assert!(arm_dir.join("allocation.json").exists());
            assert!(arm_dir.join("observations.jsonl").exists());
        }
    }

    assert_eq!(decision["cases"][0]["verdict"], "inconclusive");
    let events_path = fs::read_to_string(ctx.root.join("events-path")).unwrap();
    let events = fs::read_to_string(events_path).unwrap();
    assert_eq!(
        events.lines().collect::<Vec<_>>(),
        [
            "list:system",
            "test:system",
            "list:mimalloc",
            "test:mimalloc",
            "allocation:system",
            "allocation:mimalloc",
            "allocation:mimalloc",
            "allocation:system",
        ]
    );
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::command::tests::bench_qualify_retains_failed_attempts_without_retries)'"]
fn qualify_retains_failure_child() {
    let (_temp, ctx) = qualification_fixture("g/a");
    let source = ctx.root.join("benches/alt.rs");
    let text = fs::read_to_string(&source).unwrap();
    fs::write(
        &source,
        text.replace("\"mimalloc\" == \"mimalloc\" && false", "true"),
    )
    .unwrap();
    command(&ctx.root, "git", &["add", "benches/alt.rs"]);
    command(
        &ctx.root,
        "git",
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "failure fixture",
        ],
    );
    let error = run(
        &BenchArgs {
            command: BenchCommand::Qualify,
        },
        &ctx,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("did not exit successfully"),
        "{error:#}"
    );
    let results = fs::read_dir(ctx.root.join("bench-results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(results.join("receipt.json").is_file());
    assert!(!results.join("decision.json").exists());
    for pair in 1..=2 {
        for (arm, exit) in [("system", 0), ("candidate", 7)] {
            let directory = results.join(format!("pair-{pair:03}/{arm}"));
            let meta: Value =
                serde_json::from_slice(&fs::read(directory.join("meta.json")).unwrap()).unwrap();
            assert_eq!(meta["exit_code"], exit);
            assert!(directory.join("stdout.txt").is_file());
            assert!(directory.join("stderr.txt").is_file());
        }
    }
    let events_path = fs::read_to_string(ctx.root.join("events-path")).unwrap();
    let events = fs::read_to_string(events_path).unwrap();
    assert_eq!(
        events
            .lines()
            .filter(|line| line.starts_with("allocation:"))
            .collect::<Vec<_>>(),
        [
            "allocation:system",
            "allocation:mimalloc",
            "allocation:mimalloc",
            "allocation:system",
        ]
    );
}
