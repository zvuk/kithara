use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use kithara_devtools::Ctx;
use tracing::info;

use super::manifest::{self, CollectionStatus, CustodyManifest};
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
    use std::fs;

    use tempfile::tempdir;

    use super::*;
    use crate::fuzz::invoke::Classification;

    fn copy_tree(from: &Path, to: &Path) -> Result<()> {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let destination = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                copy_tree(&entry.path(), &destination)?;
            } else {
                fs::copy(entry.path(), &destination)?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "builds the sanitizer-instrumented control target and replays a deliberate failure"]
    fn fuzz_custody_fresh_consumer_replay() {
        let root = crate::testing::workspace::root();
        let inventory = Inventory::load(&root).expect("inventory");
        let target = inventory.target("invocation_control").expect("control");
        let scratch = tempdir().expect("scratch");
        let input = scratch.path().join("custody-input");
        fs::write(&input, b"kithara-fuzz-custody-failure").expect("input");
        let outcome =
            invoke::run(&root, &inventory, target, &Scope::Replay { input: &input }).expect("run");
        assert_eq!(outcome.classification, Classification::Crash);
        let custody = manifest::collect(&root, target, &outcome).expect("collect");
        assert_eq!(custody.collection.status, CollectionStatus::Collected);

        let consumer = tempdir().expect("consumer");
        let envelope = consumer.path().join(&target.name);
        copy_tree(&invoke::artifacts_dir(&root, &target.name), &envelope).expect("retrieve");
        let retrieved = envelope
            .join(consts::RECEIPTS_DIR)
            .join(custody.path.file_name().expect("a manifest name"));
        let sealed = manifest::read(&retrieved).expect("read");
        manifest::verify(&envelope, &sealed.manifest).expect("verify");
        manifest::check_retention(&sealed.manifest, 30).expect("retention");
        record::admit_replay(&inventory, &sealed.manifest.invocation.record).expect("admit");

        let finding = sealed
            .manifest
            .replay
            .findings
            .first()
            .expect("a retained finding");
        let original = manifest::member_path(&envelope, finding).expect("finding");
        let reproduced = invoke::run(
            &root,
            &inventory,
            target,
            &Scope::Replay { input: &original },
        )
        .expect("run");
        assert_eq!(
            reproduced.classification,
            sealed.manifest.outcome.classification
        );

        let minimized = scratch.path().join("minimized");
        fs::write(&minimized, b"k").expect("minimized");
        let lost = invoke::run(
            &root,
            &inventory,
            target,
            &Scope::Replay { input: &minimized },
        )
        .expect("run");
        assert_ne!(lost.classification, sealed.manifest.outcome.classification);
        assert!(original.exists(), "the original finding stays retained");
    }
}
