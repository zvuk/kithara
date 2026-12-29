use std::{
    fs,
    io::{ErrorKind, Write},
    panic::catch_unwind,
    path::Path,
};

use kithara::{
    analysis::{BeatGridModel, BeatGridState},
    platform::time::Duration,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use super::{Track, digest, file_digest, run, score};

const MAX_TRACKS: usize = 250;
const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
const DELIVERY_ROOT: &str = "https://media.silvercomet.top/kithara/demo";

pub(super) struct Grid {
    pub(super) model: BeatGridModel,
    pub(super) hash: String,
    pub(super) candidate: bool,
}

fn eligible(id: &str, metrics: &Value, model: &BeatGridModel) -> bool {
    let source = &metrics["source"];
    let Some((spec, frames)) = score::media_axis(source) else {
        return false;
    };
    let grid = model.as_raw();
    let duration = grid
        .duration
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .and_then(|time| spec.frame_at(time).ok());
    metrics["exit"] == 0
        && metrics["status"] == "complete"
        && metrics["grid_unavailable"].is_null()
        && metrics["missing"] == json!([])
        && metrics["coverage"] == json!([[0, source["extent_frames"]]])
        && grid.model_id == id
        && grid.schema_version == 1
        && grid.state == BeatGridState::Final
        && duration == Some(frames)
}

pub(super) fn check_candidate(root: &Path, row: &Value) {
    let id = row["id"].as_str().expect("candidate ID");
    let hash = row["grid_sha256"].as_str().expect("candidate grid");
    run::check_hash(hash);
    let bytes = fs::read(root.join(format!("{hash}.grid.json"))).expect("extracted grid");
    assert_eq!(digest(&bytes), hash);
    let model = serde_json::from_slice(&bytes).expect("v1 grid");
    assert!(eligible(id, &row["metrics"], &model));
}

pub(super) fn extract(root: &Path, id: &str, record: &Value) -> Option<Grid> {
    if record["status"] != "complete" || record["grid"]["state"] != "final" {
        return None;
    }
    let bytes = serde_json::to_vec(&record["grid"]).expect("compact grid");
    let model = serde_json::from_slice(&bytes).expect("validated final grid");
    let hash = digest(&bytes);
    let candidate = eligible(id, record, &model);
    if candidate {
        let target = root.join(format!("{hash}.grid.json"));
        let mut file = NamedTempFile::new_in(root).expect("private grid");
        file.write_all(&bytes).expect("compact grid");
        if let Err(error) = file.persist_noclobber(&target) {
            assert_eq!(error.error.kind(), ErrorKind::AlreadyExists);
            assert_eq!(fs::read(target).expect("existing grid"), bytes);
        }
    }
    Some(Grid {
        model,
        hash,
        candidate,
    })
}

#[derive(Deserialize)]
struct Delivery {
    version: String,
    tracks: Vec<Delivered>,
}

#[derive(Deserialize)]
struct Delivered {
    id: String,
    audio_url: String,
    grid_url: String,
    audio_status: u16,
    grid_status: u16,
    audio_sha256: String,
    grid_sha256: String,
    full_decode: bool,
    decoded_source: Value,
}

fn check_delivery(
    root: &Path,
    prefix: &str,
    track: &Track,
    row: &Value,
    item: &Delivered,
) -> Value {
    let id = track.id.as_str();
    assert_eq!(item.id, id);
    assert_eq!(row["id"], id);
    assert_eq!(row["candidate"], true);
    assert!(item.audio_url == format!("{prefix}/audio/{id}.mp3"));
    assert!(item.grid_url == format!("{prefix}/grids/{id}.json"));
    assert_eq!((item.audio_status, item.grid_status), (200, 200));
    assert!(item.full_decode);
    let source = &row["metrics"]["source"];
    assert_eq!(
        item.decoded_source["extent_frames"],
        source["extent_frames"]
    );
    let decoded = score::media_axis(&item.decoded_source).expect("decoded source clock");
    assert_eq!(Some(decoded), score::media_axis(source));
    assert_eq!(item.audio_sha256, track.sha256);
    let audio = root.join(format!("{id}.mp3"));
    assert_eq!(
        file_digest(&audio).expect("analyzed MP3"),
        item.audio_sha256
    );
    assert_eq!(row["grid_sha256"], item.grid_sha256);
    json!({"id":id, "title":track.audit.title, "url":item.audio_url, "grid":item.grid_url})
}

fn manifests(
    root: &Path,
    tracks: &[Track],
    reports: &[Value; 2],
    mut delivery: Delivery,
) -> [Value; 2] {
    let version = &delivery.version;
    let n: u32 = version
        .strip_prefix('v')
        .expect("edition")
        .parse()
        .expect("number");
    assert!(n > 1 && *version == format!("v{n}"));
    let mut techno = Vec::new();
    let mut pop = Vec::new();
    for track in tracks {
        let Some(index) = delivery.tracks.iter().position(|t| t.id == track.id) else {
            continue;
        };
        let item = delivery.tracks.swap_remove(index);
        let row = reports
            .iter()
            .flat_map(|report| report["tracks"].as_array().expect("tracks"))
            .find(|row| row["id"] == track.id)
            .expect("analyzed track");
        let (catalog, entries) = if track.class == "techno" {
            ("techno", &mut techno)
        } else {
            ("pop", &mut pop)
        };
        let prefix = format!("{DELIVERY_ROOT}/{version}/{catalog}");
        entries.push(check_delivery(root, &prefix, track, row, &item));
    }
    assert!(delivery.tracks.is_empty(), "duplicate or unknown delivery");
    assert!(!techno.is_empty() && !pop.is_empty());
    [
        json!({"v":1, "id":"techno", "title":"Techno", "tracks":techno}),
        json!({"v":1, "id":"pop", "title":"Pop", "tracks":pop}),
    ]
}

fn encode(playlist: &Value) -> Vec<u8> {
    let count = playlist["tracks"].as_array().expect("catalog tracks").len();
    assert!((1..=MAX_TRACKS).contains(&count), "iOS track limit");
    let bytes = serde_json::to_vec_pretty(playlist).expect("v1 manifest");
    assert!(bytes.len() <= MAX_MANIFEST_BYTES, "iOS manifest size");
    bytes
}

pub(super) fn stage(root: &Path, path: &Path) {
    let corpus = run::Corpus::read(root);
    let reports = corpus.reports(root, &run::name("KITHARA_POP_REPORT"));
    let delivery: Delivery = serde_json::from_slice(&fs::read(path).expect("delivery receipts"))
        .expect("private delivery");
    let edition = root.join(&delivery.version);
    let playlists = manifests(root, &corpus.tracks, &reports, delivery);
    let encoded = playlists.each_ref().map(encode);
    fs::create_dir(&edition).expect("new local edition");
    for (playlist, bytes) in playlists.iter().zip(encoded) {
        let dir = edition.join(playlist["id"].as_str().expect("catalog"));
        fs::create_dir(&dir).expect("new catalog");
        run::write_bytes(&dir.join("playlist.json"), &bytes);
    }
}

#[kithara::test]
fn demo_caps_apply_to_the_exact_serialized_manifest() {
    let mut playlist = json!({"tracks":vec![json!({"id":"1"});MAX_TRACKS]});
    assert!(!encode(&playlist).is_empty());
    playlist["tracks"]
        .as_array_mut()
        .expect("tracks")
        .push(json!({}));
    assert!(catch_unwind(|| encode(&playlist)).is_err());
    let oversized = json!({"tracks":[{"title":"x".repeat(MAX_MANIFEST_BYTES)}]});
    assert!(catch_unwind(|| encode(&oversized)).is_err());
}

pub(super) fn control_record(id: &str) -> Value {
    json!({
        "id":id, "status":"complete", "exit":0, "decoder_backend":"symphonia",
        "tool_version":"control", "fingerprint":{
            "beat":"beat_this_full_v1:control", "waveform":"wave", "key":"key"
        },
        "source":{"sample_rate":48000, "media_origin_s":0.025, "extent_frames":1537200},
        "coverage":[[0,1537200]], "missing":[], "grid_support":{"clean_spans":[[0,768600]]},
        "grid":{"v":1, "state":"final", "model":id, "rev":1,
            "bpm":120.0, "dur":32.0, "meter":[4,0], "beats":[[0,0.0,0.5,64]]}
    })
}

#[kithara::test]
fn extraction_keeps_uncertain_grids_out_of_the_catalog() {
    let dir = tempfile::tempdir().expect("private grids");
    let root = dir.path();
    let record = control_record("1");
    for (field, value) in [
        ("/source/extent_frames", json!(1_537_199)),
        ("/source/media_origin_s", json!(0.0)),
        ("/source/sample_rate", json!(0)),
        ("/coverage", json!([[0, 100]])),
        ("/missing", json!([[5, 10]])),
        ("/grid/model", json!("2")),
        ("/grid/dur", json!(33.0)),
        ("/exit", json!(1)),
    ] {
        let mut bad = record.clone();
        *bad.pointer_mut(field).expect("field") = value;
        let grid = extract(root, "1", &bad).expect("retained diagnostic");
        assert!(!grid.candidate, "{field}");
    }
    for (field, value) in [
        ("/status", json!("incomplete")),
        ("/grid/state", json!("provisional")),
        ("/grid", Value::Null),
    ] {
        let mut bad = record.clone();
        *bad.pointer_mut(field).expect("field") = value;
        assert!(extract(root, "1", &bad).is_none());
    }
    assert_eq!(fs::read_dir(root).expect("grids").count(), 0);
    let grid = extract(root, "1", &record).expect("final");
    assert!(grid.candidate);
    let path = root.join(format!("{}.grid.json", grid.hash));
    let bytes = fs::read(&path).expect("compact grid");
    assert_eq!(bytes, serde_json::to_vec(&record["grid"]).expect("grid"));
    assert_eq!(digest(&bytes), grid.hash);
    assert!(extract(root, "1", &record).expect("repeat").candidate);
    fs::write(&path, b"changed").expect("corrupt grid");
    assert!(catch_unwind(|| extract(root, "1", &record)).is_err());
}

#[kithara::test]
fn playlists_require_both_catalogs_and_matching_delivery_receipts() {
    let dir = tempfile::tempdir().expect("private inputs");
    let root = dir.path();
    let tracks = [
        super::control_track("1", "techno", "dev", 120.0),
        super::control_track("2", "dance", "heldout", 120.0),
    ];
    let mut delivered = Vec::new();
    let reports = [(&tracks[0], "techno"), (&tracks[1], "pop")].map(|(track, catalog)| {
        let id = &track.id;
        fs::write(root.join(format!("{id}.mp3")), id.as_bytes()).expect("hash input");
        let record = control_record(id);
        let grid = extract(root, id, &record).expect("final");
        let prefix = format!("{DELIVERY_ROOT}/v2/{catalog}");
        delivered.push(json!({
            "id":id, "audio_url":format!("{prefix}/audio/{id}.mp3"),
            "grid_url":format!("{prefix}/grids/{id}.json"),
            "audio_sha256":track.sha256, "grid_sha256":grid.hash,
            "audio_status":200, "grid_status":200, "full_decode":true,
            "decoded_source":record["source"]
        }));
        json!({"tracks":[{
            "id":id, "candidate":grid.candidate, "grid_sha256":grid.hash,
            "metrics":score::track(&track.reference, &record)
        }]})
    });
    let input = json!({"version":"v2", "tracks":delivered});
    let build = |value: &Value| {
        let delivery = serde_json::from_value(value.clone()).expect("delivery");
        manifests(root, &tracks, &reports, delivery)
    };
    let [techno, pop] = build(&input);
    assert_eq!(techno["v"], 1);
    assert_eq!(techno["id"], "techno");
    assert_eq!(techno["tracks"][0]["id"], tracks[0].id);
    assert_eq!(pop["v"], 1);
    assert_eq!(pop["id"], "pop");
    assert_eq!(pop["tracks"][0]["grid"], delivered[1]["grid_url"]);
    assert_eq!(pop["tracks"][0]["url"], delivered[1]["audio_url"]);
    assert_eq!(pop["tracks"][0]["title"], tracks[1].audit.title);
    for (field, value) in [
        ("/version", json!("v1")),
        ("/version", json!("../v2")),
        ("/tracks", json!([delivered[0]])),
        ("/tracks/1/id", json!("1")),
        ("/tracks/1/audio_status", json!(206)),
        ("/tracks/0/grid_status", json!(404)),
        ("/tracks/0/full_decode", json!(false)),
        ("/tracks/1/audio_url", json!("https://example.org/2.mp3")),
        ("/tracks/1/grid_url", delivered[0]["grid_url"].clone()),
        ("/tracks/1/grid_sha256", delivered[0]["grid_sha256"].clone()),
        ("/tracks/0/audio_sha256", json!(digest(b"changed"))),
        ("/tracks/0/decoded_source/media_origin_s", json!(0.0)),
        ("/tracks/0/decoded_source/extent_frames", json!(1_536_000)),
    ] {
        let mut bad = input.clone();
        *bad.pointer_mut(field).expect("field") = value;
        assert!(catch_unwind(|| build(&bad)).is_err(), "{field}");
    }
    fs::write(root.join("1.mp3"), b"new rendition").expect("change hash input");
    assert!(catch_unwind(|| build(&input)).is_err());
}
