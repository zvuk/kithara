use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    consts,
    policy::{Inventory, ResolvedPolicy, Target},
    record::{
        self, BinaryIdentity, CorpusFile, CorpusIdentity, InputIdentity, InvocationMode,
        InvocationRecord, OutcomeRecord, SealedRecord, SourceIdentity, ToolIdentity,
    },
};

#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope<'a> {
    Campaign { seconds: u64 },
    Corpus { dir: &'a Path, seconds: u64 },
    Replay { input: &'a Path },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Classification {
    Completed,
    Timeout,
    OutOfMemory,
    Crash,
    ToolFailure,
}

#[derive(Debug, Clone)]
pub(crate) struct Outcome {
    pub(crate) classification: Classification,
    pub(crate) sealed: SealedRecord,
    pub(crate) outcome_path: PathBuf,
}

pub(crate) fn run(
    root: &Path,
    inv: &Inventory,
    target: &Target,
    scope: &Scope<'_>,
) -> Result<Outcome> {
    let root = resolve_path(root)?;
    let target_dir = root.join(consts::FUZZ_DIR).join("target");
    let build = fuzz_cmd(&root, &target_dir, "build", &target.name).status()?;
    ensure!(
        build.success(),
        "building `{}` failed: {build}",
        target.name
    );

    let host = cmd_trimmed(&root, "rustc", &["+nightly", "-vV"])?
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(str::to_owned)
        .context("`rustc -vV` named no host triple")?;
    let binary = target_dir.join(&host).join("release").join(&target.name);
    ensure!(binary.is_file(), "missing binary {}", binary.display());

    let artifacts = artifacts_dir(&root, &target.name);
    let opts = process_options(&target.policy, scope, &artifacts);
    let help = cmd_out(None, &binary, &["-help=1"], true)?;
    admit_options_from_help(&help, &opts)
        .with_context(|| format!("{} lacks bounded options", binary.display()))?;
    let binary_sha256 = crate::digest::file_sha256(&binary)?;

    let stamp = stamp();
    let receipts = receipts_dir(&root, &target.name);
    let (mode, corpus, input, replay_input) = match scope {
        Scope::Campaign { .. } => {
            let cdir = artifacts.join(format!("corpus-{stamp}"));
            let c = prepare_corpus(&root, &target.policy, &cdir)?;
            (InvocationMode::Campaign, c, None, None)
        }
        Scope::Corpus { dir, .. } => (
            InvocationMode::Campaign,
            Some(corpus_identity(&root, dir)?),
            None,
            None,
        ),
        Scope::Replay { input } => {
            let resolved = resolve_path(input)?;
            let identity = input_identity(&root, &resolved)?;
            let canon = fs::canonicalize(&resolved)
                .with_context(|| format!("canonicalizing {}", resolved.display()))?;
            (InvocationMode::Replay, None, Some(identity), Some(canon))
        }
    };
    let working_corpus = corpus.as_ref().map(|c| root.join(&c.working_path));

    let invocation = InvocationRecord {
        kind: consts::RECORD_KIND.to_owned(),
        record_version: inv.record_version,
        mode,
        target: target.name.clone(),
        source: source_identity(&root, target)?,
        binary: BinaryIdentity {
            path: rel(&root, &binary),
            sha256: binary_sha256.clone(),
        },
        tool: tool_identity(&root)?,
        architecture: host,
        instrumentation: consts::SANITIZER.to_owned(),
        policy: target.policy.clone(),
        policy_checksum: target.policy.checksum()?,
        process_options: opts.clone(),
        corpus,
        input,
    };
    let sealed = invocation.seal(&receipts.join(format!("invocation-{stamp}.json")))?;
    let target_arg = match scope {
        Scope::Campaign { .. } | Scope::Corpus { .. } => working_corpus.as_deref(),
        Scope::Replay { .. } => replay_input.as_deref(),
    };
    let (text, success, exit_code) =
        execute(&root, &target_dir, &target.name, target_arg, &opts, &sealed)?;
    ensure!(
        crate::digest::file_sha256(&binary)? == binary_sha256,
        "binary changed after seal"
    );
    ensure!(
        !text.contains("unrecognized flag"),
        "libFuzzer ignored a process option"
    );
    ensure!(
        record::read(&sealed.path)?.checksum == sealed.checksum,
        "sealed record changed"
    );

    let classification = classify(&text, success);
    let notes = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix(consts::TARGET_NOTE))
        .map(|s| s.trim().to_owned())
        .collect();
    let findings = text
        .lines()
        .filter_map(|l| l.split_once(consts::ARTIFACT_NOTE))
        .map(|(_, path)| path.trim().to_owned())
        .collect();
    let mut diagnostics: Vec<String> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .rev()
        .take(consts::DIAGNOSTIC_LINES)
        .map(str::to_owned)
        .collect();
    diagnostics.reverse();
    let outcome_path = receipts.join(format!("outcome-{stamp}.json"));
    let outcome = OutcomeRecord {
        kind: consts::OUTCOME_KIND.to_owned(),
        invocation_checksum: sealed.checksum.clone(),
        invocation_path: rel(&root, &sealed.path),
        target: target.name.clone(),
        classification,
        exit_code,
        notes,
        findings,
        diagnostics,
    };
    record::write_pretty(&outcome_path, &outcome)?;
    Ok(Outcome {
        classification,
        sealed,
        outcome_path,
    })
}

pub(crate) fn artifacts_dir(root: &Path, target: &str) -> PathBuf {
    root.join(consts::FUZZ_DIR).join("artifacts").join(target)
}

pub(crate) fn receipts_dir(root: &Path, target: &str) -> PathBuf {
    artifacts_dir(root, target).join(consts::RECEIPTS_DIR)
}

pub(crate) fn resolve_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("resolving current working directory")?
            .join(path))
    }
}

fn cmd_trimmed(root: &Path, prog: impl AsRef<Path>, args: &[&str]) -> Result<String> {
    Ok(cmd_out(Some(root), prog.as_ref(), args, false)?
        .trim()
        .to_owned())
}

fn source_identity(root: &Path, target: &Target) -> Result<SourceIdentity> {
    let tools = kithara_devtools::common::tools::ToolsConfig::load(root)?;
    let git = kithara_devtools::common::git::program(root, &tools);
    Ok(SourceIdentity {
        manifest: consts::FUZZ_MANIFEST.to_owned(),
        manifest_sha256: crate::digest::file_sha256(&root.join(consts::FUZZ_MANIFEST))?,
        target_path: target.source_path.clone(),
        target_sha256: crate::digest::file_sha256(&root.join(&target.source_path))?,
        git_commit: cmd_trimmed(root, &git, &["rev-parse", "HEAD"])?,
        git_dirty: !cmd_trimmed(root, &git, &["status", "--porcelain"])?.is_empty(),
    })
}

fn tool_identity(root: &Path) -> Result<ToolIdentity> {
    Ok(ToolIdentity {
        cargo_fuzz: cmd_trimmed(root, "cargo", &["+nightly", "fuzz", "--version"])?,
        toolchain: cmd_trimmed(root, "cargo", &["+nightly", "--version"])?,
        rustc: cmd_trimmed(root, "rustc", &["+nightly", "--version"])?,
    })
}

pub(crate) fn rel(root: &Path, path: &Path) -> String {
    let normalized = fs::canonicalize(root)
        .ok()
        .zip(fs::canonicalize(path).ok())
        .and_then(|(rr, rp)| rp.strip_prefix(&rr).ok().map(PathBuf::from))
        .or_else(|| path.strip_prefix(root).ok().map(PathBuf::from));
    normalized
        .unwrap_or_else(|| path.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}

fn fuzz_cmd(root: &Path, target_dir: &Path, sub: &str, target: &str) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "+nightly",
        "fuzz",
        sub,
        "--fuzz-dir",
        consts::FUZZ_DIR,
        "--sanitizer",
        consts::SANITIZER,
    ])
    .arg("--target-dir")
    .arg(target_dir)
    .arg(target)
    .current_dir(root)
    .env("CARGO_TARGET_DIR", target_dir)
    .env("CARGO_PROFILE_RELEASE_LTO", "false");
    cmd
}

fn input_identity(root: &Path, input: &Path) -> Result<InputIdentity> {
    let meta = fs::metadata(input).with_context(|| format!("inspecting {}", input.display()))?;
    ensure!(
        meta.is_file(),
        "replay input {} is not a file",
        input.display()
    );
    Ok(InputIdentity {
        path: rel(root, input),
        bytes: meta.len(),
        sha256: crate::digest::file_sha256(input)?,
    })
}

fn admit_options_from_help(help: &str, options: &[String]) -> Result<()> {
    for option in options {
        let name = option
            .strip_prefix('-')
            .and_then(|r| r.split('=').next())
            .filter(|n| !n.is_empty())
            .context("bad option")?;
        let ok = help.lines().any(|l| {
            l.trim_start()
                .strip_prefix(name)
                .is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        });
        ensure!(ok, "libFuzzer build does not support `-{name}`");
    }
    Ok(())
}

pub(crate) fn corpus_identity(root: &Path, dir: &Path) -> Result<CorpusIdentity> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(CorpusFile {
                name: entry.file_name().to_string_lossy().into_owned(),
                bytes: entry.metadata()?.len(),
                sha256: crate::digest::file_sha256(&entry.path())?,
            });
        }
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    ensure!(
        !files.is_empty(),
        "corpus {} declares no seed",
        dir.display()
    );
    let listing: String = files
        .iter()
        .map(|f| format!("{}:{}\n", f.name, f.sha256))
        .collect();
    let path = rel(root, dir);
    Ok(CorpusIdentity {
        prepared_path: path.clone(),
        checksum: crate::digest::sha256_hex(listing.as_bytes()),
        files,
        working_path: path,
    })
}

fn prepare_corpus(
    root: &Path,
    policy: &ResolvedPolicy,
    working: &Path,
) -> Result<Option<CorpusIdentity>> {
    let Some(prepared) = &policy.corpus else {
        return Ok(None);
    };
    let dir = root.join(prepared);
    let mut files = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(CorpusFile {
                name: entry.file_name().to_string_lossy().into_owned(),
                bytes: entry.metadata()?.len(),
                sha256: crate::digest::file_sha256(&entry.path())?,
            });
        }
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    ensure!(
        !files.is_empty(),
        "prepared corpus {} declares no seed",
        dir.display()
    );
    let listing: String = files
        .iter()
        .map(|f| format!("{}:{}\n", f.name, f.sha256))
        .collect();
    fs::create_dir_all(working)?;
    for file in &files {
        fs::copy(dir.join(&file.name), working.join(&file.name))?;
    }
    Ok(Some(CorpusIdentity {
        prepared_path: prepared.clone(),
        checksum: crate::digest::sha256_hex(listing.as_bytes()),
        files,
        working_path: rel(root, working),
    }))
}

fn process_options(policy: &ResolvedPolicy, scope: &Scope<'_>, artifacts: &Path) -> Vec<String> {
    let tail = match scope {
        Scope::Campaign { seconds } | Scope::Corpus { seconds, .. } => {
            format!("-max_total_time={seconds}")
        }
        Scope::Replay { .. } => "-runs=1".to_owned(),
    };
    let (t, r, m) = (policy.timeout_secs, policy.rss_limit_mb, policy.max_len);
    vec![
        format!("-timeout={t}"),
        format!("-rss_limit_mb={r}"),
        format!("-max_len={m}"),
        tail,
        format!("-artifact_prefix={}/", artifacts.display()),
    ]
}

fn execute(
    root: &Path,
    target_dir: &Path,
    target: &str,
    target_arg: Option<&Path>,
    options: &[String],
    sealed: &SealedRecord,
) -> Result<(String, bool, Option<i32>)> {
    let mut cmd = fuzz_cmd(root, target_dir, "run", target);
    if let Some(arg) = target_arg {
        cmd.arg(arg);
    }
    let out = cmd
        .arg("--")
        .args(options)
        .env(consts::INVOCATION_RECORD_ENV, &sealed.path)
        .env(consts::INVOCATION_CHECKSUM_ENV, &sealed.checksum)
        .output()
        .with_context(|| format!("running `{target}`"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    eprint!("{text}");
    Ok((text, out.status.success(), out.status.code()))
}

fn classify(text: &str, success: bool) -> Classification {
    for (marker, class) in [
        ("ERROR: libFuzzer: timeout", Classification::Timeout),
        (
            "ERROR: libFuzzer: out-of-memory",
            Classification::OutOfMemory,
        ),
        ("ERROR: libFuzzer: deadly signal", Classification::Crash),
        (
            "ERROR: libFuzzer: fuzz target exited",
            Classification::Crash,
        ),
        ("SUMMARY: AddressSanitizer", Classification::Crash),
    ] {
        if text.contains(marker) {
            return class;
        }
    }
    if success {
        Classification::Completed
    } else {
        Classification::ToolFailure
    }
}

fn cmd_out(dir: Option<&Path>, prog: &Path, args: &[&str], merge_stderr: bool) -> Result<String> {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    if let Some(cwd) = dir {
        cmd.current_dir(cwd);
    }
    let desc = format!("{} {}", prog.display(), args.join(" "));
    let out = cmd.output().with_context(|| format!("running {desc}"))?;
    ensure!(out.status.success(), "{desc} failed with {}", out.status);
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if merge_stderr {
        text.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    Ok(text)
}

fn stamp() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!(
        "{secs}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        ffi::OsString,
        io::{BufRead as _, BufReader, ErrorKind, Read as _},
        process::Stdio,
    };

    use tempfile::tempdir;

    use super::*;
    use crate::fuzz::record::test_record;

    struct RemoveOnDrop(Vec<PathBuf>);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = fs::remove_file(p);
            }
        }
    }

    fn top_level_json(dir: &Path) -> std::io::Result<BTreeSet<OsString>> {
        let mut out = BTreeSet::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let is_json = entry.path().extension().is_some_and(|x| x == "json");
            if entry.file_type()?.is_file() && is_json {
                out.insert(entry.file_name());
            }
        }
        Ok(out)
    }

    fn before_top_level_json(dir: &Path) -> BTreeSet<OsString> {
        match top_level_json(dir) {
            Ok(set) => set,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => panic!("reading {}: {e}", dir.display()),
        }
    }

    fn replay(
        root: &Path,
        inv: &Inventory,
        tgt: &Target,
        input: &Path,
    ) -> (Outcome, OutcomeRecord) {
        let out = run(root, inv, tgt, &Scope::Replay { input }).expect("replay");
        let rec = serde_json::from_slice(&fs::read(&out.outcome_path).expect("out")).expect("json");
        (out, rec)
    }

    fn wav(sample_rate: u32, channels: u16, frames: u32) -> Vec<u8> {
        let align = channels * 2;
        let data = frames * u32::from(align);
        let rate = sample_rate * u32::from(align);
        let mut out =
            b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\x10\0data\0\0\0\0"
                .to_vec();
        out[4..8].copy_from_slice(&(36 + data).to_le_bytes());
        out[22..24].copy_from_slice(&channels.to_le_bytes());
        out[24..28].copy_from_slice(&sample_rate.to_le_bytes());
        out[28..32].copy_from_slice(&rate.to_le_bytes());
        out[32..34].copy_from_slice(&align.to_le_bytes());
        out[40..44].copy_from_slice(&data.to_le_bytes());
        out.resize(44 + usize::try_from(data).expect("data"), 0x10);
        out
    }

    fn run_raw(binary: &Path, input: &Path, sealed: Option<(&Path, &str)>) -> std::process::Output {
        let mut cmd = Command::new(binary);
        cmd.arg(input).arg("-runs=1");
        if let Some((p, s)) = sealed {
            cmd.env(consts::INVOCATION_RECORD_ENV, p)
                .env(consts::INVOCATION_CHECKSUM_ENV, s);
        } else {
            cmd.env_remove(consts::INVOCATION_RECORD_ENV)
                .env_remove(consts::INVOCATION_CHECKSUM_ENV);
        }
        cmd.output().expect("exec fuzz bin")
    }

    fn execute_writing_probe_on_start(
        root: &Path,
        target: &str,
        input: &Path,
        options: &[String],
        sealed: &SealedRecord,
    ) -> (String, bool, String) {
        let target_dir = root.join(consts::FUZZ_DIR).join("target");
        let receipts = receipts_dir(root, target);
        let tag = format!("concurrent-probe-{}", stamp());
        let inv_probe = receipts.join(format!("invocation-{tag}.json"));
        let out_probe = receipts.join(format!("outcome-{tag}.json"));
        let _guard = RemoveOnDrop(vec![inv_probe.clone(), out_probe.clone()]);
        let (rec, sum) = (
            consts::INVOCATION_RECORD_ENV,
            consts::INVOCATION_CHECKSUM_ENV,
        );
        let mut child = fuzz_cmd(root, &target_dir, "run", target)
            .arg(input)
            .arg("--")
            .args(options)
            .env(rec, &sealed.path)
            .env(sum, &sealed.checksum)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn fuzz");
        let mut stdout = child.stdout.take().expect("stdout");
        let out_handle = std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = stdout.read_to_string(&mut buf);
            buf
        });
        let mut reader = BufReader::new(child.stderr.take().expect("stderr"));
        let (mut raw, mut stderr, mut wrote) = (Vec::new(), String::new(), false);
        while reader.read_until(b'\n', &mut raw).expect("read stderr") > 0 {
            let line = String::from_utf8_lossy(&raw).into_owned();
            raw.clear();
            eprint!("{line}");
            if !wrote && line.trim_start().starts_with("Running: ") {
                let payload = br#"{"concurrent":true}"#;
                fs::create_dir_all(&receipts).expect("receipts dir");
                fs::write(&inv_probe, payload).expect("write inv probe");
                fs::write(&out_probe, payload).expect("write out probe");
                wrote = true;
            }
            stderr.push_str(&line);
        }
        let status = child.wait().expect("wait fuzz");
        let mut text = out_handle.join().expect("join stdout");
        text.push_str(&stderr);
        assert!(wrote, "libFuzzer never emitted `Running:` before exit");
        assert!(inv_probe.exists() && out_probe.exists(), "probe missing");
        (text, status.success(), tag)
    }

    #[test]
    fn admit_options_and_classify_unit_contracts() {
        use Classification::*;
        let help = " timeout 1200\td\n rss_limit_mb 2048\td\n max_len 0\td\n max_total_time 0\td\n runs -1\td\n";
        let opts: Vec<String> = "-timeout=10 -rss_limit_mb=2048 -max_len=65536 -max_total_time=120"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        admit_options_from_help(help, &opts).expect("ok");
        assert!(admit_options_from_help(&help.replace(" timeout 1200\td\n", ""), &opts).is_err());
        assert!(admit_options_from_help(help, &["-unsupported=1".into()]).is_err());
        for (line, ok, class) in [
            ("ERROR: libFuzzer: timeout\n", false, Timeout),
            ("ERROR: libFuzzer: out-of-memory\n", false, OutOfMemory),
            ("ERROR: libFuzzer: deadly signal\n", false, Crash),
            ("SUMMARY: AddressSanitizer\n", false, Crash),
            ("ok\n", true, Completed),
            ("err\n", false, ToolFailure),
        ] {
            assert_eq!(classify(line, ok), class);
        }
    }

    #[test]
    fn receipts_stay_out_of_artifact_scan_and_paths_resolve_cleanly() {
        let dir = tempdir().expect("dir");
        let real = dir.path().join("real");
        let inv = Inventory::load(&crate::testing::workspace::root()).expect("inv");
        let tgt = inv.target("encoded_media_decode").expect("target");
        let artifacts = artifacts_dir(&real, &tgt.name);
        assert_eq!(
            top_level_json(&artifacts).expect_err("absent").kind(),
            ErrorKind::NotFound
        );
        assert!(before_top_level_json(&artifacts).is_empty());
        fs::create_dir_all(&artifacts).expect("artifacts");
        let legacy = artifacts.join("legacy-receipt.json");
        fs::write(&legacy, br#"{"legacy":true}"#).expect("legacy");
        let not_dir = top_level_json(&legacy).expect_err("file is not a dir");
        assert_ne!(not_dir.kind(), ErrorKind::NotFound);
        let before = top_level_json(&artifacts).expect("before");
        let rdir = receipts_dir(&real, &tgt.name);
        let rec = test_record(&inv, &tgt.name, tgt.policy.clone(), InvocationMode::Replay);
        let seal = rec.seal(&rdir.join("invocation-1.json")).expect("seal");
        let out_p = rdir.join("outcome-1.json");
        record::write_pretty(&out_p, &serde_json::json!({ "ok": true })).expect("outcome");
        let after = top_level_json(&artifacts).expect("after");
        assert!(after.is_subset(&before) && legacy.exists());
        let only_fake_root = real.join("only_in_fake_root.json");
        fs::write(&only_fake_root, b"{}").expect("fake root");
        let rel_probe = Path::new("only_in_fake_root.json");
        let cwd_got = resolve_path(rel_probe).expect("cwd resolve");
        assert_eq!(
            cwd_got,
            std::env::current_dir().expect("cwd").join(rel_probe)
        );
        assert_ne!(cwd_got, only_fake_root);
        let sub = real.join("sub");
        fs::create_dir_all(&sub).expect("sub");
        let raw = real.join("seed.bin");
        fs::write(&raw, b"seed").expect("write");
        let id = input_identity(&real, &sub.join("../seed.bin")).expect("id");
        assert_eq!(id.path, "seed.bin");
        assert_eq!(resolve_path(&raw).expect("abs"), raw);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let p = dir.path();
            let (sr, si, sj) = (p.join("sr"), p.join("si"), p.join("sj"));
            symlink(&real, &sr).expect("sr");
            symlink(&raw, &si).expect("si");
            symlink(&seal.path, &sj).expect("sj");
            assert_eq!(rel(&sr, &raw), "seed.bin");
            assert_eq!(rel(&real, &si), "seed.bin");
            assert_eq!(record::read(&sj).expect("read").checksum, seal.checksum);
        }
    }

    #[test]
    #[ignore = "run: just test run --lane=tooling --run-ignored=only '--narrow=package(=xtask) & test(=fuzz::invoke::tests::encoded_media_invocation_budget_controls)'"]
    fn encoded_media_invocation_budget_controls() {
        let root = crate::testing::workspace::root();
        let inv = Inventory::load(&root).expect("inv");
        let tgt = inv.target("invocation_control").expect("control");
        let dir = tempdir().expect("dir");
        let artifacts = artifacts_dir(&root, &tgt.name);
        let before_json = before_top_level_json(&artifacts);
        let receipts = receipts_dir(&root, &tgt.name);
        let write_run = |name: &str, bytes: &[u8]| {
            let p = dir.path().join(name);
            fs::write(&p, bytes).expect("write");
            replay(&root, &inv, tgt, &p)
        };
        let max_len = tgt.policy.max_len;
        let mut oversized = b"kithara-fuzz-report-length".to_vec();
        oversized.resize(usize::try_from(max_len).expect("usize") * 2, b'x');
        let (out, json) = write_run("oversized", &oversized);
        let max_note = format!("input-bytes={max_len}");
        let done = Classification::Completed;
        assert!(out.classification == done && json.notes.contains(&max_note));
        #[cfg(unix)]
        {
            let link = dir.path().join("oversized_link");
            std::os::unix::fs::symlink(dir.path().join("oversized"), &link).expect("symlink");
            let (sym_out, sym_json) = replay(&root, &inv, tgt, &link);
            assert!(sym_out.classification == done && sym_json.notes.contains(&max_note));
        }
        let res = write_run("resident", b"kithara-fuzz-resident-growth").0;
        assert_eq!(res.classification, Classification::OutOfMemory);
        let stalled = dir.path().join("stalled");
        fs::write(&stalled, b"kithara-fuzz-stalled-open").expect("write");
        let (out, rec) = replay(&root, &inv, tgt, &stalled);
        let opts = process_options(&tgt.policy, &Scope::Replay { input: &stalled }, &artifacts);
        let (text, ok, tag) =
            execute_writing_probe_on_start(&root, &tgt.name, &stalled, &opts, &out.sealed);
        let to = Classification::Timeout;
        assert_eq!((out.classification, classify(&text, ok)), (to, to));
        assert!(!text.contains(&tag), "receipt leaked");
        let rdir = Some(receipts.as_path());
        assert!(out.sealed.path.parent() == rdir && out.outcome_path.parent() == rdir);
        let after = top_level_json(&artifacts).expect("after");
        assert!(after.is_subset(&before_json), "top-level receipt JSON");
        let sealed = record::read(&out.sealed.path).expect("seal");
        let timeout_opt = format!("-timeout={}", tgt.policy.timeout_secs);
        assert!(sealed.record.process_options.contains(&timeout_opt));
        assert!(rec.invocation_checksum == sealed.checksum && rec.classification == to);
    }

    #[test]
    #[ignore = "run: just test run --lane=tooling --run-ignored=only '--narrow=package(=xtask) & test(=fuzz::invoke::tests::encoded_media_target_budget_controls)'"]
    fn encoded_media_target_budget_controls() {
        type PolicyMut = fn(&mut ResolvedPolicy);
        let root = crate::testing::workspace::root();
        let inv = Inventory::load(&root).expect("inv");
        let tgt = inv.target("encoded_media_decode").expect("target");
        let seeds = root.join("crates/kithara-test-fixtures/seeds/encoded-media");
        let mut sealed_path = None;
        let valid_seeds = "wav_pcm16_valid.wav adts_aac_valid.aac mpa_mp3_valid.mp3 flac_valid.flac mp4_aac_valid.m4a";
        for seed in valid_seeds.split_whitespace() {
            let (out, json) = replay(&root, &inv, tgt, &seeds.join(seed));
            assert_eq!(out.classification, Classification::Completed, "{seed}");
            let ok = json.notes.iter().any(|n| {
                n.starts_with("decoded backend=symphonia ")
                    && n.contains("sample_rate=44100 channels=1")
                    && n.contains("finite=true non_silent=true")
                    && !n.contains("frames=0 ")
            });
            assert!(ok, "{seed}");
            sealed_path.get_or_insert(out.sealed.path);
        }
        let back = record::read(&sealed_path.expect("seal")).expect("read");
        let admitted = record::admit_replay(&inv, &back.record).expect("admit");
        assert_eq!(admitted.name, tgt.name);
        let broken_seeds = "wav_zero_channels_fmt.wav wav_enormous_data_size.wav adts_truncated_frame.aac mpa_corrupt_frame_header.mp3 flac_truncated_streaminfo.flac mp4_enormous_chunk_offset.m4a";
        for broken in broken_seeds.split_whitespace() {
            let (out, json) = replay(&root, &inv, tgt, &seeds.join(broken));
            let res = (out.classification, json.notes.is_empty());
            assert_eq!(res, (Classification::Completed, false), "{broken}");
        }
        let dir = tempdir().expect("dir");
        let hi = dir.path().join("high_rate.wav");
        fs::write(&hi, wav(960_000, 1, 64)).expect("wav");
        let (go, gj) = replay(&root, &inv, tgt, &hi);
        let gnote = "budget_rejected reason=geometry".to_owned();
        assert!(go.classification == Classification::Completed && gj.notes.contains(&gnote));
        let vv = cmd_trimmed(&root, "rustc", &["+nightly", "-vV"]).expect("vV");
        let host = vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .expect("host");
        let d = consts::FUZZ_DIR;
        let bin = root.join(format!("{d}/target/{host}/release/encoded_media_decode"));
        let wav_seed = seeds.join("wav_pcm16_valid.wav");
        let seal_bin = |tag: &str, name: &str, f: PolicyMut| {
            let mut pol = tgt.policy.clone();
            f(&mut pol);
            test_record(&inv, name, pol, InvocationMode::Replay)
                .seal(&dir.path().join(format!("{tag}.json")))
                .expect("seal")
        };
        let run_ok = |s: Option<(&Path, &str)>| run_raw(&bin, &wav_seed, s).status.success();
        let fl: PolicyMut = |p| p.limits.as_mut().expect("l").max_frames = 64;
        let pl: PolicyMut = |p| p.limits.as_mut().expect("l").pool_bytes = 256;
        for (tag, reason, f) in [("frames", "max_frames", fl), ("pool", "pool_budget", pl)] {
            let seal = seal_bin(tag, "encoded_media_decode", f);
            let out = run_raw(&bin, &wav_seed, Some((&seal.path, &seal.checksum)));
            assert!(out.status.success(), "{tag}");
            let exp = format!("{} budget_rejected reason={reason}", consts::TARGET_NOTE);
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.lines().any(|l| l.trim() == exp), "{tag}");
        }
        assert!(!run_ok(None), "missing env");
        let noop: PolicyMut = |_| {};
        let bad_be: PolicyMut = |p| p.backend = Some("apple".into());
        let no_lim: PolicyMut = |p| p.limits = None;
        for (tag, name, f) in [
            ("target", "aes_decrypt", noop),
            ("backend", "encoded_media_decode", bad_be),
            ("limits", "encoded_media_decode", no_lim),
        ] {
            let seal = seal_bin(tag, name, f);
            assert!(!run_ok(Some((&seal.path, &seal.checksum))), "{tag}");
        }
        let ok = seal_bin("ok", "encoded_media_decode", noop);
        let mut t: serde_json::Value =
            serde_json::from_slice(&fs::read(&ok.path).expect("r")).expect("j");
        t["record"]["policy"]["max_len"] = serde_json::json!(123);
        let bad = dir.path().join("tampered.json");
        fs::write(&bad, serde_json::to_vec(&t).expect("j")).expect("w");
        assert!(!run_ok(Some((&bad, &ok.checksum))), "tampered");
    }
}
