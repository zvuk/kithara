use std::{env, fs, io::Write, path::Path};

use serde_json::{Value, json};
use tempfile::NamedTempFile;

use super::{
    MODEL, Manifest, Track, capture_id, catalog, digest, extremes, pairs, score, validate, windows,
};

pub(super) const SPLITS: [&str; 2] = ["dev", "heldout"];

pub(super) struct Corpus {
    pub(super) tracks: Vec<Track>,
    pub(super) hash: String,
    pub(super) audit: Value,
}

impl Corpus {
    pub(super) fn read(root: &Path) -> Self {
        let bytes = fs::read(root.join("corpus.json")).expect("private manifest");
        let manifest: Manifest = serde_json::from_slice(&bytes).expect("annotations");
        let hash = digest(&bytes);
        let mut audit = validate(&manifest);
        audit["corpus_sha256"] = json!(hash);
        Self {
            tracks: manifest.tracks,
            hash,
            audit,
        }
    }

    pub(super) fn reports(&self, root: &Path, name: &str) -> [Value; 2] {
        let reports = SPLITS.map(|split| {
            let path = root.join(format!("{name}-{split}.json"));
            let bytes = fs::read(path).expect("both diagnostic splits");
            let mut report: Value = serde_json::from_slice(&bytes).expect("raw report");
            assert_eq!(report["corpus_sha256"], self.hash);
            assert_eq!(report["split"], split);
            let members: Vec<_> = self.tracks.iter().filter(|t| t.split == split).collect();
            check_report(root, &report, &members);
            report["baseline_sha256"] = json!(digest(&bytes));
            report
        });
        assert_eq!(reports[0]["pin"], reports[1]["pin"], "split pin mismatch");
        let mut fingerprints = reports
            .iter()
            .flat_map(|report| report["tracks"].as_array().expect("tracks"))
            .filter_map(|row| row["metrics"]["fingerprint"].as_object());
        if let Some(first) = fingerprints.next() {
            assert!(
                fingerprints.all(|current| current == first),
                "settings changed"
            );
        }
        reports
    }
}

pub(super) fn name(variable: &str) -> String {
    let name = env::var(variable).expect("private run name");
    assert!(!name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'));
    name
}

pub(super) fn write(path: &Path, value: &Value) {
    write_bytes(
        path,
        &serde_json::to_vec_pretty(value).expect("report JSON"),
    );
}

pub(super) fn write_bytes(path: &Path, bytes: &[u8]) {
    let mut file = NamedTempFile::new_in(path.parent().expect("directory")).expect("report");
    file.write_all(bytes).expect("private output");
    file.persist_noclobber(path).expect("immutable report");
}

pub(super) fn check_hash(hash: &str) {
    assert_eq!(hash.len(), 64);
    assert!(
        hash.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

pub(super) fn pin(version: &str, binary: &str) -> Value {
    assert!(!version.trim().is_empty());
    check_hash(binary);
    json!({
        "model":MODEL, "features":["beat-nn-full","symphonia"], "backend":"BeatThis",
        "decoder_backend":"symphonia", "analyzer_sha256":binary,
        "tool_version":version, "artifacts":["waveform","beat","key"]
    })
}

pub(super) fn check_analysis(record: &Value, version: &str) {
    assert_eq!(record["exit"], 0);
    assert_eq!(record["decoder_backend"], "symphonia");
    assert_eq!(record["tool_version"], version);
    let fingerprints = &record["fingerprint"];
    for field in ["beat", "waveform", "key"] {
        assert!(fingerprints[field].as_str().is_some_and(|s| !s.is_empty()));
    }
    let beat = fingerprints["beat"].as_str().expect("beat fingerprint");
    let (model, tag) = beat.split_once(':').expect("model and settings");
    assert_eq!(model, MODEL);
    assert!(!tag.is_empty());
}

fn check_track(row: &Value, track: &Track, version: &str) {
    assert_eq!(row["id"], track.id);
    assert_eq!(row["sha256"], track.sha256);
    assert_eq!(row["split"], track.split);
    assert_eq!(row["class"], track.class);
    assert_eq!(row["sections"], json!(track.sections));
    let metrics = &row["metrics"];
    match metrics["status"].as_str() {
        Some("complete" | "incomplete") => check_analysis(metrics, version),
        Some("process failure") => assert_ne!(metrics["exit"], 0),
        Some("not run") => assert!(metrics["exit"].is_null()),
        _ => panic!("unknown analysis status"),
    }
    if matches!(
        metrics["status"].as_str(),
        Some("process failure" | "not run")
    ) {
        for field in [
            "grid_state",
            "bpm",
            "beats_per_bar",
            "clean_fraction",
            "fingerprint",
        ] {
            assert!(metrics[field].is_null(), "unexpected analysis evidence");
        }
    }
    assert_eq!(
        metrics["beats_per_bar"].is_number(),
        metrics["false_confirmation"].is_boolean()
    );
    let complete = metrics["status"] == "complete" && metrics["grid_state"] == "final";
    if complete {
        check_hash(row["grid_sha256"].as_str().expect("final grid digest"));
    } else {
        assert!(row["grid_sha256"].is_null());
    }
    let candidate = row["candidate"].as_bool().expect("grid eligibility");
    assert!(!candidate || complete);
}

fn check_report(root: &Path, report: &Value, members: &[&Track]) {
    let settings = &report["pin"];
    let version = settings["tool_version"].as_str().expect("analyzer version");
    let binary = settings["analyzer_sha256"].as_str().expect("binary digest");
    assert_eq!(settings, &pin(version, binary));
    let tracks = report["tracks"].as_array().expect("track rows");
    assert_eq!(tracks.len(), members.len());
    for (row, track) in tracks.iter().zip(members) {
        check_track(row, track, version);
        if row["candidate"] == true {
            catalog::check_candidate(root, row);
        }
    }
    assert_eq!(report["extreme_pair"], extremes(members));
    let (confirmed, rate) = score::confirmations(tracks);
    assert_eq!(report["meter_confirmations"], confirmed);
    assert_eq!(report["false_confirmation_rate"], json!(rate));
    let mut transitions = report["pairs"].as_array().expect("pair rows").iter();
    let empty = windows::score(&[]);
    for (a, b) in pairs(members) {
        for mode in ["next", "natural"] {
            let row = transitions.next().expect("missing pair");
            assert_eq!(row["from"], members[a].id);
            assert_eq!(row["to"], members[b].id);
            assert_eq!(row["mode"], mode);
            assert_eq!(
                row["audio_sha256"],
                json!([members[a].sha256, members[b].sha256])
            );
            assert_eq!(
                row["grid_sha256"],
                json!([tracks[a]["grid_sha256"], tracks[b]["grid_sha256"]])
            );
            assert_eq!(row["capture_sha256"], capture_id(row));
            let missing = tracks[a]["grid_sha256"].is_null() || tracks[b]["grid_sha256"].is_null();
            if missing {
                assert_eq!(row["host"]["status"], "not run");
            } else {
                assert!(matches!(
                    row["host"]["status"].as_str(),
                    Some("captured" | "failed" | "refused")
                ));
            }
            assert_eq!(row["pcm"], empty, "use the raw report");
            assert!(row["listening_id"].is_null() && row["vocal_clashes"].is_null());
        }
    }
    assert!(transitions.next().is_none(), "extra pair");
}
