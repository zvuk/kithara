use std::{
    collections::BTreeSet,
    env, fs,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::fuzz::{
    consts,
    invoke::{self, Classification, Outcome},
    policy::Target,
    record::{self, OutcomeRecord, ReadRecord},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemberRole {
    Invocation,
    Outcome,
    Finding,
    Corpus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    pub(crate) path: String,
    pub(crate) role: MemberRole,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CollectionStatus {
    Collected,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Collection {
    pub(crate) status: CollectionStatus,
    pub(crate) notes: Vec<String>,
}

/// Where the snapshot came from. A branch run stays distinguishable from an
/// accepted one, and custody never promotes either into the prepared corpus.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Origin {
    pub(crate) ci: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) run: Option<String>,
}

/// What a consumer needs to replay, as data: a target, the retained sealed
/// record and the findings it produced. No field here is ever a command.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReplayDescription {
    pub(crate) resolver: String,
    pub(crate) target: String,
    pub(crate) invocation_path: String,
    pub(crate) invocation_checksum: String,
    pub(crate) findings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustodyManifest {
    pub(crate) kind: String,
    pub(crate) manifest_version: u64,
    pub(crate) target: String,
    pub(crate) sealed_unix_secs: u64,
    pub(crate) origin: Origin,
    pub(crate) invocation: ReadRecord,
    pub(crate) outcome: OutcomeRecord,
    pub(crate) collection: Collection,
    pub(crate) members: Vec<Member>,
    pub(crate) replay: ReplayDescription,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ReadManifest {
    #[serde(rename = "manifest_checksum")]
    pub(crate) checksum: String,
    pub(crate) manifest: CustodyManifest,
}

#[derive(Debug, Clone)]
pub(crate) struct Custody {
    pub(crate) path: PathBuf,
    pub(crate) collection: Collection,
}

/// Reads one sealed envelope and refuses anything this version cannot read.
pub(crate) fn read(path: &Path) -> Result<ReadManifest> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let out: ReadManifest =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    ensure!(
        record::canonical_json_sha256(&out.manifest)? == out.checksum,
        "{} misses its sealed checksum",
        path.display()
    );
    ensure!(
        out.manifest.kind == consts::CUSTODY_KIND,
        "unsupported custody kind `{}`",
        out.manifest.kind
    );
    ensure!(
        out.manifest.manifest_version == consts::CUSTODY_VERSION,
        "unsupported custody version {}",
        out.manifest.manifest_version
    );
    Ok(out)
}

pub(crate) fn seal(path: &Path, manifest: &CustodyManifest) -> Result<()> {
    let checksum = record::canonical_json_sha256(manifest)?;
    let file = serde_json::json!({ "manifest_checksum": checksum, "manifest": manifest });
    record::write_pretty(path, &file)
}

/// Resolves one member under the envelope, refusing anything that leaves it,
/// names a directory, or reaches a file through a link.
pub(crate) fn member_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            other => bail!("member `{relative}` leaves the envelope ({other:?})"),
        }
    }
    ensure!(!clean.as_os_str().is_empty(), "an empty member path");
    let full = root.join(&clean);
    let meta =
        fs::symlink_metadata(&full).with_context(|| format!("inspecting {}", full.display()))?;
    ensure!(
        meta.file_type().is_file(),
        "member {} is not a regular file",
        full.display()
    );
    Ok(full)
}

/// Checks every retained byte against the manifest, and the relayed records
/// against the files they were relayed from.
pub(crate) fn verify(envelope: &Path, manifest: &CustodyManifest) -> Result<()> {
    let mut seen = BTreeSet::new();
    for entry in &manifest.members {
        ensure!(
            seen.insert(entry.path.as_str()),
            "member `{}` is listed twice",
            entry.path
        );
        let full = member_path(envelope, &entry.path)?;
        ensure!(
            fs::metadata(&full)?.len() == entry.bytes,
            "member `{}` changed size",
            entry.path
        );
        ensure!(
            record::sha256_file(&full)? == entry.sha256,
            "member `{}` misses its checksum",
            entry.path
        );
    }
    let named = member_named(manifest, &manifest.replay.invocation_path)?;
    ensure!(
        named.role == MemberRole::Invocation,
        "`{}` is not the retained invocation record",
        manifest.replay.invocation_path
    );
    let retained = record::read(&member_path(envelope, &manifest.replay.invocation_path)?)?;
    ensure!(
        retained.checksum == manifest.replay.invocation_checksum
            && retained.checksum == manifest.invocation.checksum,
        "the relayed invocation record is not the retained file"
    );
    let outcome_path = member_path(envelope, &member_of(manifest, MemberRole::Outcome)?.path)?;
    let outcome: OutcomeRecord = serde_json::from_slice(&fs::read(&outcome_path)?)
        .with_context(|| format!("parsing {}", outcome_path.display()))?;
    ensure!(
        record::canonical_json_sha256(&outcome)?
            == record::canonical_json_sha256(&manifest.outcome)?,
        "the relayed outcome is not the retained file"
    );
    ensure!(
        manifest.replay.resolver == consts::RECORD_KIND,
        "unsupported replay resolver `{}`",
        manifest.replay.resolver
    );
    ensure!(
        manifest.replay.target == manifest.target,
        "the replay description names `{}`, not `{}`",
        manifest.replay.target,
        manifest.target
    );
    for finding in &manifest.replay.findings {
        let entry = member_named(manifest, finding)?;
        ensure!(
            entry.role == MemberRole::Finding,
            "`{finding}` is not a retained finding"
        );
    }
    Ok(())
}

/// Refuses a snapshot older than the retention the declared artifact policy
/// gives it. The caller states that policy; custody invents no window.
pub(crate) fn check_retention(manifest: &CustodyManifest, retention_days: u64) -> Result<()> {
    let age = now_secs().saturating_sub(manifest.sealed_unix_secs);
    ensure!(
        age <= retention_days.saturating_mul(consts::SECS_PER_DAY),
        "the envelope is {age} s old, past the declared {retention_days} day retention"
    );
    Ok(())
}

/// Harvests one invocation's raw evidence into a sealed envelope. The target's
/// own status is relayed whole and never replaced by this collection's.
pub(crate) fn collect(root: &Path, target: &Target, outcome: &Outcome) -> Result<Custody> {
    let envelope = invoke::artifacts_dir(root, &target.name);
    let file_name = outcome
        .outcome_path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("naming {}", outcome.outcome_path.display()))?;
    let stamp = file_name
        .strip_prefix(consts::OUTCOME_PREFIX)
        .and_then(|rest| rest.strip_suffix(".json"))
        .with_context(|| format!("unexpected outcome name `{file_name}`"))?;
    let invocation = record::read(&outcome.sealed.path)?;
    let recorded: OutcomeRecord = serde_json::from_slice(&fs::read(&outcome.outcome_path)?)
        .with_context(|| format!("parsing {}", outcome.outcome_path.display()))?;

    let mut members = Vec::new();
    let mut notes = Vec::new();
    let mut findings = Vec::new();
    let invocation_path = invoke::rel(&envelope, &outcome.sealed.path);
    push_member(
        &envelope,
        &mut members,
        &mut notes,
        &invocation_path,
        MemberRole::Invocation,
    );
    push_member(
        &envelope,
        &mut members,
        &mut notes,
        &invoke::rel(&envelope, &outcome.outcome_path),
        MemberRole::Outcome,
    );
    for printed in &recorded.findings {
        match resolve_finding(root, printed) {
            Ok(path) => {
                let relative = invoke::rel(&envelope, &path);
                push_member(
                    &envelope,
                    &mut members,
                    &mut notes,
                    &relative,
                    MemberRole::Finding,
                );
                findings.push(relative);
            }
            Err(error) => notes.push(format!("{printed}: {error:#}")),
        }
    }
    if recorded.classification != Classification::Completed && findings.is_empty() {
        notes.push(format!(
            "the target ended as {:?} but named no artifact",
            recorded.classification
        ));
    }
    if let Some(corpus) = &invocation.record.corpus {
        match corpus_members(&envelope, &root.join(&corpus.working_path)) {
            Ok(entries) => members.extend(entries),
            Err(error) => notes.push(format!("{}: {error:#}", corpus.working_path)),
        }
    }

    let collection = Collection {
        status: if notes.is_empty() {
            CollectionStatus::Collected
        } else {
            CollectionStatus::Failed
        },
        notes,
    };
    let manifest = CustodyManifest {
        kind: consts::CUSTODY_KIND.to_owned(),
        manifest_version: consts::CUSTODY_VERSION,
        target: target.name.clone(),
        sealed_unix_secs: now_secs(),
        origin: origin(),
        invocation,
        outcome: recorded,
        collection: collection.clone(),
        members,
        replay: ReplayDescription {
            resolver: consts::RECORD_KIND.to_owned(),
            target: target.name.clone(),
            invocation_path,
            invocation_checksum: outcome.sealed.checksum.clone(),
            findings,
        },
    };
    let path = outcome
        .outcome_path
        .with_file_name(format!("{}{stamp}.json", consts::CUSTODY_PREFIX));
    seal(&path, &manifest)?;
    read(&path)?;
    Ok(Custody { path, collection })
}

fn member_named<'a>(manifest: &'a CustodyManifest, path: &str) -> Result<&'a Member> {
    manifest
        .members
        .iter()
        .find(|entry| entry.path == path)
        .with_context(|| format!("the envelope retains no member `{path}`"))
}

fn member_of(manifest: &CustodyManifest, role: MemberRole) -> Result<&Member> {
    manifest
        .members
        .iter()
        .find(|entry| entry.role == role)
        .with_context(|| format!("the envelope retains no {role:?} member"))
}

fn member(envelope: &Path, relative: &str, role: MemberRole) -> Result<Member> {
    let full = member_path(envelope, relative)?;
    Ok(Member {
        path: relative.to_owned(),
        role,
        bytes: fs::metadata(&full)?.len(),
        sha256: record::sha256_file(&full)?,
    })
}

fn push_member(
    envelope: &Path,
    members: &mut Vec<Member>,
    notes: &mut Vec<String>,
    relative: &str,
    role: MemberRole,
) {
    match member(envelope, relative, role) {
        Ok(entry) => members.push(entry),
        Err(error) => notes.push(format!("{relative}: {error:#}")),
    }
}

fn resolve_finding(root: &Path, printed: &str) -> Result<PathBuf> {
    let candidate = Path::new(printed);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    fs::canonicalize(&joined).with_context(|| format!("canonicalizing {}", joined.display()))
}

fn corpus_members(envelope: &Path, working: &Path) -> Result<Vec<Member>> {
    let mut entries = Vec::new();
    let mut pending = vec![working.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in
            fs::read_dir(&directory).with_context(|| format!("reading {}", directory.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else {
                entries.push(member(
                    envelope,
                    &invoke::rel(envelope, &path),
                    MemberRole::Corpus,
                )?);
            }
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn origin() -> Origin {
    let var = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
    if let Some(run) = var("GITHUB_RUN_ID") {
        return Origin {
            ci: "github".to_owned(),
            reference: var("GITHUB_REF_NAME"),
            run: Some(run),
        };
    }
    if let Some(run) = var("CI_JOB_ID") {
        return Origin {
            ci: "gitlab".to_owned(),
            reference: var("CI_COMMIT_REF_NAME"),
            run: Some(run),
        };
    }
    Origin {
        ci: "local".to_owned(),
        reference: None,
        run: None,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use glob::Pattern;
    use kithara_devtools::common::project::ProjectConfig;
    use tempfile::tempdir;

    use super::*;
    use crate::{
        affected::{CustodyDeclaration, NamedInput},
        fuzz::{
            policy::Inventory,
            record::{InvocationMode, test_record},
        },
    };

    type Fixture = (tempfile::TempDir, PathBuf, Target, Outcome);

    fn fixture() -> Fixture {
        let inv = Inventory::load(&crate::testing::workspace::root()).expect("inventory");
        let target = inv.target("invocation_control").expect("control").clone();
        let guard = tempdir().expect("workspace");
        let root = guard.path().to_path_buf();
        let envelope = invoke::artifacts_dir(&root, &target.name);
        let receipts = invoke::receipts_dir(&root, &target.name);
        let sealed = test_record(
            &inv,
            &target.name,
            target.policy.clone(),
            InvocationMode::Replay,
        )
        .seal(&receipts.join("invocation-1.json"))
        .expect("seal");
        let finding = envelope.join("crash-abc");
        fs::write(&finding, b"kithara-fuzz-custody-failure").expect("finding");
        let outcome_path = receipts.join("outcome-1.json");
        record::write_pretty(
            &outcome_path,
            &OutcomeRecord {
                kind: consts::OUTCOME_KIND.to_owned(),
                invocation_checksum: sealed.checksum.clone(),
                invocation_path: "receipts/invocation-1.json".to_owned(),
                target: target.name.clone(),
                classification: Classification::Crash,
                exit_code: Some(1),
                notes: Vec::new(),
                findings: vec![finding.to_string_lossy().into_owned()],
                diagnostics: Vec::new(),
            },
        )
        .expect("outcome");
        let outcome = Outcome {
            classification: Classification::Crash,
            sealed,
            outcome_path,
        };
        (guard, root, target, outcome)
    }

    /// Every declared affected route, straight from the live project config.
    fn named_inputs() -> BTreeMap<String, NamedInput> {
        let config =
            ProjectConfig::load(&crate::testing::workspace::root()).expect("project config");
        toml::Value::Table(config.affected.clone())
            .try_into()
            .expect("affected routes")
    }

    fn covered(group: &BTreeSet<String>, path: &str) -> bool {
        group
            .iter()
            .any(|glob| Pattern::new(glob).expect("declared glob").matches(path))
    }

    fn resolves(name: &str, mut value: &serde_json::Value) -> bool {
        for part in name.split('.') {
            let Some(next) = value.get(part) else {
                return false;
            };
            value = next;
        }
        true
    }

    #[test]
    fn fuzz_custody_manifest_controls() {
        let (_guard, root, target, outcome) = fixture();
        let custody = collect(&root, &target, &outcome).expect("collect");
        let envelope = invoke::artifacts_dir(&root, &target.name);
        let sealed = read(&custody.path).expect("read");
        verify(&envelope, &sealed.manifest).expect("verify");

        assert_eq!(custody.collection.status, CollectionStatus::Collected);
        assert!(custody.collection.notes.is_empty());
        assert_eq!(sealed.manifest.members.len(), 3);
        assert_eq!(sealed.manifest.replay.findings, ["crash-abc"]);
        assert_eq!(sealed.manifest.invocation.checksum, outcome.sealed.checksum);
        assert_eq!(
            sealed.manifest.outcome.classification,
            Classification::Crash
        );
        check_retention(&sealed.manifest, 30).expect("a fresh snapshot is within retention");

        let mut stale = sealed.manifest.clone();
        stale.sealed_unix_secs = 0;
        let stale_path = root.join("stale.json");
        seal(&stale_path, &stale).expect("seal");
        assert!(
            check_retention(&stale, 30).is_err(),
            "expired is unavailable"
        );
        assert!(read(&stale_path).is_ok(), "age is not a version");

        let outcome_file = outcome.outcome_path.clone();
        let mut recorded: OutcomeRecord =
            serde_json::from_slice(&fs::read(&outcome_file).expect("bytes")).expect("json");
        recorded.findings.clear();
        record::write_pretty(&outcome_file, &recorded).expect("rewrite");
        let failed = collect(&root, &target, &outcome).expect("collect");
        let again = read(&failed.path).expect("read");
        assert_eq!(failed.collection.status, CollectionStatus::Failed);
        assert_eq!(again.manifest.outcome.classification, Classification::Crash);
        assert!(!again.manifest.collection.notes.is_empty());
    }

    #[test]
    fn fuzz_custody_rejects_corrupt_and_injected_evidence() {
        let (_guard, root, target, outcome) = fixture();
        let custody = collect(&root, &target, &outcome).expect("collect");
        let envelope = invoke::artifacts_dir(&root, &target.name);
        let sealed = read(&custody.path).expect("read");
        verify(&envelope, &sealed.manifest).expect("verify");

        assert!(member_path(&envelope, "../escape").is_err());
        assert!(member_path(&envelope, "/etc/passwd").is_err());
        assert!(member_path(&envelope, "receipts").is_err());

        let finding = envelope.join("crash-abc");
        fs::write(&finding, b"kithara-fuzz-custody-FAILURE").expect("tamper");
        let error =
            verify(&envelope, &sealed.manifest).expect_err("a changed byte is not evidence");
        assert!(format!("{error:#}").contains("checksum"), "{error:#}");
        fs::remove_file(&finding).expect("remove");
        let missing =
            verify(&envelope, &sealed.manifest).expect_err("a missing finding still verified");
        assert!(
            format!("{missing:#}").contains("crash-abc")
                || format!("{missing:#}").contains("inspecting"),
            "{missing:#}"
        );
        assert_eq!(
            sealed.manifest.outcome.classification,
            Classification::Crash,
            "a missing member must not erase the target's own status"
        );
        fs::write(&finding, b"kithara-fuzz-custody-failure").expect("restore");

        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&custody.path).expect("bytes")).expect("json");
        value["manifest"]["command"] = serde_json::json!("rm -rf /");
        let checksum = record::canonical_json_sha256(&value["manifest"]).expect("checksum");
        value["manifest_checksum"] = serde_json::json!(checksum);
        let injected = root.join("injected.json");
        record::write_pretty(&injected, &value).expect("re-seal injected manifest");
        assert!(
            read(&injected).is_err(),
            "re-sealed metadata is data, never a command"
        );

        let mut bumped = sealed.manifest.clone();
        bumped.manifest_version = consts::CUSTODY_VERSION + 1;
        let bumped_path = root.join("bumped.json");
        seal(&bumped_path, &bumped).expect("seal");
        assert!(read(&bumped_path).is_err(), "an unknown version is refused");

        let invocation = envelope.join("receipts/invocation-1.json");
        let mut raw: serde_json::Value =
            serde_json::from_slice(&fs::read(&invocation).expect("bytes")).expect("json");
        raw["record"]["command"] = serde_json::json!("rm -rf /");
        let record_checksum = record::canonical_json_sha256(&raw["record"]).expect("checksum");
        raw["record_checksum"] = serde_json::json!(record_checksum);
        record::write_pretty(&invocation, &raw).expect("re-seal injected record");
        assert!(
            record::read(&invocation).is_err(),
            "re-sealed record metadata is data, never a command"
        );
    }

    /// The selection receipt for the fuzz/custody paths: the affected routes
    /// each path selects and the custody contract those routes declare. The
    /// generic `**/Cargo.toml` route also owns the fuzz manifest's package
    /// wiring; it routes packages and declares no evidence inputs.
    #[test]
    fn fuzz_custody_routes_declare_their_inputs_and_trust_scope() {
        let named = named_inputs();
        let receipt: &[(&str, &[&str])] = &[
            ("tests/fuzz/Cargo.toml", &["**/Cargo.toml", "tests/fuzz/**"]),
            ("tests/fuzz/README.md", &["tests/fuzz/**"]),
            (
                "tests/fuzz/fuzz_targets/invocation_control.rs",
                &["tests/fuzz/**"],
            ),
            ("xtask/src/fuzz/consts.rs", &["xtask/src/fuzz/**"]),
            ("xtask/src/fuzz/invoke.rs", &["xtask/src/fuzz/**"]),
            ("xtask/src/fuzz/custody/manifest.rs", &["xtask/src/fuzz/**"]),
        ];
        let mut declarations: BTreeMap<String, CustodyDeclaration> = BTreeMap::new();
        for (path, routes) in receipt {
            let mut selected = BTreeSet::new();
            for (glob, input) in &named {
                if Pattern::new(glob).expect("route glob").matches(path) {
                    selected.insert(glob.as_str());
                    if let Some(custody) = &input.custody {
                        declarations.insert(glob.clone(), custody.clone());
                    }
                }
            }
            assert_eq!(
                &selected,
                &routes.iter().copied().collect::<BTreeSet<_>>(),
                "the routes selected for {path}"
            );
        }
        assert_eq!(
            declarations
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            ["tests/fuzz/**", "xtask/src/fuzz/**"]
                .into_iter()
                .collect::<BTreeSet<_>>(),
            "every route selected for the fuzz/custody paths declares the contract"
        );
        for (glob, custody) in &declarations {
            for (group, values) in [
                ("corpus", &custody.corpus),
                ("config", &custody.config),
                ("invocation", &custody.invocation),
                ("retrieval", &custody.retrieval),
                ("trust", &custody.trust),
            ] {
                assert!(
                    !values.is_empty(),
                    "{glob} declares an empty custody {group}"
                );
            }
        }
        let mut twins = declarations.values();
        let contract = twins.next().expect("one declared contract");
        for twin in twins {
            assert_eq!(twin, contract, "both routes declare one custody contract");
        }
        // The key scope is the sealed envelope's identities: content
        // checksums and run identity. No verdict or source key exists here,
        // so a fuzz pass keyed only on static source can never satisfy a
        // campaign.
        assert_eq!(
            contract
                .trust
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            [
                "manifest_checksum",
                "record_checksum",
                "policy_checksum",
                "origin.run",
                "members",
            ]
            .into_iter()
            .collect::<BTreeSet<_>>(),
            "the trust scope binds content identities"
        );
    }

    /// The declared input classes cover what a collected envelope actually
    /// retains, and the declared keys bind those inputs' content.
    #[test]
    fn fuzz_custody_route_inputs_match_the_retained_envelope() {
        let (_guard, root, target, outcome) = fixture();
        let envelope = invoke::artifacts_dir(&root, &target.name);
        // Retain a working corpus snapshot beside the records, so every
        // member class an envelope can hold is checked against the route.
        let working = envelope.join("corpus-1");
        fs::create_dir_all(&working).expect("corpus directory");
        fs::write(working.join("seed"), b"seed").expect("corpus seed");
        let mut rebuilt = record::read(&outcome.sealed.path).expect("record").record;
        rebuilt.corpus = Some(invoke::corpus_identity(&root, &working).expect("corpus identity"));
        let resealed = rebuilt.seal(&outcome.sealed.path).expect("re-seal");
        let mut printed: OutcomeRecord =
            serde_json::from_slice(&fs::read(&outcome.outcome_path).expect("bytes")).expect("json");
        printed.invocation_checksum = resealed.checksum.clone();
        record::write_pretty(&outcome.outcome_path, &printed).expect("rewrite outcome");
        let outcome = Outcome {
            classification: outcome.classification,
            sealed: resealed,
            outcome_path: outcome.outcome_path,
        };
        let custody = collect(&root, &target, &outcome).expect("collect");
        let sealed = read(&custody.path).expect("read");
        let named = named_inputs();
        let declared = named
            .get("tests/fuzz/**")
            .expect("tests/fuzz/** is a route")
            .custody
            .as_ref()
            .expect("tests/fuzz/** declares custody");
        let relative = |path: &Path| {
            path.strip_prefix(&root)
                .expect("inside the workspace")
                .to_string_lossy()
                .into_owned()
        };
        for member in &sealed.manifest.members {
            let path = relative(&envelope.join(&member.path));
            let group = match member.role {
                MemberRole::Corpus => &declared.corpus,
                MemberRole::Invocation | MemberRole::Outcome => &declared.invocation,
                MemberRole::Finding => &declared.retrieval,
            };
            assert!(covered(group, &path), "{path} is not a declared input");
        }
        assert!(
            covered(&declared.retrieval, &relative(&custody.path)),
            "the retrieved manifest is a declared retrieval input"
        );
        assert!(
            covered(&declared.config, consts::FUZZ_MANIFEST),
            "the policy inventory is a declared config input"
        );
        assert!(
            covered(
                &declared.corpus,
                &format!(
                    "tests/fuzz/artifacts/{}/{}/custody-fixture",
                    target.name,
                    consts::ACCEPTANCE_CORPUS_DIR
                )
            ),
            "the acceptance corpus is a declared corpus input"
        );
        let inventory = Inventory::load(&crate::testing::workspace::root()).expect("inventory");
        let mut targets = inventory.campaign();
        targets.push(
            inventory
                .target(consts::ACCEPTANCE_TARGET)
                .expect("acceptance target"),
        );
        for target in targets {
            if let Some(corpus) = &target.policy.corpus {
                assert!(
                    covered(&declared.corpus, corpus),
                    "{corpus} is not a declared corpus input"
                );
            }
        }
        // The declared trust names are exactly the envelope's identity keys,
        // and each resolves to a sealed field.
        let identities: &[(&str, &str)] = &[
            ("manifest_checksum", "manifest_checksum"),
            ("record_checksum", "manifest.invocation.record_checksum"),
            (
                "policy_checksum",
                "manifest.invocation.record.policy_checksum",
            ),
            ("origin.run", "manifest.origin.run"),
            ("members", "manifest.members"),
        ];
        assert_eq!(
            declared
                .trust
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            identities
                .iter()
                .map(|(name, _)| *name)
                .collect::<BTreeSet<_>>(),
            "the trust scope names exactly the sealed identities"
        );
        let mut with_run = sealed.manifest.clone();
        with_run.origin.run = Some("receipt-run".to_owned());
        let json =
            serde_json::json!({ "manifest_checksum": &sealed.checksum, "manifest": with_run });
        for (name, path) in identities {
            assert!(resolves(path, &json), "{name} is not an envelope identity");
        }
        for (group, key) in [
            (&declared.corpus, "members"),
            (&declared.config, "policy_checksum"),
            (&declared.invocation, "record_checksum"),
            (&declared.retrieval, "manifest_checksum"),
        ] {
            assert!(!group.is_empty());
            assert!(
                declared.trust.contains(key),
                "{key} is outside the declared trust scope"
            );
        }
        let hex =
            |value: &str| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
        assert!(hex(&sealed.checksum));
        assert!(hex(&sealed.manifest.invocation.checksum));
        assert!(hex(&sealed.manifest.invocation.record.policy_checksum));
        for member in &sealed.manifest.members {
            assert!(hex(&member.sha256), "{} is not content-bound", member.path);
        }
    }
}
