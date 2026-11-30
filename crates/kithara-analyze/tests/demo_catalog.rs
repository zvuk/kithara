use std::{
    fs,
    path::{Path, PathBuf},
};

use kithara::analysis::TrackAnalysis;
use serde_json::Value;
use sha2::{Digest, Sha256};

const ORDER_SHA256: &str = "a71aa2a9ba73e3ec70f6310374993eabec19319fb2f9896d2cd3245dc155bb13";

fn validate_catalog(manifest: &Value, root: &Path) -> Result<(), String> {
    let tracks = manifest["tracks"].as_array().ok_or("missing tracks")?;
    let ids: Vec<_> = tracks
        .iter()
        .map(|track| track["id"].as_str().ok_or("missing recording ID"))
        .collect::<Result<_, _>>()?;
    let order = ids.iter().map(|id| format!("{id}\n")).collect::<String>();
    if tracks.len() != 48 || digest(order.as_bytes()) != ORDER_SHA256 {
        return Err(format!("playlist order changed: {ids:?}"));
    }
    for track in tracks {
        let id = track["id"].as_str().ok_or("missing recording ID")?;
        if track["analysis"]["beat_fingerprint"] != manifest["producer"]["beat_fingerprint"] {
            return Err(format!("{id}: beat model differs from the catalog producer"));
        }
        validate_track(track, root).map_err(|error| format!("{id}: {error}"))?;
    }
    Ok(())
}

fn validate_track(track: &Value, root: &Path) -> Result<(), String> {
    let reference = &track["analysis"];
    let path = reference["path"].as_str().ok_or("missing document path")?;
    let bytes = fs::read(root.join(path)).map_err(|error| error.to_string())?;
    if reference["sha256"] != digest(&bytes) || reference["bytes"] != bytes.len() {
        return Err("document digest or size mismatch".to_owned());
    }
    let analysis = TrackAnalysis::try_from(bytes.as_slice()).map_err(|error| error.to_string())?;
    if track["id"] != analysis.token().as_str() {
        return Err("document token mismatch".to_owned());
    }
    if !analysis.is_complete() || !analysis.missing().is_empty() {
        return Err("incomplete analysis".to_owned());
    }
    let source = &track["source"];
    if source["sample_rate"] != analysis.source_sample_rate().get()
        || source["extent_frames"].as_u64() != analysis.extent()
        || source["media_origin_s"].as_f64()
            != analysis.media_origin().map(|origin| origin.as_secs_f64())
    {
        return Err("source axis mismatch".to_owned());
    }
    if reference["beat_fingerprint"].as_str() != analysis.fingerprint().beat() {
        return Err("beat model fingerprint mismatch".to_owned());
    }
    let grid = analysis.grid().ok_or("missing usable grid")?.as_raw();
    let first = grid.beats.first().ok_or("empty beat grid")?;
    let last = grid.beats.last().ok_or("empty beat grid")?;
    let duration = grid.duration.ok_or("missing grid duration")?;
    let period = 60.0 / grid.bpm;
    if first.at > 2.0 * period || last.at < duration - 2.0 * period {
        return Err("grid does not cover transition boundaries".to_owned());
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn catalog() -> (PathBuf, Value) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../apple/Examples/KitharaDemo/Resources/MixPlaylist");
    let bytes = fs::read(root.join("playlist.json")).expect("bundled playlist manifest");
    let manifest = serde_json::from_slice(&bytes).expect("playlist JSON");
    (root, manifest)
}

#[kithara::test(native)]
fn all_bundled_demo_records_have_complete_readable_matching_analysis() {
    let (root, manifest) = catalog();
    validate_catalog(&manifest, &root).expect("complete prepared demo catalog");
}

#[kithara::test(native)]
fn catalog_rejects_missing_reordered_or_substituted_records() {
    let (root, manifest) = catalog();
    let mut missing = manifest.clone();
    missing["tracks"].as_array_mut().expect("tracks").remove(0);
    assert!(validate_catalog(&missing, &root).is_err());
    let mut reordered = manifest.clone();
    reordered["tracks"].as_array_mut().expect("tracks").swap(0, 1);
    assert!(validate_catalog(&reordered, &root).is_err());
    let mut substituted = manifest;
    substituted["tracks"][0]["analysis"] = substituted["tracks"][1]["analysis"].clone();
    let error = validate_catalog(&substituted, &root).expect_err("different recording document");
    assert!(error.contains("6112891"), "{error}");
    assert!(error.contains("token mismatch"), "{error}");
}
