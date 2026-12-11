use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use kithara_devtools::Ctx;
use tracing::info;

use super::{
    acceptance,
    manifest::{self, CollectionStatus, CustodyManifest},
};
use crate::fuzz::{
    consts,
    invoke::{self, Scope},
    policy::Inventory,
    record::{self, InvocationRecord},
};

#[derive(Debug, Args)]
pub(crate) struct CustodyArgs {
    #[command(subcommand)]
    command: CustodyCommand,
}

#[derive(Debug, Subcommand)]
enum CustodyCommand {
    /// Check a retrieved envelope's manifest, bytes and recorded invocation
    /// without running anything.
    Verify(VerifyArgs),
    /// Check a retrieved envelope, then replay one finding it retains through
    /// the canonical target and policy resolver.
    Replay(ReplayArgs),
    /// Prove custody end to end on the deliberate failing fixture.
    Acceptance,
}

#[derive(Debug, Args)]
struct VerifyArgs {
    /// Sealed custody manifest inside the retrieved envelope.
    #[arg(long, value_name = "FILE")]
    manifest: PathBuf,
    /// Retention the declared artifact policy gives the snapshot, in days.
    #[arg(long, value_name = "DAYS")]
    retention_days: u64,
}

#[derive(Debug, Args)]
struct ReplayArgs {
    #[command(flatten)]
    verify: VerifyArgs,
    /// Envelope member to replay. A derived input is admitted as the
    /// reproducer only when it ends the way the recorded finding did.
    #[arg(long, value_name = "MEMBER")]
    finding: String,
}

struct Verified {
    envelope: PathBuf,
    manifest: CustodyManifest,
    inventory: Inventory,
}

pub(crate) fn run(args: &CustodyArgs, ctx: &Ctx) -> Result<()> {
    match &args.command {
        CustodyCommand::Verify(args) => verify(&ctx.root, args).map(|_| ()),
        CustodyCommand::Replay(args) => replay(&ctx.root, args),
        CustodyCommand::Acceptance => acceptance::run(&ctx.root),
    }
}

/// Proves a retrieved envelope before anything consumes it: every retained
/// byte, the relayed records, the recorded invocation's admission, the
/// declared retention and the collection's own status.
fn verify(root: &Path, args: &VerifyArgs) -> Result<Verified> {
    let path = invoke::resolve_path(&args.manifest)?;
    let sealed = manifest::read(&path)?;
    let envelope = envelope_root(&path, &sealed.manifest)?;
    manifest::verify(&envelope, &sealed.manifest)?;
    manifest::check_retention(&sealed.manifest, args.retention_days)?;
    let inventory = Inventory::load(root)?;
    record::admit_replay(&inventory, &sealed.manifest.invocation.record)?;
    ensure!(
        sealed.manifest.collection.status == CollectionStatus::Collected,
        "the envelope records a failed collection: {}",
        sealed.manifest.collection.notes.join("; ")
    );
    info!(
        target = %sealed.manifest.target,
        envelope = %envelope.display(),
        members = sealed.manifest.members.len(),
        invocation_checksum = %sealed.manifest.invocation.checksum,
        "custody envelope verified"
    );
    Ok(Verified {
        envelope,
        manifest: sealed.manifest,
        inventory,
    })
}

fn envelope_root(path: &Path, manifest: &CustodyManifest) -> Result<PathBuf> {
    let receipts = path
        .parent()
        .with_context(|| format!("{} has no directory", path.display()))?;
    ensure!(
        receipts.file_name() == Some(OsStr::new(consts::RECEIPTS_DIR)),
        "{} is not a custody manifest under `{}`",
        path.display(),
        consts::RECEIPTS_DIR
    );
    let envelope = receipts
        .parent()
        .with_context(|| format!("{} has no parent", receipts.display()))?;
    ensure!(
        envelope.file_name().and_then(OsStr::to_str) == Some(manifest.target.as_str()),
        "envelope {} does not hold target `{}`",
        envelope.display(),
        manifest.target
    );
    Ok(envelope.to_path_buf())
}

/// Replays one retained finding with the record it was produced under, and
/// refuses to call it reproduced when the attempted settings or the outcome
/// differ. The envelope itself is never rewritten.
fn replay(root: &Path, args: &ReplayArgs) -> Result<()> {
    let verified = verify(root, &args.verify)?;
    let target = verified.inventory.target(&verified.manifest.target)?;
    ensure!(
        verified
            .manifest
            .replay
            .findings
            .iter()
            .any(|entry| entry == &args.finding),
        "`{}` is not a finding this envelope retains",
        args.finding
    );
    let input = manifest::member_path(&verified.envelope, &args.finding)?;
    let outcome = invoke::run(
        root,
        &verified.inventory,
        target,
        &Scope::Replay { input: &input },
    )?;
    let attempted = record::read(&outcome.sealed.path)?;
    ensure!(
        same_settings(&verified.manifest.invocation.record, &attempted.record),
        "the attempted replay settings differ from the recorded invocation"
    );
    ensure!(
        outcome.classification == verified.manifest.outcome.classification,
        "`{}` ended as {:?}, not the recorded {:?}; the original finding stays the reproducer",
        args.finding,
        outcome.classification,
        verified.manifest.outcome.classification
    );
    info!(
        target = %verified.manifest.target,
        finding = %args.finding,
        classification = ?outcome.classification,
        "custody replay reproduced the recorded finding"
    );
    Ok(())
}

fn same_settings(original: &InvocationRecord, attempted: &InvocationRecord) -> bool {
    original.target == attempted.target
        && original.record_version == attempted.record_version
        && original.instrumentation == attempted.instrumentation
        && original.architecture == attempted.architecture
        && original.policy == attempted.policy
        && original.policy_checksum == attempted.policy_checksum
        && bounded(&original.process_options) == bounded(&attempted.process_options)
}

fn bounded(options: &[String]) -> Vec<&str> {
    options
        .iter()
        .map(String::as_str)
        .filter(|option| {
            option.starts_with("-timeout=")
                || option.starts_with("-rss_limit_mb=")
                || option.starts_with("-max_len=")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "the deep-fuzz lane runs this as `just test fuzz-custody acceptance`"]
    fn fuzz_custody_fresh_consumer_replay() {
        acceptance::run(&crate::testing::workspace::root()).expect("custody acceptance");
    }
}
