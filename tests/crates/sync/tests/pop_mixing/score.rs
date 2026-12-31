use std::num::NonZeroU32;

use kithara::{analysis::BeatGridModel, platform::time::Duration, signal::AudioSpec};
use serde_json::{Number, Value, json};

use super::Reference;

pub(super) fn media_axis(source: &Value) -> Option<(AudioSpec, u64)> {
    let rate = u32::try_from(source["sample_rate"].as_u64()?).ok()?;
    let spec = AudioSpec::mono(NonZeroU32::new(rate)?);
    let origin = Duration::try_from_secs_f64(source["media_origin_s"].as_f64()?).ok()?;
    let frames = source["extent_frames"]
        .as_u64()?
        .checked_sub(spec.frame_at(origin).ok()?)?;
    (frames > 0).then_some((spec, frames))
}

pub(super) fn confirmations(tracks: &[Value]) -> (u32, Option<f64>) {
    let mut confirmed = 0_u32;
    let mut wrong = 0_u32;
    for row in tracks {
        if let Some(error) = row["metrics"]["false_confirmation"].as_bool() {
            confirmed += 1;
            wrong += u32::from(error);
        }
    }
    let rate = (confirmed > 0).then(|| f64::from(wrong) / f64::from(confirmed));
    (confirmed, rate)
}

fn phase(reference: &[f64], detected: &[f64]) -> Value {
    if reference.is_empty() || detected.is_empty() {
        return Value::Null;
    }
    let mut errors = Vec::new();
    for &at in reference {
        let next = detected.partition_point(|&time| time < at);
        let nearest = detected[next.saturating_sub(1)..detected.len().min(next + 1)]
            .iter()
            .min_by(|a, b| (*a - at).abs().total_cmp(&(*b - at).abs()))
            .expect("nonempty beat sequence");
        errors.push((nearest - at) * 1000.0);
    }
    errors.sort_by(|a, b| a.abs().total_cmp(&b.abs()));
    json!({
        "count": errors.len(),
        "p95_abs_ms": errors[(95 * errors.len()).div_ceil(100) - 1].abs(),
        "worst_signed_ms": errors.last(),
    })
}

fn coverage(record: &Value) -> Option<f64> {
    let extent = &record["source"]["extent_frames"];
    let frames = extent.as_u64()?;
    if frames == 0 {
        return None;
    }
    let mut end = 0;
    let mut total = 0;
    for span in record["grid_support"]["clean_spans"].as_array()? {
        let start = span[0].as_u64()?;
        let stop = span[1].as_u64()?;
        assert!(end <= start && start < stop && stop <= frames);
        total += stop - start;
        end = stop;
    }
    Some(Number::from(total).as_f64()? / extent.as_f64()?)
}

fn octave(ratio: f64) -> &'static str {
    if (0.49..=0.51).contains(&ratio) {
        "half"
    } else if (1.96..=2.04).contains(&ratio) {
        "double"
    } else {
        "neither"
    }
}

pub(super) fn track(reference: &Reference, record: &Value) -> Value {
    let model: Option<BeatGridModel> =
        serde_json::from_value(record["grid"].clone()).expect("validated CLI grid");
    let raw = model.as_ref().map(BeatGridModel::as_raw);
    let meter = raw.and_then(|grid| grid.meter);
    let mut beats = Vec::new();
    let mut downbeats = Vec::new();
    if let Some(grid) = raw {
        for beat in &grid.beats {
            beats.push(beat.at);
            if meter.is_some_and(|m| m.is_downbeat(beat.ordinal)) {
                downbeats.push(beat.at);
            }
        }
    }
    let bpm = raw
        .map(|grid| grid.bpm)
        .or_else(|| record["beat"]["bpm"].as_f64());
    let width = meter.map(|m| m.beats_per_bar.get());
    let downbeat = phase(&reference.downbeats_s, &downbeats);
    let false_confirmation = width.map(|value| {
        Some(value) != reference.beats_per_bar
            || downbeat["p95_abs_ms"]
                .as_f64()
                .is_none_or(|error| error >= 30_000.0 / reference.bpm)
    });
    json!({
        "status": record["status"],
        "exit": record["exit"],
        "tool_version": record["tool_version"],
        "decoder_backend": record["decoder_backend"],
        "fingerprint": record["fingerprint"],
        "grid_state": record["grid"]["state"],
        "grid_unavailable": record["grid_unavailable"],
        "source": record["source"],
        "coverage": record["coverage"],
        "missing": record["missing"],
        "clean_fraction": coverage(record),
        "phase_drift_seconds": record["grid_support"]["phase_drift_seconds"],
        "bpm": bpm,
        "error_bpm": bpm.map(|value| value - reference.bpm),
        "octave": bpm.map(|value| octave(value / reference.bpm)),
        "beats_per_bar": width,
        "false_confirmation": false_confirmation,
        "beat": phase(&reference.beats_s, &beats),
        "downbeat": downbeat,
        "backbeat": phase(&reference.backbeats_s, &beats),
    })
}

#[kithara::test]
fn phase_detects_common_shift_and_wrong_bar_origin() {
    let grid = json!({
        "v":1, "state":"final", "model":"control", "rev":1,
        "bpm":120.0, "dur":8.0, "meter":[4,2], "beats":[[0,0.025,0.5,16]]
    });
    let reference = Reference {
        bpm: 60.0,
        beats_per_bar: None,
        beats_s: vec![0.0, 0.5, 1.0],
        downbeats_s: vec![0.0, 2.0],
        backbeats_s: vec![],
    };
    let record = json!({
        "status":"incomplete", "grid":grid,
        "source":{"extent_frames":100},
        "grid_support":{"clean_spans":[[10,20],[30,70]]}
    });
    let row = track(&reference, &record);
    assert_eq!(row["octave"], "double");
    assert_eq!(row["false_confirmation"], true);
    assert_eq!(row["clean_fraction"], 0.5);
    assert!(row["beat"]["p95_abs_ms"].as_f64().expect("beat") > 24.9);
    assert!(row["downbeat"]["p95_abs_ms"].as_f64().expect("bar") > 1000.0);
    assert_eq!(row["status"], "incomplete");
    let reference = Reference {
        bpm: 120.0,
        beats_per_bar: Some(4),
        ..reference
    };
    assert_eq!(track(&reference, &record)["false_confirmation"], true);
    let mut aligned = record;
    aligned["grid"]["meter"] = json!([4, 0]);
    assert_eq!(track(&reference, &aligned)["false_confirmation"], false);
    let failure = track(&reference, &json!({"status":"failed"}));
    assert_eq!(failure["status"], "failed");
    assert!(failure["clean_fraction"].is_null());
    assert!(failure["beat"].is_null());
    assert!(failure["false_confirmation"].is_null());
}

#[kithara::test]
fn octave_tolerance_includes_both_two_percent_boundaries() {
    for ratio in [0.49, 0.50, 0.51] {
        assert_eq!(octave(ratio), "half");
    }
    for ratio in [1.96, 2.0, 2.04] {
        assert_eq!(octave(ratio), "double");
    }
    for ratio in [0.489, 0.511, 1.0, 1.959, 2.041] {
        assert_eq!(octave(ratio), "neither");
    }
}

#[kithara::test]
fn coverage_distinguishes_unavailable_support_from_zero_support() {
    let mut record = json!({"source":{"extent_frames":100}});
    assert_eq!(coverage(&record), None);
    record["grid_support"] = json!({"clean_spans":[]});
    assert_eq!(coverage(&record), Some(0.0));
    record["grid_support"]["clean_spans"] = json!([[0, 25], [25, 100]]);
    assert_eq!(coverage(&record), Some(1.0));
    record["source"]["extent_frames"] = json!(0);
    assert_eq!(coverage(&record), None);
}
