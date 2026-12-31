use std::path::Path;

use serde_json::{Value, json};

use super::{
    run::{Corpus, SPLITS},
    score_file,
};

fn delta(before: &Value, after: &Value) -> Option<f64> {
    Some(after.as_f64()? - before.as_f64()?)
}

fn track(before: &Value, after: &Value) -> Value {
    let a = &before["metrics"];
    let b = &after["metrics"];
    let meters = [a, b].map(|metrics| {
        matches!(metrics["status"].as_str(), Some("complete" | "incomplete"))
            .then(|| metrics["beats_per_bar"].is_number())
    });
    let analyzed = meters.iter().all(Option::is_some);
    let candidate = analyzed.then(|| before["candidate"] == false && after["candidate"] == true);
    let graduated =
        analyzed.then(|| before["grid_sha256"].is_null() && after["grid_sha256"].is_string());
    json!({
        "id":before["id"], "sha256":before["sha256"], "class":before["class"],
        "before":a, "after":b,
        "grid_sha256":[before["grid_sha256"],after["grid_sha256"]],
        "meter_available":meters, "new_final":graduated,
        "candidate":[before["candidate"],after["candidate"]], "new_candidate":candidate,
        "delta":{
            "bpm":delta(&a["bpm"],&b["bpm"]),
            "absolute_error_bpm":a["error_bpm"].as_f64().zip(b["error_bpm"].as_f64())
                .map(|(old,new)| new.abs()-old.abs()),
            "clean_fraction":delta(&a["clean_fraction"],&b["clean_fraction"]),
            "beat_p95_ms":delta(&a["beat"]["p95_abs_ms"],&b["beat"]["p95_abs_ms"]),
            "downbeat_p95_ms":delta(&a["downbeat"]["p95_abs_ms"],&b["downbeat"]["p95_abs_ms"]),
            "backbeat_p95_ms":delta(&a["backbeat"]["p95_abs_ms"],&b["backbeat"]["p95_abs_ms"])
        }
    })
}

fn transition(row: &Value) -> Value {
    json!({
        "capture_sha256":row["capture_sha256"], "host":row["host"],
        "pcm":row["pcm"]["aggregate"], "listening_id":row["listening_id"],
        "vocal_clashes":row["vocal_clashes"]
    })
}

fn pair(before: &Value, after: &Value) -> Value {
    let a = &before["pcm"]["aggregate"];
    let b = &after["pcm"]["aggregate"];
    let complete = [a, b].iter().all(|pcm| {
        pcm["window_count"].as_u64().is_some_and(|count| count > 0)
            && pcm["scored_window_count"] == pcm["window_count"]
            && pcm["incomplete_reasons"] == json!([])
    });
    let p95 = |key: &str| complete.then(|| delta(&a[key], &b[key])).flatten();
    json!({
        "from":before["from"], "to":before["to"], "mode":before["mode"],
        "before":transition(before), "after":transition(after),
        "delta":{
            "left_abs_p95_ms":p95("left_abs_p95_ms"),
            "right_abs_p95_ms":p95("right_abs_p95_ms"),
            "mutual_abs_p95_ms":p95("mutual_abs_p95_ms"),
            "vocal_clashes":delta(&before["vocal_clashes"],&after["vocal_clashes"]),
            "overlap_s":delta(&before["host"]["overlap_s"],&after["host"]["overlap_s"])
        }
    })
}

fn summary(report: &Value) -> Value {
    let tracks = report["tracks"].as_array().expect("tracks");
    let pairs = report["pairs"].as_array().expect("pairs");
    json!({
        "baseline_sha256":report["baseline_sha256"], "receipts_sha256":report["receipts_sha256"],
        "receipt_count":report["receipt_count"], "tracks":tracks.len(), "pairs":pairs.len(),
        "extreme_pair":report["extreme_pair"],
        "meter_confirmations":report["meter_confirmations"],
        "false_confirmation_rate":report["false_confirmation_rate"],
        "not_run":tracks.iter().filter(|row| row["metrics"]["status"]=="not run").count(),
        "process_failures":tracks.iter().filter(|row| row["metrics"]["status"]=="process failure").count(),
        "incomplete":tracks.iter().filter(|row| row["metrics"]["status"]=="incomplete").count(),
        "bpm_count":tracks.iter().filter(|row| row["metrics"]["bpm"].is_number()).count(),
        "octave_errors":tracks.iter().filter(|row| matches!(
            row["metrics"]["octave"].as_str(),Some("half" | "double")
        )).count(),
        "oracle_failures":pairs.iter().filter(|row| row["pcm"]["status"]=="failed").count(),
        "indeterminate":pairs.iter().filter(|row| row["pcm"]["status"]=="indeterminate").count(),
        "listening_receipts":pairs.iter().filter(|row| row["listening_id"].is_string()).count()
    })
}

fn split(before: &Value, after: &Value) -> Value {
    let changes = |field: &str, diff: fn(&Value, &Value) -> Value| {
        let a = before[field].as_array().expect("before rows");
        let b = after[field].as_array().expect("after rows");
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).map(|(a, b)| diff(a, b)).collect::<Vec<_>>()
    };
    json!({
        "split":before["split"], "before":summary(before), "after":summary(after),
        "false_confirmation_rate_delta":delta(
            &before["false_confirmation_rate"], &after["false_confirmation_rate"]
        ),
        "tracks":changes("tracks",track), "pairs":changes("pairs",pair)
    })
}

pub(super) fn compare(root: &Path, corpus: &Corpus, before: &str, after: &str) -> Value {
    assert_ne!(before, after, "distinct runs");
    let [a, b] = [before, after].map(|name| {
        let mut reports = corpus.reports(root, name);
        for (split, report) in SPLITS.into_iter().zip(&mut reports) {
            let path = root.join(format!("{name}-{split}.receipts.json"));
            score_file(report, root, &path);
        }
        reports
    });
    json!({
        "corpus_sha256":corpus.hash,
        "before":{"name":before, "pin":a[0]["pin"]},
        "after":{"name":after, "pin":b[0]["pin"]},
        "splits":[split(&a[0],&b[0]),split(&a[1],&b[1])]
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, panic::catch_unwind, path::Path};

    use serde_json::{Value, json};

    use super::{Corpus, SPLITS, compare, pair};
    use crate::{Row, Track, catalog, control_corpus, digest, measure, report, run, score};

    fn analyzed<'a>(root: &Path, track: &'a Track, after: bool) -> Row<'a> {
        let mut record = catalog::control_record(&track.id);
        if !after {
            record["status"] = json!("incomplete");
            record["beat"] = json!({"bpm":track.reference.bpm / 2.0});
            record["grid"] = Value::Null;
            record["grid_support"]["clean_spans"] = json!([]);
            record["grid_unavailable"] = json!("missing meter");
        }
        Row {
            track,
            path: root.join(format!("{}.mp3", track.id)),
            grid: catalog::extract(root, &track.id, &record),
            metrics: score::track(&track.reference, &record),
        }
    }

    async fn controls(root: &Path) -> Corpus {
        let manifest = control_corpus();
        let pin = digest(&serde_json::to_vec(&manifest.original_ids).expect("archive"));
        let bytes = serde_json::to_vec(&manifest).expect("corpus");
        let tracks = &manifest.tracks;
        fs::write(root.join("corpus.json"), &bytes).expect("corpus");
        for name in ["before", "after"] {
            for split in SPLITS {
                let mut rows: Vec<_> = tracks
                    .iter()
                    .filter(|t| t.split == split)
                    .map(|t| measure(root, t))
                    .collect();
                rows[0] = analyzed(root, rows[0].track, name == "after");
                let mut result = report(&rows, root).await;
                result["pin"] = run::pin("control", &digest(name.as_bytes()));
                result["corpus_sha256"] = json!(digest(&bytes));
                result["split"] = json!(split);
                run::write(&root.join(format!("{name}-{split}.json")), &result);
                run::write(
                    &root.join(format!("{name}-{split}.receipts.json")),
                    &json!([]),
                );
            }
        }
        Corpus::read_pinned(root, &pin)
    }

    #[kithara::test(native, tokio, flash(false), timeout(Long))]
    async fn comparison_replays_both_splits_and_preserves_every_denominator() {
        let dir = tempfile::tempdir().expect("comparison");
        let root = dir.path();
        let corpus = controls(root).await;
        let counts = SPLITS.map(|split| {
            corpus
                .tracks
                .iter()
                .filter(|track| track.split == split)
                .count()
        });
        let result = compare(root, &corpus, "before", "after");
        let splits = result["splits"].as_array().expect("splits");
        assert_eq!(splits.len(), counts.len());
        for (split, count) in splits.iter().zip(counts) {
            assert_eq!(split["before"]["tracks"], count);
            assert_eq!(split["after"]["not_run"], count - 1);
            assert_eq!(split["after"]["extreme_pair"]["status"], "not run");
            assert_eq!(split["before"]["octave_errors"], 1);
            assert_eq!(split["after"]["meter_confirmations"], 1);
            assert_eq!(split["before"]["indeterminate"], split["before"]["pairs"]);
            assert_eq!(split["before"]["pairs"], split["after"]["pairs"]);
            let first = &split["tracks"][0];
            assert_eq!(first["before"]["status"], "incomplete");
            assert_eq!(first["after"]["status"], "complete");
            assert_eq!(first["meter_available"], json!([false, true]));
            assert_eq!(first["new_candidate"], true);
            assert_eq!(first["new_final"], true);
            assert_eq!(first["delta"]["clean_fraction"], 0.5);
            assert_eq!(first["before"]["octave"], "half");
            assert_eq!(split["tracks"][1]["before"]["status"], "not run");
            assert!(split["tracks"][1]["new_candidate"].is_null());
            assert_eq!(split["tracks"][1]["meter_available"], json!([null, null]));
            assert!(split["tracks"][1]["delta"]["bpm"].is_null());
            let transition = &split["pairs"][0];
            assert_eq!(transition["before"]["host"]["status"], "not run");
            assert!(transition["delta"]["mutual_abs_p95_ms"].is_null());
            assert!(transition["delta"]["vocal_clashes"].is_null());
        }
        let path = root.join("before.after.comparison.json");
        run::write(&path, &result);
        assert!(catch_unwind(|| run::write(&path, &json!({}))).is_err());
    }

    #[kithara::test(native, tokio, flash(false), timeout(Long))]
    async fn comparison_rejects_mismatched_corpus_pins_and_missing_evidence_files() {
        let dir = tempfile::tempdir().expect("comparison");
        let root = dir.path();
        let corpus = controls(root).await;
        let path = root.join("after-heldout.json");
        let bytes = fs::read(&path).expect("heldout");
        let original: Value = serde_json::from_slice(&bytes).expect("report");
        let check = || compare(root, &corpus, "before", "after");
        assert!(catch_unwind(|| compare(root, &corpus, "before", "before")).is_err());
        for (field, value) in [
            ("/corpus_sha256", json!(digest(b"changed annotations"))),
            ("/split", json!("dev")),
            ("/pin/analyzer_sha256", json!(digest(b"changed binary"))),
            ("/pin/features/0", json!("beat-nn-small")),
            ("/tracks/0/metrics/fingerprint/beat", json!("other:control")),
            ("/tracks/0/metrics/missing", json!([[5, 10]])),
            ("/tracks/0/metrics/source/media_origin_s", json!(0.0)),
            ("/tracks/1/sha256", json!(digest(b"changed MP3"))),
            ("/tracks", json!([])),
            ("/pairs", json!([])),
            ("/pairs/0/mode", json!("natural")),
            ("/pairs/0/host/status", json!("captured")),
            ("/pairs/0/pcm/status", json!("passed")),
            ("/pairs/0/listening_id", json!("stale")),
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(field).expect("field") = value;
            fs::write(&path, serde_json::to_vec(&changed).expect("JSON")).expect("replace");
            assert!(catch_unwind(check).is_err(), "{field}");
        }
        fs::write(&path, bytes).expect("restore report");
        fs::remove_file(root.join("before-heldout.receipts.json")).expect("remove receipts");
        assert!(catch_unwind(check).is_err());
    }

    #[kithara::test]
    fn pair_deltas_keep_failed_verdicts_and_separate_listening_receipts() {
        let before = json!({
            "pcm":{"aggregate":{
                "status":"failed", "window_count":2, "scored_window_count":2,
                "incomplete_reasons":[], "left_abs_p95_ms":10.0, "mutual_abs_p95_ms":16.0
            }},
            "listening_id":"old", "vocal_clashes":2
        });
        let mut after = before.clone();
        after["listening_id"] = json!("new");
        after["vocal_clashes"] = json!(0);
        after["pcm"]["aggregate"]["left_abs_p95_ms"] = json!(6.0);
        after["pcm"]["aggregate"]["mutual_abs_p95_ms"] = json!(12.0);
        let change = pair(&before, &after);
        assert_eq!(change["delta"]["mutual_abs_p95_ms"], -4.0);
        assert_eq!(change["delta"]["left_abs_p95_ms"], -4.0);
        assert_eq!(change["after"]["pcm"]["status"], "failed");
        assert_eq!(change["before"]["listening_id"], "old");
        assert_eq!(change["after"]["listening_id"], "new");
        assert_eq!(change["delta"]["vocal_clashes"], -2.0);
        after["pcm"]["aggregate"]["scored_window_count"] = json!(1);
        let change = pair(&before, &after);
        assert!(change["delta"]["mutual_abs_p95_ms"].is_null());
    }
}
