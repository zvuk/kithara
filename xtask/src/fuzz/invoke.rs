//! The libFuzzer process: admitted options, one sealed record, one outcome.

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
    let root = absolutize(root);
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

    let opts = process_options(&target.policy, scope);
    let help = cmd_out(None, &binary, &["-help=1"], true)?;
    admit_options_from_help(&help, &opts)
        .with_context(|| format!("{} lacks bounded options", binary.display()))?;
    let binary_sha256 = record::sha256_file(&binary)?;

    let stamp = stamp();
    let artifacts = artifacts_dir(&root, &target.name);
    let receipts = receipts_dir(&root, &target.name);
    let (mode, corpus, input, replay_input) = match scope {
        Scope::Campaign { .. } => (
            InvocationMode::Campaign,
            prepare_corpus(
                &root,
                &target.policy,
                &artifacts.join(format!("corpus-{stamp}")),
            )?,
            None,
            None,
        ),
        Scope::Replay { input } => {
            let resolved = resolve_path(&root, input);
            let canon = fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
            let identity = input_identity(&root, &resolved)?;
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
        Scope::Campaign { .. } => working_corpus.as_deref(),
        Scope::Replay { .. } => replay_input.as_deref(),
    };
    let (text, success, exit_code) =
        execute(&root, &target_dir, &target.name, target_arg, &opts, &sealed)?;
    ensure!(
        record::sha256_file(&binary)? == binary_sha256,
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
    let outcome_path = receipts.join(format!("outcome-{stamp}.json"));
    let outcome = OutcomeRecord {
        kind: consts::OUTCOME_KIND.to_owned(),
        invocation_checksum: sealed.checksum.clone(),
        invocation_path: rel(&root, &sealed.path),
        target: target.name.clone(),
        classification,
        exit_code,
        notes,
    };
    record::write_pretty(&outcome_path, &outcome)?;
    Ok(Outcome {
        classification,
        sealed,
        outcome_path,
    })
}

fn artifacts_dir(root: &Path, target: &str) -> PathBuf {
    root.join(consts::FUZZ_DIR).join("artifacts").join(target)
}

fn receipts_dir(root: &Path, target: &str) -> PathBuf {
    artifacts_dir(root, target).join(consts::RECEIPTS_DIR)
}

fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    }
}

pub(crate) fn resolve_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if path.exists() {
        return absolutize(path);
    }
    absolutize(root).join(path)
}

fn cmd_trimmed(root: &Path, prog: &str, args: &[&str]) -> Result<String> {
    Ok(cmd_out(Some(root), Path::new(prog), args, false)?
        .trim()
        .to_owned())
}

fn source_identity(root: &Path, target: &Target) -> Result<SourceIdentity> {
    Ok(SourceIdentity {
        manifest: consts::FUZZ_MANIFEST.to_owned(),
        manifest_sha256: record::sha256_file(&root.join(consts::FUZZ_MANIFEST))?,
        target_path: target.source_path.clone(),
        target_sha256: record::sha256_file(&root.join(&target.source_path))?,
        git_commit: cmd_trimmed(root, "git", &["rev-parse", "HEAD"])?,
        git_dirty: !cmd_trimmed(root, "git", &["status", "--porcelain"])?.is_empty(),
    })
}

fn tool_identity(root: &Path) -> Result<ToolIdentity> {
    Ok(ToolIdentity {
        cargo_fuzz: cmd_trimmed(root, "cargo", &["+nightly", "fuzz", "--version"])?,
        toolchain: cmd_trimmed(root, "cargo", &["+nightly", "--version"])?,
        rustc: cmd_trimmed(root, "rustc", &["+nightly", "--version"])?,
    })
}

fn rel(root: &Path, path: &Path) -> String {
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
        sha256: record::sha256_file(input)?,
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
                sha256: record::sha256_file(&entry.path())?,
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
        checksum: record::sha256_hex(listing.as_bytes()),
        files,
        working_path: rel(root, working),
    }))
}

fn process_options(policy: &ResolvedPolicy, scope: &Scope<'_>) -> Vec<String> {
    let tail = match scope {
        Scope::Campaign { seconds } => format!("-max_total_time={seconds}"),
        Scope::Replay { .. } => "-runs=1".to_owned(),
    };
    let (t, r, m) = (policy.timeout_secs, policy.rss_limit_mb, policy.max_len);
    vec![
        format!("-timeout={t}"),
        format!("-rss_limit_mb={r}"),
        format!("-max_len={m}"),
        tail,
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
    use tempfile::tempdir;

    use super::*;
    use crate::fuzz::record::test_record;

    fn replay(
        root: &Path,
        inv: &Inventory,
        tgt: &Target,
        input: &Path,
    ) -> (Outcome, OutcomeRecord) {
        let out = run(root, inv, tgt, &Scope::Replay { input }).expect("replay");
        let rec =
            serde_json::from_slice(&fs::read(&out.outcome_path).expect("outcome")).expect("json");
        (out, rec)
    }

    fn wav(sample_rate: u32, channels: u16, frames: u32) -> Vec<u8> {
        let align = channels * 2;
        let data = frames * u32::from(align);
        let (riff, fmt, rate) = (36 + data, 16_u32, sample_rate * u32::from(align));
        let chunks: [&[u8]; 12] = [
            b"RIFF",
            &riff.to_le_bytes(),
            b"WAVEfmt ",
            &fmt.to_le_bytes(),
            &1_u16.to_le_bytes(),
            &channels.to_le_bytes(),
            &sample_rate.to_le_bytes(),
            &rate.to_le_bytes(),
            &align.to_le_bytes(),
            &16_u16.to_le_bytes(),
            b"data",
            &data.to_le_bytes(),
        ];
        let mut out: Vec<u8> = chunks.into_iter().flatten().copied().collect();
        out.resize(out.len() + usize::try_from(data).expect("data"), 0x10);
        out
    }

    fn run_raw(binary: &Path, input: &Path, sealed: Option<(&Path, &str)>) -> std::process::Output {
        let (rec, sum) = (
            consts::INVOCATION_RECORD_ENV,
            consts::INVOCATION_CHECKSUM_ENV,
        );
        let mut cmd = Command::new(binary);
        cmd.arg(input).arg("-runs=1");
        match sealed {
            Some((p, s)) => cmd.env(rec, p).env(sum, s),
            None => cmd.env_remove(rec).env_remove(sum),
        };
        cmd.output().expect("exec fuzz bin")
    }

    fn spawn_probe(receipts: &Path) -> (std::thread::JoinHandle<()>, PathBuf, PathBuf) {
        let inv = receipts.join("invocation-concurrent-probe.json");
        let out = receipts.join("outcome-concurrent-probe.json");
        let (p1, p2) = (inv.clone(), out.clone());
        let h = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = fs::write(p1, br#"{"concurrent":true}"#);
            let _ = fs::write(p2, br#"{"concurrent":true}"#);
        });
        (h, inv, out)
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
        let rdir = receipts_dir(&real, &tgt.name);
        let seal = test_record(&inv, &tgt.name, tgt.policy.clone(), InvocationMode::Replay)
            .seal(&rdir.join("invocation-1.json"))
            .expect("seal");
        let out_p = rdir.join("outcome-1.json");
        record::write_pretty(&out_p, &serde_json::json!({ "ok": true })).expect("outcome");
        let has_top = fs::read_dir(artifacts_dir(&real, &tgt.name))
            .expect("artifacts")
            .filter_map(Result::ok)
            .any(|e| e.file_type().is_ok_and(|t| t.is_file()));
        assert!(!has_top, "artifact dir must hold no receipts");
        let sub = real.join("sub");
        fs::create_dir_all(&sub).expect("sub");
        let raw = real.join("seed.bin");
        fs::write(&raw, b"seed").expect("write");
        let id = input_identity(&real, &sub.join("../seed.bin")).expect("id");
        assert_eq!(id.path, "seed.bin");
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
            let resolved = resolve_path(&sr, Path::new("sub/../seed.bin"));
            assert_eq!(resolved, sr.join("sub/../seed.bin"));
            assert_eq!(record::read(&sj).expect("read").checksum, seal.checksum);
        }
    }

    #[test]
    #[ignore = "builds the sanitizer-instrumented fuzz package and runs deliberate controls"]
    fn encoded_media_invocation_budget_controls() {
        let root = crate::testing::workspace::root();
        let inv = Inventory::load(&root).expect("inv");
        let tgt = inv.target("invocation_control").expect("control");
        let dir = tempdir().expect("dir");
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
        assert_eq!(out.classification, Classification::Completed);
        assert!(json.notes.contains(&max_note));
        #[cfg(unix)]
        {
            let link = dir.path().join("oversized_link");
            std::os::unix::fs::symlink(dir.path().join("oversized"), &link).expect("symlink");
            let (sym_out, sym_json) = replay(&root, &inv, tgt, &link);
            assert_eq!(sym_out.classification, Classification::Completed);
            assert!(sym_json.notes.contains(&max_note));
        }
        assert_eq!(
            write_run("resident", b"kithara-fuzz-resident-growth")
                .0
                .classification,
            Classification::OutOfMemory
        );
        let stalled = dir.path().join("stalled");
        fs::write(&stalled, b"kithara-fuzz-stalled-open").expect("write");
        let (out, rec) = replay(&root, &inv, tgt, &stalled);
        let tdir = root.join(consts::FUZZ_DIR).join("target");
        let opts = process_options(&tgt.policy, &Scope::Replay { input: &stalled });
        for name in [
            "invocation-concurrent-probe.json",
            "outcome-concurrent-probe.json",
        ] {
            let _ = fs::remove_file(receipts.join(name));
        }
        let (w, inv_probe, out_probe) = spawn_probe(&receipts);
        let (text, ok, _) =
            execute(&root, &tdir, &tgt.name, Some(&stalled), &opts, &out.sealed).expect("exec");
        w.join().expect("join");
        let probed = inv_probe.exists() && out_probe.exists();
        let _ = (fs::remove_file(inv_probe), fs::remove_file(out_probe));
        assert!(probed, "concurrent probe files must exist before cleanup");
        assert_eq!(
            (out.classification, classify(&text, ok)),
            (Classification::Timeout, Classification::Timeout)
        );
        assert!(!text.contains("concurrent-probe.json"), "receipt leaked");
        let rdir = Some(receipts.as_path());
        assert!(out.sealed.path.parent() == rdir && out.outcome_path.parent() == rdir);
        let top_json = fs::read_dir(artifacts_dir(&root, &tgt.name))
            .expect("artifacts")
            .filter_map(Result::ok)
            .any(|e| {
                e.file_type().is_ok_and(|t| t.is_file())
                    && e.path().extension().is_some_and(|x| x == "json")
            });
        assert!(
            !top_json,
            "artifacts dir must not contain top-level receipt JSON"
        );
        let sealed = record::read(&out.sealed.path).expect("seal");
        assert!(
            sealed
                .record
                .process_options
                .contains(&format!("-timeout={}", tgt.policy.timeout_secs))
        );
        assert_eq!(
            (rec.invocation_checksum, rec.classification),
            (sealed.checksum, Classification::Timeout)
        );
    }

    #[test]
    #[ignore = "builds the sanitizer-instrumented encoded_media_decode binary and runs seed/budget controls"]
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
        assert_eq!(
            record::admit_replay(&inv, &back.record)
                .expect("admit")
                .name,
            tgt.name
        );
        let broken_seeds = "wav_zero_channels_fmt.wav wav_enormous_data_size.wav adts_truncated_frame.aac mpa_corrupt_frame_header.mp3 flac_truncated_streaminfo.flac mp4_enormous_chunk_offset.m4a";
        for broken in broken_seeds.split_whitespace() {
            let (out, json) = replay(&root, &inv, tgt, &seeds.join(broken));
            assert_eq!(
                (out.classification, json.notes.is_empty()),
                (Classification::Completed, false),
                "{broken}"
            );
        }
        let dir = tempdir().expect("dir");
        let hi = dir.path().join("high_rate.wav");
        fs::write(&hi, wav(960_000, 1, 64)).expect("wav");
        let (go, gj) = replay(&root, &inv, tgt, &hi);
        assert_eq!(go.classification, Classification::Completed);
        assert!(
            gj.notes
                .contains(&"budget_rejected reason=geometry".to_owned())
        );
        let vv = cmd_trimmed(&root, "rustc", &["+nightly", "-vV"]).expect("vV");
        let host = vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .expect("host");
        let bin = root
            .join(consts::FUZZ_DIR)
            .join("target")
            .join(host)
            .join("release/encoded_media_decode");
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
            assert!(
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .any(|l| l.trim() == exp),
                "{tag}"
            );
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
