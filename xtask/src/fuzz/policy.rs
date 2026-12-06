//! Explicit per-target fuzz policy resolved from `tests/fuzz/Cargo.toml`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{consts, record};

#[derive(Debug, Deserialize)]
struct Manifest {
    package: Package,
    #[serde(default)]
    bin: Vec<BinTarget>,
}

#[derive(Debug, Deserialize)]
struct Package {
    metadata: PackageMetadata,
}

#[derive(Debug, Deserialize)]
struct PackageMetadata {
    kithara: KitharaMetadata,
}

#[derive(Debug, Deserialize)]
struct KitharaMetadata {
    fuzz: FuzzMetadata,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct FuzzMetadata {
    record_version: u64,
    policy: BTreeMap<String, PolicyDecl>,
    targets: BTreeMap<String, TargetDecl>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct PolicyDecl {
    base: Option<String>,
    timeout_secs: Option<u64>,
    rss_limit_mb: Option<u64>,
    max_len: Option<u64>,
    corpus: Option<String>,
    backend: Option<String>,
    input_bytes: Option<u64>,
    max_chunks: Option<u64>,
    max_frames: Option<u64>,
    pool_bytes: Option<u64>,
    max_sample_rate: Option<u32>,
    max_channels: Option<u16>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetDecl {
    policy: String,
    campaign: bool,
}

#[derive(Debug, Deserialize)]
struct BinTarget {
    name: String,
    path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetLimits {
    pub(crate) input_bytes: u64,
    pub(crate) max_chunks: u64,
    pub(crate) max_frames: u64,
    pub(crate) pool_bytes: u64,
    pub(crate) max_sample_rate: u32,
    pub(crate) max_channels: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResolvedPolicy {
    pub(crate) timeout_secs: u64,
    pub(crate) rss_limit_mb: u64,
    pub(crate) max_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) corpus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) limits: Option<TargetLimits>,
}

impl ResolvedPolicy {
    pub(crate) fn checksum(&self) -> Result<String> {
        record::canonical_json_sha256(self)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) source_path: String,
    pub(crate) policy: ResolvedPolicy,
    pub(crate) campaign: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Inventory {
    pub(crate) record_version: u64,
    targets: BTreeMap<String, Target>,
}

impl Inventory {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        let text = fs::read_to_string(root.join(consts::FUZZ_MANIFEST))
            .with_context(|| format!("reading {}", consts::FUZZ_MANIFEST))?;
        Self::parse(&text)
    }

    pub(crate) fn parse(manifest: &str) -> Result<Self> {
        let m: Manifest = toml::from_str(manifest)
            .with_context(|| format!("parsing {}", consts::FUZZ_MANIFEST))?;
        let fuzz = m.package.metadata.kithara.fuzz;
        ensure!(fuzz.record_version > 0, "record-version must be positive");
        let bins: BTreeMap<_, _> = m.bin.into_iter().map(|b| (b.name, b.path)).collect();
        for bin in bins.keys() {
            ensure!(
                fuzz.targets.contains_key(bin),
                "fuzz target `{bin}` declares no policy"
            );
        }
        let mut targets = BTreeMap::new();
        for (name, decl) in &fuzz.targets {
            let bin_path = bins
                .get(name)
                .with_context(|| format!("unknown fuzz target `{name}`"))?;
            let pol = fuzz.policy.get(&decl.policy).with_context(|| {
                format!("target `{name}` uses unknown policy `{}`", decl.policy)
            })?;
            targets.insert(
                name.clone(),
                Target {
                    name: name.clone(),
                    source_path: format!("{}/{bin_path}", consts::FUZZ_DIR),
                    policy: resolve(&decl.policy, pol, &fuzz.policy)?,
                    campaign: decl.campaign,
                },
            );
        }
        Ok(Self {
            record_version: fuzz.record_version,
            targets,
        })
    }

    pub(crate) fn campaign(&self) -> Vec<&Target> {
        self.targets.values().filter(|t| t.campaign).collect()
    }

    pub(crate) fn target(&self, name: &str) -> Result<&Target> {
        self.targets
            .get(name)
            .with_context(|| format!("`{name}` is not a registered target"))
    }
}

fn resolve(
    name: &str,
    decl: &PolicyDecl,
    policies: &BTreeMap<String, PolicyDecl>,
) -> Result<ResolvedPolicy> {
    let m = merge_chain(name, decl, policies)?;
    let timeout_secs = m
        .timeout_secs
        .with_context(|| format!("`{name}` omits timeout-secs"))?;
    let rss_limit_mb = m
        .rss_limit_mb
        .with_context(|| format!("`{name}` omits rss-limit-mb"))?;
    let max_len = m
        .max_len
        .with_context(|| format!("`{name}` omits max-len"))?;
    ensure!(
        timeout_secs > 0 && rss_limit_mb > 0 && max_len > 0,
        "`{name}` has zero limit"
    );
    let limits = build_limits(name, &m, max_len)?;
    Ok(ResolvedPolicy {
        timeout_secs,
        rss_limit_mb,
        max_len,
        corpus: m.corpus,
        backend: m.backend,
        limits,
    })
}

fn merge_chain(
    name: &str,
    decl: &PolicyDecl,
    policies: &BTreeMap<String, PolicyDecl>,
) -> Result<PolicyDecl> {
    let mut merged = PolicyDecl::default();
    let (mut chain, mut seen, mut cur) = (
        vec![name.to_owned()],
        BTreeSet::from([name.to_owned()]),
        decl,
    );
    loop {
        merged.fill_from(cur);
        let Some(base) = &cur.base else { break };
        chain.push(base.clone());
        ensure!(
            seen.insert(base.clone()),
            "`{name}` inherits from itself ({})",
            chain.join(" -> ")
        );
        cur = policies
            .get(base)
            .with_context(|| format!("`{name}` inherits unknown `{base}`"))?;
    }
    Ok(merged)
}

fn build_limits(name: &str, m: &PolicyDecl, max_len: u64) -> Result<Option<TargetLimits>> {
    match (
        m.input_bytes,
        m.max_chunks,
        m.max_frames,
        m.pool_bytes,
        m.max_sample_rate,
        m.max_channels,
    ) {
        (None, None, None, None, None, None) => Ok(None),
        (
            Some(input_bytes),
            Some(max_chunks),
            Some(max_frames),
            Some(pool_bytes),
            Some(max_sample_rate),
            Some(max_channels),
        ) => {
            let positive = input_bytes > 0
                && max_chunks > 0
                && max_frames > 0
                && pool_bytes > 0
                && max_sample_rate > 0
                && max_channels > 0;
            ensure!(positive, "`{name}` has zero target limit");
            ensure!(
                input_bytes == max_len,
                "`{name}` input-bytes ({input_bytes}) != max-len ({max_len})"
            );
            Ok(Some(TargetLimits {
                input_bytes,
                max_chunks,
                max_frames,
                pool_bytes,
                max_sample_rate,
                max_channels,
            }))
        }
        _ => bail!("`{name}` declares partial target limits"),
    }
}

impl PolicyDecl {
    fn fill_from(&mut self, o: &Self) {
        self.base = self.base.take().or_else(|| o.base.clone());
        self.timeout_secs = self.timeout_secs.or(o.timeout_secs);
        self.rss_limit_mb = self.rss_limit_mb.or(o.rss_limit_mb);
        self.max_len = self.max_len.or(o.max_len);
        self.corpus = self.corpus.take().or_else(|| o.corpus.clone());
        self.backend = self.backend.take().or_else(|| o.backend.clone());
        self.input_bytes = self.input_bytes.or(o.input_bytes);
        self.max_chunks = self.max_chunks.or(o.max_chunks);
        self.max_frames = self.max_frames.or(o.max_frames);
        self.pool_bytes = self.pool_bytes.or(o.pool_bytes);
        self.max_sample_rate = self.max_sample_rate.or(o.max_sample_rate);
        self.max_channels = self.max_channels.or(o.max_channels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[package]\nname = \"kithara-fuzz\"\n[package.metadata]\ncargo-fuzz = true\n\
[package.metadata.kithara.fuzz]\nrecord-version = 1\n\
[package.metadata.kithara.fuzz.policy.shared]\ntimeout-secs = 10\nrss-limit-mb = 2048\nmax-len = 4096\n\
[package.metadata.kithara.fuzz.policy.encoded]\nbase = \"shared\"\nmax-len = 65536\n\
corpus = \"crates/kithara-test-fixtures/seeds/encoded-media\"\nbackend = \"symphonia\"\n\
input-bytes = 65536\nmax-chunks = 4096\nmax-frames = 4194304\npool-bytes = 67108864\n\
max-sample-rate = 384000\nmax-channels = 8\n\
[package.metadata.kithara.fuzz.targets]\nfirst = { policy = \"shared\", campaign = true }\n\
second = { policy = \"encoded\", campaign = false }\n\
[[bin]]\nname = \"first\"\npath = \"fuzz_targets/first.rs\"\n\
[[bin]]\nname = \"second\"\npath = \"fuzz_targets/second.rs\"\n";

    #[test]
    fn every_registered_target_resolves_an_explicit_policy() {
        let inv = Inventory::parse(SAMPLE).expect("resolves");
        let first = inv.target("first").expect("first");
        assert_eq!(
            (
                first.policy.timeout_secs,
                first.policy.rss_limit_mb,
                first.policy.max_len
            ),
            (10, 2048, 4096)
        );
        assert!(
            first.policy.limits.is_none()
                && first.campaign
                && first.source_path == "tests/fuzz/fuzz_targets/first.rs"
        );
        let second = inv.target("second").expect("second");
        assert_eq!(second.policy.backend.as_deref(), Some("symphonia"));
        assert!(second.policy.limits.is_some() && !second.campaign && inv.campaign().len() == 1);
        assert_ne!(
            first.policy.checksum().expect("s"),
            second.policy.checksum().expect("s")
        );
    }

    #[test]
    fn incomplete_unknown_or_cyclic_policies_are_rejected() {
        for (old, new, needle) in [
            (
                "path = \"fuzz_targets/second.rs\"",
                "path = \"fuzz_targets/second.rs\"\n[[bin]]\nname = \"third\"\npath = \"fuzz_targets/third.rs\"",
                "third",
            ),
            (
                "second = { policy = \"encoded\", campaign = false }",
                "second = { policy = \"encoded\", campaign = false }\nthird = { policy = \"shared\", campaign = true }",
                "third",
            ),
            ("policy = \"shared\"", "policy = \"missing\"", "missing"),
            ("rss-limit-mb = 2048\n", "", "rss-limit-mb"),
            ("max-len = 4096", "max-len = 4096\njobs = 4", "jobs"),
            ("max-channels = 8\n", "", "partial target limits"),
            ("timeout-secs = 10", "timeout-secs = 0", "zero limit"),
            ("max-channels = 8", "max-channels = 0", "zero target limit"),
            ("input-bytes = 65536", "input-bytes = 4096", "input-bytes"),
            ("base = \"shared\"", "base = \"absent\"", "absent"),
        ] {
            let err = Inventory::parse(&SAMPLE.replace(old, new)).expect_err("must fail");
            assert!(
                format!("{err:#}").contains(needle),
                "missing `{needle}` in `{err:#}`"
            );
        }
        let cyclic = SAMPLE
            .replace("base = \"shared\"", "base = \"encoded\"")
            .replace(
                "[package.metadata.kithara.fuzz.policy.shared]",
                "[package.metadata.kithara.fuzz.policy.shared]\nbase = \"encoded\"",
            );
        let err = Inventory::parse(&cyclic).expect_err("cyclic must fail");
        assert!(
            format!("{err:#}").contains("inherits from itself"),
            "{err:#}"
        );
    }

    #[test]
    fn the_shipped_manifest_resolves_every_target() {
        let inv = Inventory::load(&crate::testing::workspace::root()).expect("shipped policy");
        let registered: BTreeSet<&str> = inv.targets.keys().map(String::as_str).collect();
        let names = "aes_decrypt assets_key encoded_media_decode file_config \
            hls_internal_parsing play_resource_config storage_mem_resource \
            storage_mmap_resource stream_read_seek";
        for name in names.split_whitespace() {
            assert!(
                registered.contains(name) && inv.target(name).expect("t").campaign,
                "{name}"
            );
        }
        let enc = inv
            .target("encoded_media_decode")
            .expect("encoded_media_decode");
        assert_eq!(enc.policy.backend.as_deref(), Some("symphonia"));
        assert!(enc.policy.corpus.is_some() && enc.policy.limits.is_some());
        assert!(!inv.target("invocation_control").expect("control").campaign);
    }
}
