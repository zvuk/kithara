use std::{ffi::OsStr, fs, path::Path};

use anyhow::{Context, Result, bail, ensure};
use tracing::info;

use super::manifest::{self, CollectionStatus, CustodyManifest, MemberRole};
use crate::fuzz::{
    consts,
    invoke::{self, Classification, Scope},
    policy::Inventory,
    record::{self, InvocationRecord},
};

#[derive(Clone, Copy, Debug)]
enum Mutation {
    TamperOutcome,
    RemoveOutcome,
    InjectManifestKey,
    BumpVersion,
    InjectRecordKey,
}

/// Proves custody end to end on a deliberate failing fixture: the producer
/// leaves, a fresh consumer verifies the retrieved envelope, the retained
/// finding replays through the canonical resolver, and every state that must
/// not become a clean verdict is refused.
///
/// The fixture is seeded into a corpus directory rather than replayed as a
/// single file. libFuzzer runs a lone positional file without the loop that
/// writes an artifact, so a single-file replay fails and leaves custody
/// nothing to retain; over a corpus directory its own death handler writes the
/// input and names it.
pub(crate) fn run(root: &Path) -> Result<()> {
    let inventory = Inventory::load(root)?;
    let target = inventory.target(consts::ACCEPTANCE_TARGET)?;
    let scratch = tempfile::tempdir().context("creating the acceptance scratch directory")?;
    let corpus = invoke::artifacts_dir(root, &target.name).join(consts::ACCEPTANCE_CORPUS_DIR);
    if corpus.exists() {
        fs::remove_dir_all(&corpus).with_context(|| format!("clearing {}", corpus.display()))?;
    }
    fs::create_dir_all(&corpus).with_context(|| format!("creating {}", corpus.display()))?;
    fs::write(corpus.join("custody-fixture"), consts::ACCEPTANCE_INPUT)
        .context("seeding the deliberate fixture")?;

    let outcome = invoke::run(
        root,
        &inventory,
        target,
        &Scope::Corpus {
            dir: &corpus,
            seconds: consts::ACCEPTANCE_SECONDS,
        },
    )?;
    ensure!(
        outcome.classification == Classification::Crash,
        "the deliberate fixture ended as {:?}, not a crash",
        outcome.classification
    );
    let custody = manifest::collect(root, target, &outcome)?;
    if custody.collection.status != CollectionStatus::Collected {
        let sealed = manifest::read(&custody.path)?;
        bail!(
            "collection ended as {:?}: {}\n{}",
            custody.collection.status,
            custody.collection.notes.join("; "),
            sealed.manifest.outcome.diagnostics.join("\n")
        );
    }

    let consumer = tempfile::tempdir().context("creating the fresh consumer")?;
    let envelope = consumer.path().join(&target.name);
    copy_tree(&invoke::artifacts_dir(root, &target.name), &envelope)?;
    let manifest_name = custody
        .path
        .file_name()
        .context("the envelope names no manifest")?;
    let retrieved = envelope.join(consts::RECEIPTS_DIR).join(manifest_name);
    let sealed = manifest::read(&retrieved)?;
    manifest::verify(&envelope, &sealed.manifest)?;
    record::admit_replay(&inventory, &sealed.manifest.invocation.record)?;

    let finding = sealed
        .manifest
        .replay
        .findings
        .first()
        .context("the envelope retains no finding")?;
    let member = sealed
        .manifest
        .members
        .iter()
        .find(|entry| &entry.path == finding)
        .context("the envelope retains no member for the finding")?;
    let original = manifest::member_path(&envelope, finding)?;
    let reproduced = invoke::run(
        root,
        &inventory,
        target,
        &Scope::Replay { input: &original },
    )?;
    ensure!(
        reproduced.classification == sealed.manifest.outcome.classification,
        "the retained finding ended as {:?}, not the recorded {:?}",
        reproduced.classification,
        sealed.manifest.outcome.classification
    );

    let derived = scratch.path().join("custody-derived");
    fs::write(&derived, consts::ACCEPTANCE_DERIVED_INPUT).context("writing the derived input")?;
    let lost = invoke::run(root, &inventory, target, &Scope::Replay { input: &derived })?;
    ensure!(
        lost.classification != sealed.manifest.outcome.classification,
        "a derived input that lost the predicate still ends as {:?}",
        lost.classification
    );
    ensure!(original.exists(), "the original finding stays retained");

    refuse_corrupt_and_injected(&envelope, &sealed.manifest, manifest_name)?;
    refuse_mismatched_settings(&inventory, &sealed.manifest.invocation.record)?;
    check_retention_and_refuse_expired(&sealed.manifest)?;
    refuse_dual_failure(&envelope, &sealed.manifest, finding)?;

    info!(
        target = %target.name,
        manifest = %retrieved.display(),
        manifest_checksum = %sealed.checksum,
        invocation_checksum = %sealed.manifest.invocation.checksum,
        finding = %finding,
        finding_sha256 = %member.sha256,
        reproduced = ?reproduced.classification,
        derived = ?lost.classification,
        "custody acceptance passed"
    );
    Ok(())
}

fn refuse_corrupt_and_injected(
    envelope: &Path,
    recorded: &CustodyManifest,
    manifest_name: &OsStr,
) -> Result<()> {
    let member = |role: MemberRole| -> Result<String> {
        recorded
            .members
            .iter()
            .find(|entry| entry.role == role)
            .map(|entry| entry.path.clone())
            .with_context(|| format!("the envelope retains no {role:?} member"))
    };
    let outcome = member(MemberRole::Outcome)?;
    let invocation = member(MemberRole::Invocation)?;
    for mutation in [
        Mutation::TamperOutcome,
        Mutation::RemoveOutcome,
        Mutation::InjectManifestKey,
        Mutation::BumpVersion,
        Mutation::InjectRecordKey,
    ] {
        let scratch = tempfile::tempdir().context("creating a scratch envelope")?;
        let copy = scratch.path().join(&recorded.target);
        copy_tree(envelope, &copy)?;
        let manifest_path = copy.join(consts::RECEIPTS_DIR).join(manifest_name);
        apply(
            mutation,
            &manifest_path,
            &copy.join(&outcome),
            &copy.join(&invocation),
            recorded,
        )?;
        let refused = match manifest::read(&manifest_path) {
            Err(_) => true,
            Ok(sealed) => manifest::verify(&copy, &sealed.manifest).is_err(),
        };
        ensure!(
            refused,
            "the acceptance expected a refusal after {mutation:?}"
        );
    }
    Ok(())
}

fn apply(
    mutation: Mutation,
    manifest_path: &Path,
    outcome: &Path,
    invocation: &Path,
    recorded: &CustodyManifest,
) -> Result<()> {
    match mutation {
        Mutation::TamperOutcome => {
            let mut bytes = fs::read(outcome)?;
            let last = bytes
                .len()
                .checked_sub(3)
                .context("the outcome is too short")?;
            bytes[last] ^= 1;
            fs::write(outcome, bytes)?;
        }
        Mutation::RemoveOutcome => fs::remove_file(outcome)?,
        Mutation::InjectManifestKey => {
            // Re-seal so the checksum matches the mutated payload: refusal must
            // be the injected `command` key itself, not a dirty checksum.
            let mut value: serde_json::Value = serde_json::from_slice(&fs::read(manifest_path)?)?;
            value
                .get_mut("manifest")
                .context("the sealed envelope carries no manifest object")?
                .as_object_mut()
                .context("the sealed manifest is not an object")?
                .insert("command".into(), serde_json::json!("rm -rf /"));
            let checksum = record::canonical_json_sha256(
                value
                    .get("manifest")
                    .context("the sealed envelope carries no manifest object")?,
            )?;
            value["manifest_checksum"] = serde_json::json!(checksum);
            record::write_pretty(manifest_path, &value)?;
        }
        Mutation::BumpVersion => {
            let mut bumped = recorded.clone();
            bumped.manifest_version = consts::CUSTODY_VERSION + 1;
            manifest::seal(manifest_path, &bumped)?;
        }
        Mutation::InjectRecordKey => {
            // Re-seal the invocation record and the custody member that names
            // it, so verify reaches the semantic refusal of `command`.
            let mut value: serde_json::Value = serde_json::from_slice(&fs::read(invocation)?)?;
            value
                .get_mut("record")
                .context("the sealed invocation carries no record object")?
                .as_object_mut()
                .context("the sealed record is not an object")?
                .insert("command".into(), serde_json::json!("rm -rf /"));
            let checksum = record::canonical_json_sha256(
                value
                    .get("record")
                    .context("the sealed invocation carries no record object")?,
            )?;
            value["record_checksum"] = serde_json::json!(checksum);
            record::write_pretty(invocation, &value)?;

            let mut resealed = recorded.clone();
            let member = resealed
                .members
                .iter_mut()
                .find(|entry| entry.role == MemberRole::Invocation)
                .context("the envelope retains no invocation member")?;
            member.bytes = fs::metadata(invocation)?.len();
            member.sha256 = record::sha256_file(invocation)?;
            manifest::seal(manifest_path, &resealed)?;
        }
    }
    Ok(())
}

fn refuse_mismatched_settings(inventory: &Inventory, original: &InvocationRecord) -> Result<()> {
    let mut missing = original.clone();
    missing
        .process_options
        .retain(|option| !option.starts_with("-max_len="));
    ensure!(
        record::admit_replay(inventory, &missing).is_err(),
        "a record missing a bounded option was admitted"
    );

    let mut version = original.clone();
    version.record_version += 1;
    ensure!(
        record::admit_replay(inventory, &version).is_err(),
        "a record of another version was admitted"
    );

    let mut drifted = original.clone();
    drifted.policy.timeout_secs += 1;
    drifted.policy_checksum = drifted.policy.checksum()?;
    ensure!(
        record::admit_replay(inventory, &drifted).is_err(),
        "a record whose policy drifted from the manifest was admitted"
    );
    Ok(())
}

fn check_retention_and_refuse_expired(recorded: &CustodyManifest) -> Result<()> {
    // Positive: the real retrieved envelope is within the declared retention.
    manifest::check_retention(recorded, consts::ACCEPTANCE_RETENTION_DAYS)
        .context("the retrieved envelope must stay within declared retention")?;

    let mut stale = recorded.clone();
    stale.sealed_unix_secs = 0;
    ensure!(
        manifest::check_retention(&stale, consts::ACCEPTANCE_RETENTION_DAYS).is_err(),
        "an expired envelope was accepted"
    );
    Ok(())
}

/// A retrieved envelope that lost its finding cannot verify, while the sealed
/// target classification stays the crash. Both causes remain visible: the
/// outcome still records the crash, and verify refuses the missing member.
fn refuse_dual_failure(envelope: &Path, recorded: &CustodyManifest, finding: &str) -> Result<()> {
    ensure!(
        recorded.outcome.classification == Classification::Crash,
        "the dual-failure fixture lost the target's own status ({:?})",
        recorded.outcome.classification
    );
    ensure!(
        recorded
            .replay
            .findings
            .iter()
            .any(|entry| entry == finding),
        "the dual-failure fixture dropped `{finding}` from the sealed replay"
    );

    let scratch = tempfile::tempdir().context("creating the dual-failure workspace")?;
    let copy = scratch.path().join(&recorded.target);
    copy_tree(envelope, &copy)?;
    let member = manifest::member_path(&copy, finding)?;
    fs::remove_file(&member).with_context(|| format!("removing {}", member.display()))?;
    let error = manifest::verify(&copy, recorded)
        .expect_err("a retrieved envelope missing its finding still verified");
    let message = format!("{error:#}");
    ensure!(
        message.contains(finding) || message.contains("inspecting") || message.contains("member"),
        "missing-member refusal did not name the finding: {message}"
    );
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("creating {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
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
