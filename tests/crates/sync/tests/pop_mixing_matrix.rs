#![forbid(unsafe_code)]
#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::{BTreeSet, HashSet},
    env, fs,
    io::{self, BufRead, BufReader, ErrorKind},
    panic::catch_unwind,
    path::{Path, PathBuf},
    process::Command,
};

use kithara::analysis::BeatGridModel;
use kithara_test_fixtures::{analysis_beat_fixtures::pop_controls, assets};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[path = "pop_mixing/audit.rs"]
mod audit;
#[path = "pop_mixing/backbeat.rs"]
mod backbeat;
#[path = "pop_mixing/capture.rs"]
mod capture;
#[path = "pop_mixing/catalog.rs"]
mod catalog;
#[path = "pop_mixing/compare.rs"]
mod compare;
#[path = "pop_mixing/phase.rs"]
mod phase;
#[path = "pop_mixing/run.rs"]
mod run;
#[path = "pop_mixing/score.rs"]
mod score;
#[path = "pop_mixing/windows.rs"]
mod windows;

const CLASSES: [&str; 5] = ["dance", "backbeat", "halftime", "kickless", "syncopated"];
const ORIGINAL_RECORDINGS: usize = 48;
const MODEL: &str = "beat_this_full_v1";

#[derive(Deserialize, Serialize)]
struct Manifest {
    original_ids: Vec<String>,
    tracks: Vec<Track>,
}

#[derive(Deserialize, Serialize)]
struct Reference {
    bpm: f64,
    beats_per_bar: Option<u16>,
    beats_s: Vec<f64>,
    downbeats_s: Vec<f64>,
    backbeats_s: Vec<f64>,
}

#[derive(Deserialize, Serialize)]
struct Track {
    id: String,
    sha256: String,
    class: String,
    split: String,
    reference: Reference,
    sections: Sections,
    audit: audit::Entry,
}

#[derive(Deserialize, Serialize)]
struct Sections {
    body_start_s: f64,
    outro_start_s: f64,
    first_mix_in_bar: Option<u32>,
    last_mix_out_bar: Option<u32>,
    ambiguous_s: Vec<[f64; 2]>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    from: String,
    to: String,
    mode: String,
    capture_sha256: String,
    sides: Option<[phase::Notes; 2]>,
    listening_id: Option<String>,
    vocal_clashes: Option<u32>,
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn file_digest(path: &Path) -> io::Result<String> {
    let mut input = BufReader::new(fs::File::open(path)?);
    let mut hash = Sha256::new();
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(chunk);
        let size = chunk.len();
        input.consume(size);
    }
}

fn validate(manifest: &Manifest) -> Value {
    let tracks = &manifest.tracks;
    let roster = &manifest.original_ids;
    assert_eq!(roster.len(), ORIGINAL_RECORDINGS, "frozen study cohort");
    let mut original: HashSet<_> = roster.iter().map(String::as_str).collect();
    assert_eq!(original.len(), roster.len(), "duplicate original ID");
    let mut ids = HashSet::new();
    let mut hashes = HashSet::new();
    let mut low = 150.0_f64;
    let mut high = 80.0_f64;
    for track in tracks {
        let id = track.id.parse::<i64>().expect("numeric track ID");
        assert!(id > 0 && id.to_string() == track.id);
        assert!(ids.insert(&track.id) && hashes.insert(&track.sha256));
        run::check_hash(&track.sha256);
        assert!(matches!(track.split.as_str(), "dev" | "heldout"));
        let reference = &track.reference;
        assert!(reference.bpm.is_finite() && reference.bpm > 0.0 && !reference.beats_s.is_empty());
        assert!(
            reference
                .beats_per_bar
                .is_none_or(|n| n > 0 && !reference.downbeats_s.is_empty())
        );
        for markers in [
            &reference.beats_s,
            &reference.downbeats_s,
            &reference.backbeats_s,
        ] {
            assert!(markers.iter().all(|&at| at.is_finite() && at >= 0.0));
            assert!(markers.windows(2).all(|pair| pair[0] < pair[1]));
        }
        let sections = &track.sections;
        assert!(sections.body_start_s >= 0.0 && sections.outro_start_s > sections.body_start_s);
        assert!(sections.ambiguous_s.iter().all(|[a, b]| *a >= 0.0 && a < b));
        if original.remove(track.id.as_str()) {
            assert!(matches!(track.class.as_str(), "techno" | "pop"));
        } else {
            assert!(CLASSES.contains(&track.class.as_str()));
            assert!((80.0..=150.0).contains(&reference.bpm));
            low = low.min(reference.bpm);
            high = high.max(reference.bpm);
        }
    }
    assert!(original.is_empty());
    assert!(low <= 80.0 && high >= 150.0);
    for class in CLASSES {
        let rows: Vec<_> = tracks.iter().filter(|row| row.class == class).collect();
        assert!(rows.len() >= 4);
        for split in ["dev", "heldout"] {
            assert!(rows.iter().any(|row| row.split == split));
        }
    }
    audit::reconcile(roster, tracks)
}

fn analyze(path: &Path) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_kithara-analyze"))
        .args([
            "--symphonia",
            "--jobs",
            "1",
            "--artifacts",
            "waveform,beat,key",
            "--format",
            "json",
        ])
        .arg(path)
        .output()
        .expect("launch analyzer");
    analysis_record(path, &output.stdout, output.status.code())
}

fn analysis_record(path: &Path, stdout: &[u8], exit: Option<i32>) -> Value {
    if exit != Some(0) {
        return json!({"status":"process failure","exit":exit});
    }
    let mut record: Value = serde_json::from_slice(stdout).expect("one analysis record");
    assert_eq!(record["src"], path.to_str().expect("UTF-8 path"));
    let fields = record.as_object_mut().expect("CLI record");
    fields.remove("waveform");
    fields.remove("src");
    fields.remove("error");
    record["exit"] = json!(exit);
    record
}

struct Row<'track> {
    track: &'track Track,
    path: PathBuf,
    grid: Option<catalog::Grid>,
    metrics: Value,
}

fn measure<'a>(root: &Path, track: &'a Track) -> Row<'a> {
    let path = root.join(format!("{}.mp3", track.id));
    let record = match file_digest(&path) {
        Ok(hash) => {
            assert_eq!(hash, track.sha256, "rendition changed");
            let record = analyze(&path);
            if matches!(record["status"].as_str(), Some("complete" | "incomplete")) {
                assert_eq!(record["id"], track.id);
                run::check_analysis(&record, env!("CARGO_PKG_VERSION"));
            }
            record
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            json!({"status":"not run","grid_unavailable":"missing MP3"})
        }
        Err(error) => panic!("cannot read private audio: {}", error.kind()),
    };
    let metrics = score::track(&track.reference, &record);
    let grid = catalog::extract(root, &track.id, &record);
    Row {
        track,
        path,
        grid,
        metrics,
    }
}

fn endpoints(tracks: &[&Track]) -> Option<(usize, usize)> {
    let at = |bpm: f64| {
        tracks.iter().position(|track| {
            CLASSES.contains(&track.class.as_str()) && track.reference.bpm.total_cmp(&bpm).is_eq()
        })
    };
    Some((at(80.0)?, at(150.0)?))
}

fn extremes(tracks: &[&Track]) -> Value {
    let Some((a, b)) = endpoints(tracks) else {
        return json!({"status":"not run","reason":"split lacks 80 or 150 BPM addition"});
    };
    json!({"status":"scheduled","bpm_80":tracks[a].id,"bpm_150":tracks[b].id})
}

fn pairs(tracks: &[&Track]) -> BTreeSet<(usize, usize)> {
    let mut pairs = BTreeSet::new();
    if let Some((a, b)) = endpoints(tracks) {
        pairs.extend([(a, b), (b, a)]);
    }
    for techno in [false, true] {
        let mut indices: Vec<_> = tracks
            .iter()
            .enumerate()
            .filter(|(_, track)| (track.class == "techno") == techno)
            .map(|(index, _)| index)
            .collect();
        pairs.extend(indices.windows(2).map(|p| (p[0], p[1])));
        indices.sort_by(|&a, &b| tracks[a].reference.bpm.total_cmp(&tracks[b].reference.bpm));
        if indices.len() > 1 {
            let first = indices[0];
            let last = indices[indices.len() - 1];
            pairs.extend([(first, last), (last, first)]);
        }
    }
    pairs
}

async fn report(rows: &[Row<'_>], root: &Path) -> Value {
    let mut tracks = Vec::new();
    for row in rows {
        tracks.push(json!({
            "id":row.track.id, "sha256":row.track.sha256, "class":row.track.class,
            "split":row.track.split, "sections":row.track.sections, "metrics":row.metrics,
            "grid_sha256":grid_digest(row),
            "candidate":row.grid.as_ref().is_some_and(|grid| grid.candidate)
        }));
    }
    let (confirmed, rate) = score::confirmations(&tracks);
    let mut transitions = Vec::new();
    let members: Vec<_> = rows.iter().map(|row| row.track).collect();
    for (a, b) in pairs(&members) {
        for manual in [true, false] {
            transitions.push(transition(&rows[a], &rows[b], manual, root).await);
        }
    }
    json!({
        "tracks": tracks, "pairs": transitions, "extreme_pair":extremes(&members),
        "meter_confirmations": confirmed,
        "false_confirmation_rate": rate,
    })
}

fn private_root() -> Option<PathBuf> {
    let Some(directory) = env::var_os("KITHARA_POP_ROOT") else {
        eprintln!(r#"{{"private":"not run","reason":"KITHARA_POP_ROOT absent"}}"#);
        return None;
    };
    let root = PathBuf::from(directory)
        .canonicalize()
        .expect("private root");
    check_private(&root);
    Some(root)
}

fn check_private(root: &Path) {
    for ancestor in root.ancestors() {
        assert!(
            !ancestor.join(".git").try_exists().expect("Git directory"),
            "keep private input and output outside Git"
        );
    }
}

#[kithara::test(native)]
fn private_audit() {
    let Some(root) = private_root() else {
        return;
    };
    let corpus = run::Corpus::read(&root);
    let path = root.join(format!("{}.audit.json", corpus.hash));
    run::write(&path, &corpus.audit);
}

#[ignore = "run: just test run --flash=off --net-backend=none -p kithara-analyze --test pop_mixing_matrix --no-default-features --features beat-nn-full,symphonia --profile stress --run-ignored=only -E 'test(=private_catalog)'"]
#[kithara::test(native, flash(false), timeout(Network))]
fn private_catalog() {
    let Some(path) = env::var_os("KITHARA_POP_DELIVERY") else {
        eprintln!(r#"{{"private_catalog":"not run"}}"#);
        return;
    };
    let root = private_root().expect("private delivery root");
    catalog::stage(&root, Path::new(&path));
}

#[ignore = "run: just test run --flash=off --net-backend=none -p kithara-analyze --test pop_mixing_matrix --no-default-features --features beat-nn-full,symphonia --profile stress --run-ignored=only -E 'test(=private_comparison)'"]
#[kithara::test(native, flash(false), timeout(Network))]
fn private_comparison() {
    let Some(root) = private_root() else {
        return;
    };
    let before = run::name("KITHARA_POP_BEFORE");
    let after = run::name("KITHARA_POP_AFTER");
    let corpus = run::Corpus::read(&root);
    let result = compare::compare(&root, &corpus, &before, &after);
    let path = root.join(format!("{before}.{after}.comparison.json"));
    run::write(&path, &result);
}

#[ignore = "run: just test run --flash=off --net-backend=none -p kithara-analyze --test pop_mixing_matrix --no-default-features --features beat-nn-full,symphonia --profile stress --run-ignored=only -E 'test(=private_baseline)'"]
#[kithara::test(native, tokio, multi_thread, flash(false), timeout(Network))]
async fn private_baseline() {
    let Some(root) = private_root() else {
        return;
    };
    assert!(cfg!(all(
        feature = "beat-nn-full",
        feature = "symphonia",
        not(any(
            feature = "fdk-aac",
            feature = "beat-dsp",
            feature = "beat-nn-small",
            feature = "beat-nn-full-int8",
            feature = "flash",
            feature = "client-wreq"
        ))
    )));
    let split = env::var("KITHARA_POP_SPLIT").expect("explicit split");
    assert!(matches!(split.as_str(), "dev" | "heldout"));
    let name = run::name("KITHARA_POP_REPORT");
    let output = root.join(format!("{name}-{split}.json"));
    assert!(!output.exists(), "immutable report");
    let corpus = run::Corpus::read(&root);
    let analyzer = Path::new(env!("CARGO_BIN_EXE_kithara-analyze"));
    let binary = file_digest(analyzer).expect("analyzer binary");
    let rows: Vec<_> = corpus
        .tracks
        .iter()
        .filter(|t| t.split == split)
        .map(|t| measure(&root, t))
        .collect();
    let mut result = report(&rows, &root).await;
    for row in &rows {
        if row.metrics["status"] != "not run" {
            assert_eq!(
                file_digest(&row.path).expect("analyzed MP3"),
                row.track.sha256
            );
        }
    }
    assert_eq!(file_digest(analyzer).expect("analyzer binary"), binary);
    result["corpus_sha256"] = json!(corpus.hash);
    result["split"] = json!(split);
    result["pin"] = run::pin(env!("CARGO_PKG_VERSION"), &binary);
    run::write(&output, &result);
}

#[kithara::test(native, flash(false), timeout(Heavy))]
fn pop_mixing_matrix_public_controls() {
    for (class, bpm, wav) in pop_controls() {
        let path = wav.path().expect("cached WAV");
        let record = analyze(&path);
        assert!(matches!(
            record["status"].as_str(),
            Some("complete" | "incomplete")
        ));
        assert_eq!(record["decoder_backend"], "symphonia");
        assert_eq!(record["source"]["sample_rate"], 44_100);
        assert_eq!(record["source"]["extent_frames"], 64 * 60 * 44_100 / bpm);
        assert!(record["grid_support"]["clean_spans"].is_array());
        let period = 60.0 / f64::from(bpm);
        let active = if class == "kickless" { 16..48 } else { 0..64 };
        let reference = Reference {
            bpm: f64::from(bpm),
            beats_per_bar: Some(4),
            beats_s: active.clone().map(|i| f64::from(i) * period).collect(),
            downbeats_s: active
                .clone()
                .step_by(4)
                .map(|i| f64::from(i) * period)
                .collect(),
            backbeats_s: active
                .filter(|i| {
                    if class == "halftime" {
                        i % 4 == 2
                    } else {
                        i % 2 == 1
                    }
                })
                .map(|i| f64::from(i) * period)
                .collect(),
        };
        let row = score::track(&reference, &record);
        assert!(
            row["clean_fraction"]
                .as_f64()
                .is_some_and(|x| (0.0..=1.0).contains(&x))
        );
        eprintln!("{class} {row}");
    }
}

#[kithara::test(native)]
fn nonzero_exit_discards_even_a_complete_record() {
    let path = Path::new("control.wav");
    let bytes = serde_json::to_vec(&json!({
        "src":"control.wav", "status":"complete", "grid":control_grid(120)
    }))
    .expect("complete record");
    let reference = control_track("1", "dance", "dev", 120.0).reference;
    for exit in [Some(1), Some(2), None] {
        let record = analysis_record(path, &bytes, exit);
        assert_eq!(record["status"], "process failure");
        assert_eq!(record["exit"], json!(exit));
        assert!(record.get("grid").is_none());
        let metrics = score::track(&reference, &record);
        assert_eq!(metrics["exit"], json!(exit));
        assert!(metrics["bpm"].is_null());
        assert!(metrics["false_confirmation"].is_null());
    }
    let record = analysis_record(path, &bytes, Some(0));
    assert_eq!(record["status"], "complete");
    assert_eq!(record["exit"], 0);
    assert!(record["grid"].is_object());
}

#[kithara::test(native, tokio)]
async fn missing_renditions_preserve_pairs_and_split_denominators() {
    let tracks: Vec<_> = [80.0, 120.0, 150.0]
        .into_iter()
        .enumerate()
        .map(|(index, bpm)| control_track(&index.to_string(), "dance", "heldout", bpm))
        .collect();
    let dir = tempfile::tempdir().expect("empty corpus");
    let rows: Vec<_> = tracks.iter().map(|t| measure(dir.path(), t)).collect();
    let result = report(&rows, dir.path()).await;
    assert_eq!(result["tracks"].as_array().expect("track rows").len(), 3);
    assert!(result["false_confirmation_rate"].is_null());
    assert_eq!(result["extreme_pair"]["status"], "scheduled");
    let pairs = result["pairs"].as_array().expect("pair rows");
    assert_eq!(pairs.len(), 8);
    for pair in pairs {
        assert_eq!(pair["host"]["status"], "not run");
        assert_eq!(pair["pcm"]["status"], "indeterminate");
        assert!(pair["listening_id"].is_null());
        assert!(pair["vocal_clashes"].is_null());
    }
    for mode in ["next", "natural"] {
        let extreme = pairs
            .iter()
            .find(|row| row["mode"] == mode && row["from"] == "0" && row["to"] == "2")
            .expect("80 to 150");
        assert_eq!(extreme["fixed_120_target_ratios"], json!([1.5, 0.8]));
    }
}

fn control_grid(bpm: u32) -> BeatGridModel {
    let period = 60.0 / f64::from(bpm);
    serde_json::from_value(json!({
        "v":1, "state":"final", "model":"synthetic-clock", "rev":1,
        "bpm":bpm, "dur":64.0 * period, "meter":[4,0], "beats":[[0,0.0,period,64]]
    }))
    .expect("control grid")
}

#[kithara::test(native, tokio, multi_thread, flash(false), timeout(Heavy))]
async fn pop_mixing_matrix_asymmetric_queue_controls() {
    let root = tempfile::tempdir().expect("asymmetric controls");
    let slow = assets::pop_wav_dance_80().path().expect("80 BPM");
    let fast = assets::pop_wav_halftime_150().path().expect("150 BPM");
    let first = control_grid(80);
    let second = control_grid(150);
    for manual in [true, false] {
        let observed =
            capture::capture([&slow, &fast], [&first, &second], manual, root.path()).await;
        assert_eq!(observed["status"], "captured", "{observed}");
        verify_master(&observed, root.path());
        let incoming = observed["incoming_first"]["session_frame"]
            .as_i64()
            .expect("incoming PCM");
        let outgoing = observed["outgoing_last"]["session_frame"]
            .as_i64()
            .expect("outgoing PCM");
        assert!(
            incoming < outgoing,
            "both sources must contribute to the overlap"
        );
        assert_eq!(
            observed["advance_reason"],
            if manual { "UserNext" } else { "NaturalEof" }
        );
        assert_eq!(observed["next_frame"].is_number(), manual);
        assert!(observed["overlap_s"].as_f64().expect("overlap") > 0.0);
        assert_eq!(observed["target_speed_ratios"], json!([1.5, 0.8]));
        for (side, expected) in [1.5, 0.8].into_iter().enumerate() {
            let bounds = observed["speed_bounds"][side]
                .as_array()
                .expect("speed bounds");
            assert_eq!(bounds.len(), 2);
            for bound in bounds {
                let speed = bound.as_f64().expect("speed");
                assert!((speed - expected).abs() < 1e-4, "{observed}");
            }
        }
        eprintln!("{observed}");
    }
}

#[kithara::test(native, tokio, multi_thread, flash(false), timeout(Heavy))]
async fn pop_mixing_matrix_unity_capture_keeps_sampled_positions_out_of_skip_metrics() {
    let root = tempfile::tempdir().expect("unity controls");
    let path = assets::pop_wav_dance_120().path().expect("120 BPM");
    let grid = control_grid(120);
    let observed = capture::capture([&path, &path], [&grid, &grid], true, root.path()).await;
    assert_eq!(observed["status"], "captured", "{observed}");
    verify_master(&observed, root.path());
    assert_eq!(observed["phase"]["status"], "isolated", "{observed}");
    assert_eq!(observed["target_speed_ratios"], json!([1.0, 1.0]));
    assert!(observed["incoming_first"]["media_s"].is_number());
    assert!(observed["outgoing_last"]["media_s"].is_number());
    assert!(observed["skipped_intro_s"].is_null());
    assert!(observed["skipped_outro_s"].is_null());
    assert_eq!(
        observed["skipped_audio_unavailable"],
        "consumed marks describe block boundaries"
    );
}

fn control_corpus() -> Manifest {
    let original_ids: Vec<_> = (1..=ORIGINAL_RECORDINGS).map(|id| id.to_string()).collect();
    let mut tracks: Vec<_> = original_ids
        .iter()
        .zip(["pop", "techno"].into_iter().cycle())
        .map(|(id, class)| control_track(id, class, "dev", 120.0))
        .collect();
    for class in CLASSES {
        for (split, bpm) in [
            ("dev", 80.0),
            ("dev", 100.0),
            ("dev", 120.0),
            ("heldout", 150.0),
        ] {
            let id = (tracks.len() + 1).to_string();
            tracks.push(control_track(&id, class, split, bpm));
        }
    }
    Manifest {
        original_ids,
        tracks,
    }
}

#[kithara::test]
fn reconciliation_uses_frozen_id_order_and_listening_labels() {
    let mut manifest = control_corpus();
    manifest.tracks[0].class = "techno".into();
    manifest.original_ids.rotate_left(1);
    manifest.tracks.reverse();
    let audit = validate(&manifest);
    let rows = audit["legacy"].as_array().expect("reconciled");
    assert_eq!(rows.len(), manifest.original_ids.len());
    for (index, (id, row)) in manifest.original_ids.iter().zip(rows).enumerate() {
        let track = manifest
            .tracks
            .iter()
            .find(|t| t.id == *id)
            .expect("original");
        assert_eq!(row["position"], index + 1);
        assert_eq!(row["id"], track.id);
        assert_eq!(row["class"], track.class);
    }
    let count = |class: &str| manifest.tracks.iter().filter(|t| t.class == class).count();
    assert_eq!(audit["techno_count"], count("techno"));
    assert_eq!(audit["legacy_pop_count"], count("pop"));
    let additions = audit["additions"].as_array().expect("additions");
    assert_eq!(additions.len() + rows.len(), manifest.tracks.len());
    assert!(
        additions
            .iter()
            .all(|row| CLASSES.iter().any(|class| row["class"] == *class))
    );
}

#[kithara::test]
fn frozen_roster_and_enrichment_require_disjoint_complete_membership() {
    let rejects = |change: fn(&mut Manifest)| {
        let mut manifest = control_corpus();
        change(&mut manifest);
        assert!(catch_unwind(|| validate(&manifest)).is_err());
    };
    rejects(|m| {
        m.original_ids.remove(0);
    });
    rejects(|m| m.original_ids[0] = m.original_ids[1].clone());
    rejects(|m| m.original_ids[0] = m.tracks.last().expect("addition").id.clone());
    rejects(|m| {
        m.tracks.remove(0);
    });
    rejects(|m| {
        for track in m.tracks.iter_mut().filter(|t| t.class == "dance") {
            track.split = "dev".into();
        }
    });
    rejects(|m| m.tracks[0].sha256 = m.tracks[1].sha256.clone());
}

fn control_track(id: &str, class: &str, split: &str, bpm: f64) -> Track {
    Track {
        audit: audit::control(id, class, split),
        id: id.into(),
        sha256: digest(id.as_bytes()),
        class: class.into(),
        split: split.into(),
        reference: Reference {
            bpm,
            beats_per_bar: Some(4),
            beats_s: vec![0.0],
            downbeats_s: vec![0.0],
            backbeats_s: vec![0.5],
        },
        sections: Sections {
            body_start_s: 4.0,
            outro_start_s: 24.0,
            first_mix_in_bar: None,
            last_mix_out_bar: None,
            ambiguous_s: vec![],
        },
    }
}

fn grid_digest<'a>(row: &'a Row<'_>) -> Option<&'a str> {
    row.grid.as_ref().map(|grid| grid.hash.as_str())
}

async fn transition(a: &Row<'_>, b: &Row<'_>, manual: bool, root: &Path) -> Value {
    let mode = if manual { "next" } else { "natural" };
    let observed = if let (Some(left), Some(right)) = (&a.grid, &b.grid) {
        capture::capture(
            [&a.path, &b.path],
            [&left.model, &right.model],
            manual,
            root,
        )
        .await
    } else {
        json!({"status":"not run","reason":"missing audio or complete final grid"})
    };
    let grid_hashes = [a, b].map(grid_digest);
    let mut pair = json!({
        "from": a.track.id, "to": b.track.id, "mode": mode,
        "audio_sha256": [a.track.sha256, b.track.sha256],
        "grid_sha256": grid_hashes,
        "host": observed,
        "fixed_120_target_ratios": [120.0 / a.track.reference.bpm, 120.0 / b.track.reference.bpm],
        "auto_native_ride": "not run",
    });
    pair["capture_sha256"] = json!(capture_id(&pair));
    clear_evidence(&mut pair);
    pair
}

fn clear_evidence(pair: &mut Value) {
    pair["pcm"] = windows::score(&[]);
    pair["listening_id"] = Value::Null;
    pair["vocal_clashes"] = Value::Null;
}

fn capture_id(pair: &Value) -> String {
    let fields = ["from", "to", "mode", "audio_sha256", "grid_sha256", "host"];
    let binding = fields.map(|field| &pair[field]);
    digest(&serde_json::to_vec(&binding).expect("pair binding"))
}

fn verify_master(host: &Value, root: &Path) {
    assert_eq!(host["status"], "captured");
    assert_eq!(host["sample_rate"], 48_000);
    assert_eq!(host["channels"], 2);
    assert_eq!(host["target_bpm"], 120.0);
    let frames = host["frames"].as_u64().expect("Master frames");
    let outgoing = host["start_frames"][0].as_u64().expect("outgoing start");
    let incoming = host["start_frames"][1].as_u64().expect("incoming start");
    let end = host["outgoing_end_frame"].as_u64().expect("outgoing end");
    assert!(outgoing < incoming && incoming < end && end <= frames);
    let hash = host["pcm_sha256"].as_str().expect("PCM digest");
    assert!(hash.len() == 64 && hash.bytes().all(|c| c.is_ascii_hexdigit()));
    let pcm = root.join(format!("{hash}.f32le"));
    let expected = frames.checked_mul(8).expect("stereo float byte count");
    assert_eq!(
        fs::metadata(&pcm).expect("original capture").len(),
        expected
    );
    assert_eq!(file_digest(&pcm).expect("original capture"), hash);
}

fn attach(report: &mut Value, mut receipts: Vec<Receipt>, root: &Path) {
    let mut pairs = report["pairs"].take();
    for pair in pairs.as_array_mut().expect("pair rows") {
        let Some(index) = receipts
            .iter()
            .position(|r| pair["from"] == r.from && pair["to"] == r.to && pair["mode"] == r.mode)
        else {
            clear_evidence(pair);
            continue;
        };
        let receipt = receipts.swap_remove(index);
        let host = &pair["host"];
        assert_eq!(pair["capture_sha256"], capture_id(pair));
        assert_eq!(pair["capture_sha256"], receipt.capture_sha256);
        verify_master(host, root);
        assert!(
            receipt
                .listening_id
                .as_ref()
                .is_none_or(|id| !id.trim().is_empty())
        );
        assert!(receipt.vocal_clashes.is_none() || receipt.listening_id.is_some());
        let windows = receipt
            .sides
            .as_ref()
            .map_or_else(Vec::new, |notes| phase::measure(root, host, notes));
        let tracks = report["tracks"].as_array().expect("measured tracks");
        let sources = [&receipt.from, &receipt.to].map(|id| {
            let track = tracks
                .iter()
                .find(|row| row["id"] == id.as_str())
                .expect("measured pair member");
            &track["metrics"]["source"]
        });
        windows::check_sources(&windows, sources);
        windows::check_coverage(&windows, capture::RATE, &phase::overlap(host));
        pair["pcm"] = windows::score(&windows);
        pair["pcm"]["annotations"] = json!(receipt.sides);
        pair["listening_id"] = json!(receipt.listening_id);
        pair["vocal_clashes"] = json!(receipt.vocal_clashes);
    }
    assert!(receipts.is_empty(), "unmatched or duplicate evidence");
    report["pairs"] = pairs;
}

#[ignore = "run: just test run --flash=off --net-backend=none -p kithara-analyze --test pop_mixing_matrix --no-default-features --features beat-nn-full,symphonia --profile stress --run-ignored=only -E 'test(=independent_receipts)'"]
#[kithara::test(native, flash(false), timeout(Network))]
fn independent_receipts() {
    let Some(path) = env::var_os("KITHARA_POP_RECEIPTS") else {
        eprintln!(r#"{{"independent_receipts":"not run"}}"#);
        return;
    };
    let source = PathBuf::from(env::var_os("KITHARA_POP_BASELINE").expect("baseline path"))
        .canonicalize()
        .expect("private baseline");
    let root = source.parent().expect("baseline directory");
    check_private(root);
    let bytes = fs::read(&source).expect("immutable baseline");
    let mut baseline: Value = serde_json::from_slice(&bytes).expect("baseline");
    assert_eq!(baseline["corpus_sha256"], run::Corpus::read(root).hash);
    assert!(score_file(&mut baseline, root, Path::new(&path)) > 0);
    baseline["baseline_sha256"] = json!(digest(&bytes));
    run::write(&source.with_extension("scored.json"), &baseline);
}

fn score_file(baseline: &mut Value, root: &Path, path: &Path) -> usize {
    let bytes = fs::read(path).expect("private receipts");
    let receipts: Vec<Receipt> = serde_json::from_slice(&bytes).expect("receipt array");
    let count = receipts.len();
    attach(baseline, receipts, root);
    baseline["receipts_sha256"] = json!(digest(&bytes));
    baseline["receipt_count"] = json!(count);
    count
}

#[kithara::test(native, flash(false), timeout(Long))]
fn independent_evidence_binds_to_the_recorded_master() {
    let dir = tempfile::tempdir().expect("PCM directory");
    let audio = vec![0_u8; 480_000 * 8];
    let hash = digest(&audio);
    let path = dir.path().join(format!("{hash}.f32le"));
    fs::write(&path, audio).expect("PCM");
    let source = json!({"sample_rate":48000, "media_origin_s":0.0, "extent_frames":1440000});
    let mut baseline = json!({"tracks":[
        {"id":"a", "metrics":{"source":source}},
        {"id":"b", "metrics":{"source":source}}
    ], "pairs":[{
        "from":"a", "to":"b", "mode":"next",
        "audio_sha256":[digest(b"a"),digest(b"b")],
        "grid_sha256":[digest(b"grid-a"),digest(b"grid-b")],
        "host":{"status":"captured", "sample_rate":48000, "pcm_sha256":hash,
            "frames":480000, "channels":2, "target_bpm":120.0,
            "start_frames":[0,96000], "outgoing_end_frame":480000}
    }, {
        "from":"a", "to":"b", "mode":"natural",
        "pcm":{"status":"passed"}, "listening_id":"prior", "vocal_clashes":0
    }]});
    let key = capture_id(&baseline["pairs"][0]);
    baseline["pairs"][0]["capture_sha256"] = json!(key);
    let receipt = || {
        let attacks: Vec<_> = (4..20).map(|beat| [beat * 24000, beat * 24000]).collect();
        let side = json!({"profile":"Backbeat","provenance":"control","attacks":attacks});
        Receipt {
            from: "a".into(),
            to: "b".into(),
            mode: "next".into(),
            capture_sha256: key.clone(),
            sides: Some(serde_json::from_value(json!([side, side])).expect("annotations")),
            listening_id: Some("audit".into()),
            vocal_clashes: Some(0),
        }
    };
    let mut forged = json!(receipt());
    forged["windows"] = json!([{"oracle":{"verdict":"Passed","offsets":vec![96;16]}}]);
    assert!(serde_json::from_value::<Receipt>(forged).is_err());
    let evidence = dir.path().join("control.receipts.json");
    run::write(&evidence, &json!([receipt()]));
    assert_eq!(score_file(&mut baseline, dir.path(), &evidence), 1);
    assert_eq!(baseline["receipt_count"], 1);
    assert_eq!(
        baseline["receipts_sha256"],
        file_digest(&evidence).expect("receipts")
    );
    let pair = &baseline["pairs"][0];
    assert_eq!(pair["pcm"]["status"], "indeterminate");
    assert!(pair["pcm"]["aggregate"]["mutual_abs_p95_ms"].is_null());
    assert_eq!(pair["listening_id"], "audit");
    assert_eq!(pair["vocal_clashes"], 0);
    let omitted = &baseline["pairs"][1];
    assert_eq!(omitted["pcm"], windows::score(&[]));
    assert!(omitted["listening_id"].is_null());
    assert!(omitted["vocal_clashes"].is_null());
    let rejects = |mut changed: Value, evidence: Vec<Receipt>| {
        let root = dir.path();
        assert!(
            catch_unwind(move || {
                attach(&mut changed, evidence, root);
            })
            .is_err()
        );
    };
    let mut changed = baseline.clone();
    changed["pairs"][0]["host"]["start_frames"][1] = json!(95_999);
    rejects(changed, vec![receipt()]);
    rejects(baseline.clone(), vec![receipt(), receipt()]);
    let mut unbound = receipt();
    unbound.capture_sha256 = digest(b"another pair");
    rejects(baseline.clone(), vec![unbound]);
    let mut missing_audit = receipt();
    missing_audit.listening_id = None;
    rejects(baseline.clone(), vec![missing_audit]);
    let mut listening_only = receipt();
    listening_only.sides = None;
    let mut rescored = baseline.clone();
    attach(&mut rescored, vec![listening_only], dir.path());
    assert_eq!(rescored["pairs"][0]["pcm"]["status"], "indeterminate");
    assert_eq!(rescored["pairs"][0]["listening_id"], "audit");
    let mut disjoint = pair["host"].clone();
    disjoint["outgoing_end_frame"] = json!(96_000);
    assert!(catch_unwind(|| verify_master(&disjoint, dir.path())).is_err());
    let mut short = pair["host"].clone();
    let hash = digest(&[0_u8; 8]);
    fs::write(dir.path().join(format!("{hash}.f32le")), [0_u8; 8]).expect("short PCM");
    short["pcm_sha256"] = json!(hash);
    assert!(catch_unwind(|| verify_master(&short, dir.path())).is_err());
    fs::write(path, vec![1_u8; 480_000 * 8]).expect("replace test PCM");
    rejects(baseline, vec![receipt()]);
}
