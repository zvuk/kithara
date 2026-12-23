use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};

use super::prebuilt::{self, Phase};
use crate::ci::process::Process;

const APPLE_TEST: &str = "apple-test";
const APPLE_TEST_FLASH_OFF: &str = "apple-test-flash-off";
const NEXTEST: &str = "cargo-nextest";
const DOC_LANE: &str = "apple-doc";

/// One declared Apple step after producer or consumer routing.
#[derive(Debug)]
pub(super) enum Step {
    Skip,
    Command(Command),
}

/// Whether this declared lane splits compile from the measured run.
pub(super) fn splits(lane: &str) -> bool {
    matches!(lane, APPLE_TEST | APPLE_TEST_FLASH_OFF)
}

/// Route one Apple step for produce or consume.
///
/// Call only when [`splits`] is true and `phase` is not [`Phase::Whole`].
/// `args` is the declared argv after draft and narrow insertion.
///
/// # Errors
///
/// The phase is whole, the lane is not a split native suite, the argv is not
/// a `test run` step, consume has no pinned nextest, or a real consume cannot
/// find the producer archive.
pub(super) fn step(
    process: &Process,
    lane: &str,
    phase: Phase,
    args: &[String],
    nextest_bin: Option<&Path>,
) -> Result<Step> {
    let archive = archive_path(lane)?;
    match phase {
        Phase::Whole => bail!("native prebuilt routing needs produce or consume"),
        Phase::Produce => produce(process, args, &archive),
        Phase::Consume => consume(process, args, nextest_bin, &archive),
    }
}

/// Copy the pinned nextest binary, then publish the producer handoff.
///
/// Recording skips filesystem work. A real producer fails when the pinned
/// binary or the suite archive is missing.
///
/// # Errors
///
/// The lane is not a split native suite, nextest or the archive is missing,
/// the copy fails, or [`prebuilt::publish`] rejects the handoff.
pub(super) fn finalize_producer(
    process: &Process,
    lane: &str,
    nextest_bin: Option<&Path>,
) -> Result<()> {
    if process.is_recording() {
        return Ok(());
    }
    if !splits(lane) {
        bail!("native prebuilt finalize is only for a split native suite");
    }
    copy_nextest(process, lane, nextest_bin)?;
    let archive = process.root().join(archive_path(lane)?);
    if !archive.is_file() {
        bail!(
            "producer archive {} is missing; the suite must archive first",
            archive.display()
        );
    }
    prebuilt::publish(process, lane)
}

fn produce(process: &Process, args: &[String], archive: &str) -> Result<Step> {
    suite_request(args)?;
    let mut command = process.command("just");
    if is_doc(args) {
        command.args(args);
        return Ok(Step::Command(command));
    }
    command.args(archive_args(args, archive));
    Ok(Step::Command(command))
}

fn consume(
    process: &Process,
    args: &[String],
    nextest_bin: Option<&Path>,
    archive: &str,
) -> Result<Step> {
    suite_request(args)?;
    if is_doc(args) {
        return Ok(Step::Skip);
    }
    let Some(bin) = nextest_bin else {
        bail!("the prepared Apple suite has no pinned nextest executable");
    };
    if !process.is_recording() {
        let archive_file = process.root().join(archive);
        if !archive_file.is_file() {
            bail!(
                "replay archive {} is missing; the producer must write it first",
                archive_file.display()
            );
        }
        if !nextest_executable(bin).is_file() {
            bail!("the prepared Apple suite has no pinned nextest executable");
        }
    }
    let xtask = env::current_exe().context("locating the running xtask executable")?;
    let mut command = process.command(xtask);
    command.args(replay_args(args, archive)?);
    Ok(Step::Command(command))
}

fn copy_nextest(process: &Process, lane: &str, nextest_bin: Option<&Path>) -> Result<()> {
    let bin = nextest_bin.context("the Apple producer has no pinned nextest executable")?;
    let source = nextest_executable(bin);
    if !source.is_file() {
        bail!(
            "pinned nextest {} is missing; the producer must prepare it first",
            source.display()
        );
    }
    let dest_dir = process.root().join(".ci-artifacts").join(lane).join("bin");
    fs::create_dir_all(&dest_dir).with_context(|| format!("create {}", dest_dir.display()))?;
    let dest = dest_dir.join(nextest_name());
    fs::copy(&source, &dest).with_context(|| {
        format!(
            "copy nextest from {} to {}",
            source.display(),
            dest.display()
        )
    })?;
    Ok(())
}

fn archive_path(lane: &str) -> Result<String> {
    if !splits(lane) {
        bail!("native prebuilt archive is only for a split native suite");
    }
    Ok(format!(".ci-artifacts/{lane}/suite.tar.zst"))
}

fn archive_args(args: &[String], archive: &str) -> Vec<String> {
    let mut kept: Vec<String> = args
        .iter()
        .filter(|arg| *arg != "--draft" && *arg != "--rest-of-draft")
        .cloned()
        .collect();
    if !kept
        .iter()
        .any(|arg| arg == "--archive-output" || arg.starts_with("--archive-output="))
    {
        kept.push(format!("--archive-output={archive}"));
    }
    kept
}

fn replay_args(args: &[String], archive: &str) -> Result<Vec<String>> {
    let request = suite_request(args)?;
    let mut replay = Vec::with_capacity(request.len() + 2);
    replay.push("test".to_owned());
    replay.extend(request.iter().cloned());
    if !replay
        .iter()
        .any(|arg| arg == "--replay-archive" || arg.starts_with("--replay-archive="))
    {
        replay.push(format!("--replay-archive={archive}"));
    }
    Ok(replay)
}

fn suite_request(args: &[String]) -> Result<&[String]> {
    match args {
        [test, run, request @ ..] if test == "test" && run == "run" => Ok(request),
        _ => bail!("the Apple suite must run the `test run` command"),
    }
}

fn is_doc(args: &[String]) -> bool {
    lane_name(args).is_some_and(|lane| lane == DOC_LANE)
}

fn lane_name(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if let Some(name) = arg.strip_prefix("--lane=") {
            return Some(name);
        }
        if arg == "--lane" {
            return args.next().map(String::as_str);
        }
    }
    None
}

fn nextest_name() -> String {
    format!("{NEXTEST}{}", env::consts::EXE_SUFFIX)
}

fn nextest_executable(bin: &Path) -> PathBuf {
    bin.join(nextest_name())
}
