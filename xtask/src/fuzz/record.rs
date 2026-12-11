//! Sealed effective invocation records and replay admission.

use std::{
    collections::BTreeMap,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{
    consts,
    invoke::Classification,
    policy::{Inventory, ResolvedPolicy, Target},
};

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buf = [0_u8; consts::SHA256_BUF_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {}", path.display()))?;
        if n == 0 {
            return Ok(hex::encode(digest.finalize()));
        }
        digest.update(&buf[..n]);
    }
}

pub(crate) fn canonical_json_sha256<T: Serialize>(value: &T) -> Result<String> {
    let value = canonicalize_value(serde_json::to_value(value)?);
    Ok(sha256_hex(&serde_json::to_vec(&value)?))
}

fn canonicalize_value(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_value).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map
                .into_iter()
                .map(|(k, v)| (k, canonicalize_value(v)))
                .collect();
            Value::Object(Map::from_iter(sorted))
        }
        scalar => scalar,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InvocationMode {
    Campaign,
    Replay,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SourceIdentity {
    pub(crate) manifest: String,
    pub(crate) manifest_sha256: String,
    pub(crate) target_path: String,
    pub(crate) target_sha256: String,
    pub(crate) git_commit: String,
    pub(crate) git_dirty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct BinaryIdentity {
    pub(crate) path: String,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ToolIdentity {
    pub(crate) cargo_fuzz: String,
    pub(crate) toolchain: String,
    pub(crate) rustc: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct InputIdentity {
    pub(crate) path: String,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CorpusFile {
    pub(crate) name: String,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CorpusIdentity {
    pub(crate) prepared_path: String,
    pub(crate) checksum: String,
    pub(crate) files: Vec<CorpusFile>,
    pub(crate) working_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvocationRecord {
    pub(crate) kind: String,
    pub(crate) record_version: u64,
    pub(crate) mode: InvocationMode,
    pub(crate) target: String,
    pub(crate) source: SourceIdentity,
    pub(crate) binary: BinaryIdentity,
    pub(crate) tool: ToolIdentity,
    pub(crate) architecture: String,
    pub(crate) instrumentation: String,
    pub(crate) policy: ResolvedPolicy,
    pub(crate) policy_checksum: String,
    pub(crate) process_options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) corpus: Option<CorpusIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<InputIdentity>,
}

#[derive(Debug, Clone)]
pub(crate) struct SealedRecord {
    pub(crate) path: PathBuf,
    pub(crate) checksum: String,
}

pub(crate) fn write_pretty<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

impl InvocationRecord {
    pub(crate) fn checksum(&self) -> Result<String> {
        canonical_json_sha256(self)
    }

    pub(crate) fn seal(&self, path: &Path) -> Result<SealedRecord> {
        let checksum = self.checksum()?;
        let file = serde_json::json!({ "record_checksum": checksum, "record": self });
        write_pretty(path, &file)?;
        ensure!(
            read(path)?.checksum == checksum,
            "sealed record checksum mismatch"
        );
        Ok(SealedRecord {
            path: path.to_path_buf(),
            checksum,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutcomeRecord {
    pub(crate) kind: String,
    pub(crate) invocation_checksum: String,
    pub(crate) invocation_path: String,
    pub(crate) target: String,
    pub(crate) classification: Classification,
    pub(crate) exit_code: Option<i32>,
    pub(crate) notes: Vec<String>,
    #[serde(default)]
    pub(crate) findings: Vec<String>,
    #[serde(default)]
    pub(crate) diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReadRecord {
    #[serde(rename = "record_checksum")]
    pub(crate) checksum: String,
    pub(crate) record: InvocationRecord,
}

pub(crate) fn read(path: &Path) -> Result<ReadRecord> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let out: ReadRecord =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    let sum = canonical_json_sha256(&out.record)?;
    ensure!(
        sum == out.checksum,
        "{} misses sealed checksum",
        path.display()
    );
    Ok(out)
}

pub(crate) fn admit_replay<'a>(inv: &'a Inventory, rec: &InvocationRecord) -> Result<&'a Target> {
    ensure!(
        rec.kind == consts::RECORD_KIND,
        "unsupported record kind `{}`",
        rec.kind
    );
    ensure!(
        rec.record_version == inv.record_version,
        "record version mismatch"
    );
    let target = inv.target(&rec.target)?;
    ensure!(
        rec.policy_checksum == rec.policy.checksum()?,
        "policy checksum mismatch"
    );
    ensure!(
        rec.policy == target.policy,
        "recorded policy differs from manifest"
    );
    for (flag, expected) in [
        ("-timeout=", target.policy.timeout_secs.to_string()),
        ("-rss_limit_mb=", target.policy.rss_limit_mb.to_string()),
        ("-max_len=", target.policy.max_len.to_string()),
    ] {
        let mut hits = rec
            .process_options
            .iter()
            .filter_map(|o| o.strip_prefix(flag));
        let Some(actual) = hits.next() else {
            bail!("replay record misses `{flag}{expected}`");
        };
        ensure!(
            actual == expected && hits.next().is_none(),
            "replay `{flag}{actual}` != `{expected}`"
        );
    }
    Ok(target)
}

#[cfg(test)]
pub(crate) fn test_record(
    inv: &Inventory,
    target_name: &str,
    policy: ResolvedPolicy,
    mode: InvocationMode,
) -> InvocationRecord {
    let target_path = inv.target(target_name).map_or_else(
        |_| format!("{}/fuzz_targets/{target_name}.rs", consts::FUZZ_DIR),
        |t| t.source_path.clone(),
    );
    let tail = if matches!(mode, InvocationMode::Campaign) {
        "-max_total_time=120"
    } else {
        "-runs=1"
    };
    let (t, r, m) = (policy.timeout_secs, policy.rss_limit_mb, policy.max_len);
    let opts = vec![
        format!("-timeout={t}"),
        format!("-rss_limit_mb={r}"),
        format!("-max_len={m}"),
        tail.to_owned(),
    ];
    InvocationRecord {
        kind: consts::RECORD_KIND.to_owned(),
        record_version: inv.record_version,
        mode,
        target: target_name.to_owned(),
        source: SourceIdentity {
            target_path,
            manifest: consts::FUZZ_MANIFEST.to_owned(),
            manifest_sha256: "0".repeat(64),
            target_sha256: "1".repeat(64),
            git_commit: "a".repeat(40),
            git_dirty: false,
        },
        binary: BinaryIdentity {
            path: format!("tests/fuzz/target/host/release/{target_name}"),
            sha256: "2".repeat(64),
        },
        tool: ToolIdentity {
            cargo_fuzz: "cargo-fuzz 0.13.1".into(),
            toolchain: "cargo 1.99.0-nightly".into(),
            rustc: "rustc 1.99.0-nightly".into(),
        },
        architecture: "host".to_owned(),
        instrumentation: consts::SANITIZER.to_owned(),
        policy_checksum: policy.checksum().expect("policy checksum"),
        process_options: opts,
        policy,
        corpus: None,
        input: None,
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn shipped_inventory() -> Inventory {
        Inventory::load(&crate::testing::workspace::root()).expect("shipped inventory")
    }

    #[test]
    fn sealed_record_roundtrip_tamper_and_policy_checksum() {
        let inv = shipped_inventory();
        let tgt = inv.target("encoded_media_decode").expect("target");
        let base = test_record(
            &inv,
            &tgt.name,
            tgt.policy.clone(),
            InvocationMode::Campaign,
        );
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("invocation.json");
        let sealed = base.seal(&path).expect("seal");
        let back = read(&path).expect("read");
        assert_eq!(back.checksum, sealed.checksum);
        assert_eq!(back.record.process_options, base.process_options);
        let mut changed = base.clone();
        changed.policy.max_len = 4_096;
        changed.policy.limits.as_mut().expect("limits").input_bytes = 4_096;
        assert_ne!(
            changed.checksum().expect("sum"),
            base.checksum().expect("sum")
        );
        let mut file: Value = serde_json::from_slice(&fs::read(&path).expect("b")).expect("json");
        file["record"]["policy"]["timeout_secs"] = serde_json::json!(3_600);
        fs::write(&path, serde_json::to_vec(&file).expect("json")).expect("rewrite");
        assert!(format!("{:#}", read(&path).expect_err("tampered")).contains("sealed checksum"));
    }

    #[test]
    fn admit_replay_verifies_policy_version_and_process_options() {
        type Mutator = fn(&mut InvocationRecord);
        let inv = shipped_inventory();
        let tgt = inv.target("encoded_media_decode").expect("target");
        let valid = test_record(&inv, &tgt.name, tgt.policy.clone(), InvocationMode::Replay);
        assert_eq!(admit_replay(&inv, &valid).expect("ok").name, tgt.name);
        let bad_pol: Mutator = |r| {
            r.policy.timeout_secs = 99;
            r.policy_checksum = r.policy.checksum().expect("sum");
        };
        let bad_opt: Mutator = |r| r.process_options[0] = "-timeout=99".to_owned();
        let miss_opt: Mutator = |r| {
            r.process_options
                .retain(|o| !o.starts_with("-rss_limit_mb="));
        };
        let cases: [(&str, Mutator); 7] = [
            ("kind", |r| r.kind = "other".to_owned()),
            ("version", |r| r.record_version += 1),
            ("target", |r| r.target = "unknown_target".to_owned()),
            ("policy_checksum", |r| r.policy_checksum = "f".repeat(64)),
            ("policy", bad_pol),
            ("option", bad_opt),
            ("missing", miss_opt),
        ];
        for (label, mutate) in cases {
            let mut cand = valid.clone();
            mutate(&mut cand);
            assert!(admit_replay(&inv, &cand).is_err(), "{label} should fail");
        }
    }
}
