#![forbid(unsafe_code)]
#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::{BTreeSet, HashSet},
    env, fs,
    io::{ErrorKind, Write},
    panic::catch_unwind,
    path::{Path, PathBuf},
    process::Command,
};

use kithara::analysis::BeatGridModel;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[path = "pop_mixing/capture.rs"]
mod capture;
#[path = "pop_mixing/controls.rs"]
mod controls;
#[path = "pop_mixing/score.rs"]
mod score;
#[path = "pop_mixing/windows.rs"]
mod windows;

const CLASSES: [&str; 5] = ["dance", "backbeat", "halftime", "kickless", "syncopated"];
const LEGACY: &str =
    include_str!("../../../../apple/Examples/KitharaDemo/Resources/MixPlaylist/playlist.json");
const MODEL: &str = "beat_this_full_v1";

#[derive(Deserialize)]
struct Reference {
    bpm: f64,
    beats_per_bar: Option<u16>,
    beats_s: Vec<f64>,
    downbeats_s: Vec<f64>,
    backbeats_s: Vec<f64>,
}

#[derive(Deserialize)]
struct Track {
    id: String,
    sha256: String,
    class: String,
    split: String,
    reference: Reference,
    sections: Sections,
}

#[derive(Deserialize, Serialize)]
struct Sections {
    body_start_s: f64,
    outro_start_s: f64,
    first_mix_in_bar: Option<u32>,
    last_mix_out_bar: Option<u32>,
    ambiguous_s: Vec<[f64; 2]>,
}

#[derive(Deserialize)]
struct Receipt {
    from: String,
    to: String,
    mode: String,
    capture_sha256: String,
    windows: Vec<windows::Window>,
    listening_id: Option<String>,
    vocal_clashes: Option<u32>,
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn validate(tracks: &[Track]) {
    let playlist: Value = serde_json::from_str(LEGACY).expect("legacy demo");
    let mut legacy: HashSet<_> = playlist["tracks"]
        .as_array()
        .expect("tracks")
        .iter()
        .map(|row| row["id"].as_str().expect("legacy id"))
        .collect();
    assert_eq!(legacy.len(), 48);
    let mut ids = HashSet::new();
    let mut hashes = HashSet::new();
    let mut low = 150.0_f64;
    let mut high = 80.0_f64;
    for track in tracks {
        assert!(!track.id.is_empty() && track.id.bytes().all(|c| c.is_ascii_digit()));
        assert!(ids.insert(&track.id) && hashes.insert(&track.sha256));
        assert_eq!(track.sha256.len(), 64);
        assert!(
            track
                .sha256
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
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
        if legacy.remove(track.id.as_str()) {
            assert!(matches!(track.class.as_str(), "techno" | "pop"));
        } else {
            assert!(CLASSES.contains(&track.class.as_str()));
            assert!((80.0..=150.0).contains(&reference.bpm));
            low = low.min(reference.bpm);
            high = high.max(reference.bpm);
        }
    }
    assert!(legacy.is_empty());
    assert!(low <= 80.0 && high >= 150.0);
    for class in CLASSES {
        let rows: Vec<_> = tracks.iter().filter(|row| row.class == class).collect();
        assert!(rows.len() >= 4);
        for split in ["dev", "heldout"] {
            assert!(rows.iter().any(|row| row.split == split));
        }
    }
}

fn analyze(path: &Path) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_kithara-analyze"))
        .args([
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
    model: Option<BeatGridModel>,
    metrics: Value,
}

fn measure<'a>(root: &Path, track: &'a Track) -> Row<'a> {
    let path = root.join(format!("{}.mp3", track.id));
    let record = match fs::read(&path) {
        Ok(bytes) => {
            assert_eq!(digest(&bytes), track.sha256, "rendition changed");
            let record = analyze(&path);
            if matches!(record["status"].as_str(), Some("complete" | "incomplete")) {
                assert_eq!(record["decoder_backend"], "symphonia");
                let fingerprint = record["fingerprint"]["beat"]
                    .as_str()
                    .expect("beat fingerprint");
                assert_eq!(fingerprint.split(':').next(), Some(MODEL));
            }
            record
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            json!({"status":"not run","grid_unavailable":"missing MP3"})
        }
        Err(error) => panic!("cannot read private audio: {}", error.kind()),
    };
    let metrics = score::track(&track.reference, &record);
    let model = if record["status"] == "complete" && record["grid"]["state"] == "final" {
        serde_json::from_value(record["grid"].clone()).expect("validated final grid")
    } else {
        None
    };
    Row {
        track,
        path,
        metrics,
        model,
    }
}

fn pairs(rows: &[Row<'_>]) -> BTreeSet<(usize, usize)> {
    let mut pairs = BTreeSet::new();
    for techno in [false, true] {
        let mut indices: Vec<_> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| (row.track.class == "techno") == techno)
            .map(|(index, _)| index)
            .collect();
        pairs.extend(indices.windows(2).map(|p| (p[0], p[1])));
        indices.sort_by(|&a, &b| {
            rows[a]
                .track
                .reference
                .bpm
                .total_cmp(&rows[b].track.reference.bpm)
        });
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
    let mut confirmed = 0_u32;
    let mut false_confirmations = 0_u32;
    for row in rows {
        if let Some(wrong) = row.metrics["false_confirmation"].as_bool() {
            confirmed += 1;
            false_confirmations += u32::from(wrong);
        }
        tracks.push(json!({
            "id":row.track.id, "sha256":row.track.sha256, "class":row.track.class,
            "split":row.track.split, "sections":row.track.sections, "metrics":row.metrics
        }));
    }
    let mut transitions = Vec::new();
    for (a, b) in pairs(rows) {
        for manual in [true, false] {
            transitions.push(transition(&rows[a], &rows[b], manual, root).await);
        }
    }
    json!({
        "tracks": tracks, "pairs": transitions,
        "meter_confirmations": confirmed,
        "false_confirmation_rate": (confirmed > 0).then(|| f64::from(false_confirmations) / f64::from(confirmed)),
    })
}

#[kithara::test(native, tokio, multi_thread, flash(false), timeout(Network))]
async fn private_baseline() {
    let Some(directory) = env::var_os("KITHARA_POP_ROOT") else {
        eprintln!(r#"{{"private":"not run","reason":"KITHARA_POP_ROOT absent"}}"#);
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
    let root = PathBuf::from(directory)
        .canonicalize()
        .expect("private root");
    let split = env::var("KITHARA_POP_SPLIT").expect("explicit split");
    assert!(matches!(split.as_str(), "dev" | "heldout"));
    let name = env::var("KITHARA_POP_REPORT").expect("new report name");
    assert!(!name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
    let output = root.join(format!("{name}-{split}.json"));
    assert!(!output.exists(), "immutable report");
    let bytes = fs::read(root.join("corpus.json")).expect("private manifest");
    let tracks: Vec<Track> = serde_json::from_slice(&bytes).expect("annotations");
    validate(&tracks);
    let rows: Vec<_> = tracks
        .iter()
        .filter(|t| t.split == split)
        .map(|t| measure(&root, t))
        .collect();
    let mut result = report(&rows, &root).await;
    result["corpus_sha256"] = json!(digest(&bytes));
    result["split"] = json!(split);
    result["pin"] = json!({
        "model":MODEL, "features":["beat-nn-full","symphonia"], "backend":"BeatThis",
        "decoder_backend":"symphonia",
        "tool_version":env!("CARGO_PKG_VERSION"), "artifacts":["waveform","beat","key"]
    });
    let mut file = fs::File::create_new(output).expect("immutable report");
    file.write_all(&serde_json::to_vec_pretty(&result).expect("report"))
        .expect("private output");
}

#[kithara::test(native, flash(false), timeout(Heavy))]
fn public_controls() {
    let root = tempfile::tempdir().expect("controls directory");
    for (class, bpm) in CLASSES.into_iter().zip([80, 120, 150, 100, 125]) {
        let path = root.path().join(format!("{class}.wav"));
        fs::write(&path, controls::wav(class, bpm)).expect("control");
        let record = analyze(&path);
        assert!(matches!(
            record["status"].as_str(),
            Some("complete" | "incomplete")
        ));
        assert_eq!(record["decoder_backend"], "symphonia");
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
async fn asymmetric_queue_controls() {
    let root = tempfile::tempdir().expect("asymmetric controls");
    let slow = root.path().join("slow.wav");
    let fast = root.path().join("fast.wav");
    fs::write(&slow, controls::wav("dance", 80)).expect("80 BPM");
    fs::write(&fast, controls::wav("halftime", 150)).expect("150 BPM");
    let first = control_grid(80);
    let second = control_grid(150);
    for manual in [true, false] {
        let observed =
            capture::capture([&slow, &fast], [&first, &second], manual, root.path()).await;
        assert_eq!(observed["status"], "captured", "{observed}");
        verify_master(&observed, root.path());
        assert_eq!(observed["decoder_backend"], "symphonia");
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
async fn unity_capture_keeps_sampled_positions_out_of_skip_metrics() {
    let root = tempfile::tempdir().expect("unity controls");
    let path = root.path().join("unity.wav");
    fs::write(&path, controls::wav("dance", 120)).expect("120 BPM");
    let grid = control_grid(120);
    let observed = capture::capture([&path, &path], [&grid, &grid], true, root.path()).await;
    assert_eq!(observed["status"], "captured", "{observed}");
    verify_master(&observed, root.path());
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

#[kithara::test]
fn legacy_and_enrichment_form_a_disjoint_partition() {
    let source: Value = serde_json::from_str(LEGACY).expect("legacy");
    let mut tracks = Vec::new();
    for (index, row) in source["tracks"]
        .as_array()
        .expect("tracks")
        .iter()
        .enumerate()
    {
        let class = if [2, 3, 4, 5, 6, 11, 12, 14, 18, 19, 27, 29, 35].contains(&(index + 1)) {
            "techno"
        } else {
            "pop"
        };
        tracks.push(control_track(
            row["id"].as_str().expect("id"),
            class,
            "dev",
            120.0,
        ));
    }
    for (index, class) in CLASSES.iter().enumerate() {
        for (slot, bpm) in [80.0, 100.0, 120.0, 150.0].into_iter().enumerate() {
            let id = (index * 4 + slot).to_string();
            let split = if slot == 3 { "heldout" } else { "dev" };
            tracks.push(control_track(&id, class, split, bpm));
        }
    }
    validate(&tracks);
    assert_eq!(
        tracks.iter().filter(|row| row.class == "techno").count(),
        13
    );
    assert_eq!(tracks.iter().filter(|row| row.class == "pop").count(), 35);
    assert!(catch_unwind(|| validate(&tracks[1..])).is_err());
    tracks[51].split = "dev".into();
    assert!(catch_unwind(|| validate(&tracks)).is_err());
    tracks[51].split = "heldout".into();
    tracks[51].sha256 = tracks[48].sha256.clone();
    assert!(catch_unwind(|| validate(&tracks)).is_err());
}

fn control_track(id: &str, class: &str, split: &str, bpm: f64) -> Track {
    Track {
        id: id.into(),
        sha256: digest(id.as_bytes()),
        class: class.into(),
        split: split.into(),
        reference: Reference {
            bpm,
            beats_per_bar: Some(4),
            beats_s: vec![0.0],
            downbeats_s: vec![0.0],
            backbeats_s: Vec::new(),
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

async fn transition(a: &Row<'_>, b: &Row<'_>, manual: bool, root: &Path) -> Value {
    let mode = if manual { "next" } else { "natural" };
    let observed = if let (Some(left), Some(right)) = (&a.model, &b.model) {
        capture::capture([&a.path, &b.path], [left, right], manual, root).await
    } else {
        json!({"status":"not run","reason":"missing audio or complete final grid"})
    };
    let grid_hashes = [a, b].map(|row| {
        row.model
            .as_ref()
            .map(|model| digest(&serde_json::to_vec(model).expect("grid")))
    });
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
    let pcm = fs::read(root.join(format!("{hash}.f32le"))).expect("original capture");
    let expected = frames.checked_mul(8).expect("stereo float byte count");
    assert_eq!(u64::try_from(pcm.len()).expect("PCM byte count"), expected);
    assert_eq!(digest(&pcm), hash);
}

fn attach(report: &mut Value, mut receipts: Vec<Receipt>, root: &Path) {
    for receipt in receipts
        .iter()
        .filter(|receipt| !receipt.windows.is_empty())
    {
        let tracks = report["tracks"].as_array().expect("measured tracks");
        let sources = [&receipt.from, &receipt.to].map(|id| {
            let track = tracks
                .iter()
                .find(|row| row["id"] == id.as_str())
                .expect("measured pair member");
            &track["metrics"]["source"]
        });
        windows::check_sources(&receipt.windows, sources);
    }
    for pair in report["pairs"].as_array_mut().expect("pair rows") {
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
        let rate = u32::try_from(host["sample_rate"].as_u64().expect("sample rate")).expect("rate");
        let first = host["start_frames"][1].as_i64().expect("incoming start");
        let end = host["outgoing_end_frame"].as_i64().expect("outgoing end");
        windows::check_coverage(&receipt.windows, rate, first..end);
        pair["pcm"] = windows::score(&receipt.windows);
        pair["listening_id"] = json!(receipt.listening_id);
        pair["vocal_clashes"] = json!(receipt.vocal_clashes);
    }
    assert!(receipts.is_empty(), "unmatched or duplicate evidence");
}

#[kithara::test(native, flash(false), timeout(Network))]
fn independent_receipts() {
    let Some(path) = env::var_os("KITHARA_POP_RECEIPTS") else {
        eprintln!(r#"{{"independent_receipts":"not run"}}"#);
        return;
    };
    let source = PathBuf::from(env::var_os("KITHARA_POP_BASELINE").expect("baseline path"));
    let root = source.parent().expect("baseline directory");
    let bytes = fs::read(&source).expect("immutable baseline");
    let mut baseline: Value = serde_json::from_slice(&bytes).expect("baseline");
    assert_eq!(
        baseline["corpus_sha256"],
        digest(&fs::read(root.join("corpus.json")).expect("corpus"))
    );
    let receipts: Vec<Receipt> =
        serde_json::from_slice(&fs::read(path).expect("receipts")).expect("receipt array");
    assert!(!receipts.is_empty());
    attach(&mut baseline, receipts, root);
    baseline["baseline_sha256"] = json!(digest(&bytes));
    let mut output =
        fs::File::create_new(source.with_extension("scored.json")).expect("new scored report");
    output
        .write_all(&serde_json::to_vec_pretty(&baseline).expect("scored report"))
        .expect("private output");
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
        let notes: Vec<_> = (4..20)
            .map(|beat| {
                json!({
                    "host":beat*24000, "source":beat*24000, "consumed":beat*24000
                })
            })
            .collect();
        let side = json!({
            "profile":"Backbeat", "annotations":notes, "offsets":vec![384;16],
            "candidates":(4..20).map(|beat| beat*24000+384).collect::<Vec<_>>(),
            "inverted":[], "p95":384
        });
        Receipt {
            from: "a".into(),
            to: "b".into(),
            mode: "next".into(),
            capture_sha256: key.clone(),
            windows: vec![windows::Window {
                sample_rate: 48_000,
                oracle: json!({
                    "frames":{"start":96000, "end":480000}, "verdict":"Failed",
                    "sides":[side,side], "mutual":vec![0;16], "mutual_p95":0,
                    "min_kick_correlation":null, "min_kick_host_correlation":null
                }),
            }],
            listening_id: Some("audit".into()),
            vocal_clashes: Some(0),
        }
    };
    attach(&mut baseline, vec![receipt()], dir.path());
    let pair = &baseline["pairs"][0];
    assert_eq!(pair["pcm"]["status"], "failed");
    assert_eq!(pair["pcm"]["aggregate"]["mutual_abs_p95_ms"], 0.0);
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
    let mut impossible = receipt();
    impossible.windows[0].oracle["sides"][0]["annotations"][15]["source"] = json!(2_880_000);
    rejects(baseline.clone(), vec![impossible]);
    let mut shifted = receipt();
    shifted.windows[0].oracle["frames"]["start"] = json!(0);
    rejects(baseline.clone(), vec![shifted]);
    let mut missing_audit = receipt();
    missing_audit.listening_id = None;
    rejects(baseline.clone(), vec![missing_audit]);
    let mut listening_only = receipt();
    listening_only.windows.clear();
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
