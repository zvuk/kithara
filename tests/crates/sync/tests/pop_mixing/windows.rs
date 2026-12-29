use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const BEATS_PER_WINDOW: u64 = 16;
const MIN_COMMON_ATTACKS: usize = 4;
const SIDE_LIMIT_MS: f64 = 7.5;
const MUTUAL_LIMIT_MS: f64 = 15.0;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Window {
    pub(super) start_bar: u32,
    pub(super) sample_rate: u32,
    pub(super) oracle: Value,
}

struct Measurements {
    left: Vec<f64>,
    right: Vec<f64>,
    mutual: Vec<f64>,
}

fn p95(errors: &[f64]) -> f64 {
    let mut errors: Vec<f64> = errors.iter().copied().map(f64::abs).collect();
    errors.sort_by(f64::total_cmp);
    let rank = (errors.len() * 95).div_ceil(100);
    errors[rank - 1]
}

impl Measurements {
    fn report(&self) -> Value {
        let left = p95(&self.left);
        let right = p95(&self.right);
        let mutual = p95(&self.mutual);
        let failed = left > SIDE_LIMIT_MS || right > SIDE_LIMIT_MS || mutual > MUTUAL_LIMIT_MS;
        json!({
            "status": if failed { "failed" } else { "passed" },
            "reason": if failed { Some("above_limit") } else { None },
            "left_abs_p95_ms": left, "right_abs_p95_ms":right, "mutual_abs_p95_ms":mutual,
            "left_attack_count":self.left.len(), "right_attack_count":self.right.len(),
            "common_beat_count":self.mutual.len(),
        })
    }
}

fn indeterminate(reason: &str) -> Value {
    json!({
        "status":"indeterminate", "reason":reason,
        "left_abs_p95_ms":null, "right_abs_p95_ms":null, "mutual_abs_p95_ms":null,
    })
}

fn side_offsets(side: &Value, window: &Window) -> Result<Vec<(i64, f64)>, &'static str> {
    let notes = side["annotations"].as_array().ok_or("annotations")?;
    let offsets = side["offsets"].as_array().ok_or("offsets")?;
    if notes.len() != offsets.len() {
        return Err("unmatched_offsets");
    }
    if notes.len() < MIN_COMMON_ATTACKS {
        return Err("sparse");
    }
    let start = window.oracle["frames"]["start"].as_i64().ok_or("frames")?;
    let end = window.oracle["frames"]["end"].as_i64().ok_or("frames")?;
    let period = i64::from(window.sample_rate) / 2;
    let mut measured = Vec::with_capacity(notes.len());
    for (note, offset) in notes.iter().zip(offsets) {
        let beat = note["host"].as_i64().ok_or("host_beat")?;
        if !(start..end).contains(&beat)
            || beat % period != 0
            || measured
                .last()
                .is_some_and(|&(previous, _)| previous >= beat)
        {
            return Err("host_beat");
        }
        offset.as_i64().ok_or("offset")?;
        let ms = offset.as_f64().ok_or("offset")? * 1000.0 / f64::from(window.sample_rate);
        measured.push((beat, ms));
    }
    Ok(measured)
}

fn measure_window(window: &Window) -> Result<Measurements, &'static str> {
    if !matches!(window.sample_rate, 44_100 | 48_000) {
        return Err("sample_rate");
    }
    let start = u64::from(window.start_bar) * 2 * u64::from(window.sample_rate);
    let end = start + BEATS_PER_WINDOW * u64::from(window.sample_rate) / 2;
    if window.oracle["frames"]["start"].as_u64() != Some(start)
        || window.oracle["frames"]["end"].as_u64() != Some(end)
    {
        return Err("not_four_bars");
    }
    match &window.oracle["verdict"] {
        Value::String(verdict) if matches!(verdict.as_str(), "Passed" | "Failed") => {}
        Value::Object(verdict)
            if verdict.len() == 1
                && verdict
                    .get("Indeterminate")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| !reason.is_empty()) =>
        {
            return Err("oracle_indeterminate");
        }
        _ => return Err("oracle_verdict"),
    }
    let sides = window.oracle["sides"].as_array().ok_or("sides")?;
    if sides.len() != 2 {
        return Err("sides");
    }
    let left = side_offsets(&sides[0], window)?;
    let right = side_offsets(&sides[1], window)?;
    let mutual: Vec<_> = left
        .iter()
        .filter_map(|(beat, offset)| {
            right
                .iter()
                .find(|(other, _)| other == beat)
                .map(|(_, other)| offset - other)
        })
        .collect();
    if mutual.len() < MIN_COMMON_ATTACKS {
        return Err("insufficient_common_beats");
    }
    Ok(Measurements {
        left: left.into_iter().map(|(_, ms)| ms).collect(),
        right: right.into_iter().map(|(_, ms)| ms).collect(),
        mutual,
    })
}

pub(super) fn score(windows: &[Window]) -> Value {
    let mut receipts = Vec::with_capacity(windows.len());
    let mut pooled = Measurements {
        left: Vec::new(),
        right: Vec::new(),
        mutual: Vec::new(),
    };
    let mut invalid = Vec::new();
    let mut failed = false;
    let mut scored = 0;
    for window in windows {
        let mut receipt = match measure_window(window) {
            Ok(measured) => {
                let mut receipt = measured.report();
                if window.oracle["verdict"] == "Failed" {
                    receipt["status"] = json!("failed");
                    receipt["reason"] = json!("oracle_failed");
                }
                failed |= receipt["status"] == "failed";
                scored += 1;
                pooled.left.extend(measured.left);
                pooled.right.extend(measured.right);
                pooled.mutual.extend(measured.mutual);
                receipt
            }
            Err(reason) => {
                if !invalid.contains(&reason) {
                    invalid.push(reason);
                }
                indeterminate(reason)
            }
        };
        receipt["start_bar"] = json!(window.start_bar);
        receipt["sample_rate"] = json!(window.sample_rate);
        receipt["oracle"] = window.oracle.clone();
        receipts.push(receipt);
    }
    let mut aggregate = if pooled.left.is_empty() {
        indeterminate(if windows.is_empty() {
            "empty"
        } else {
            "invalid_windows"
        })
    } else {
        pooled.report()
    };
    if !invalid.is_empty() {
        aggregate["status"] = json!("indeterminate");
        aggregate["reason"] = json!(invalid.join(", "));
    } else if failed {
        aggregate["status"] = json!("failed");
        aggregate["reason"] = json!("failed_window");
    }
    aggregate["window_count"] = json!(windows.len());
    aggregate["scored_window_count"] = json!(scored);
    json!({
        "status":aggregate["status"], "windows":receipts, "aggregate":aggregate,
        "criteria":{
            "bars":4, "beats_per_bar":4, "beats_per_window":BEATS_PER_WINDOW,
            "minimum_common_attacks":MIN_COMMON_ATTACKS,
            "side_abs_p95_ms_max":SIDE_LIMIT_MS, "mutual_abs_p95_ms_max":MUTUAL_LIMIT_MS,
            "mutual_definition":"signed offsets at the same Host beat",
            "percentile":95, "p95_method":"nearest_rank",
        }
    })
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use kithara_integration_tests::cochlea::phase::{
        Attack, Deck, Percussion, Verdict, measure_with_twin,
    };
    use serde_json::{Value, from_value, json};

    use super::{Window, score};

    fn window(start_bar: u32, left: i32, right: i32) -> Window {
        let start = u64::from(start_bar) * 96_000;
        let notes: Vec<_> = (0..16)
            .map(|beat| json!({"host":start + beat * 24_000}))
            .collect();
        Window {
            start_bar,
            sample_rate: 48_000,
            oracle: json!({"frames":{"start":start,"end":start+384000}, "verdict":"Passed",
                "sides":[{"annotations":notes,"offsets":vec![left;16]},
                    {"annotations":notes,"offsets":vec![right;16]}]}),
        }
    }

    #[kithara::test]
    fn signed_receipts_and_exact_limits_pass() {
        let windows = [window(1, 360, -360), window(5, -96, 96)];
        let receipt = score(&windows);
        assert_eq!(receipt["status"], "passed");
        assert_eq!(receipt["windows"][0]["left_abs_p95_ms"], 7.5);
        assert_eq!(receipt["windows"][0]["right_abs_p95_ms"], 7.5);
        assert_eq!(receipt["aggregate"]["mutual_abs_p95_ms"], 15.0);
        let serialized = serde_json::to_value(&windows[0]).expect("Window serializes");
        let decoded: Window = from_value(serialized.clone()).expect("Window deserializes");
        assert_eq!(
            serde_json::to_value(decoded).expect("Window serializes"),
            serialized
        );
    }

    #[kithara::test]
    fn common_host_beats_are_matched_by_identity() {
        let mut input = window(0, 0, 0);
        for (side, first) in [0, 4].into_iter().enumerate() {
            input.oracle["sides"][side]["annotations"] = json!(
                (first..first + 8)
                    .map(|beat| json!({"host":beat*24000}))
                    .collect::<Vec<_>>()
            );
            input.oracle["sides"][side]["offsets"] =
                json!((first..first + 8).map(|beat| beat * 12).collect::<Vec<_>>());
        }
        let receipt = score(&[input]);
        assert_eq!(receipt["status"], "passed");
        assert_eq!(receipt["windows"][0]["common_beat_count"], 4);
        assert_eq!(receipt["windows"][0]["mutual_abs_p95_ms"], 0.0);
    }

    #[kithara::test]
    fn four_common_attacks_suffice_but_disjoint_annotations_do_not() {
        let mut input = window(0, 0, 0);
        for side in 0..2 {
            input.oracle["sides"][side]["annotations"] = json!(
                (0..4)
                    .map(|beat| json!({"host":beat*96000}))
                    .collect::<Vec<_>>()
            );
            input.oracle["sides"][side]["offsets"] = json!([0; 4]);
        }
        assert_eq!(
            score(&[Window {
                start_bar: input.start_bar,
                sample_rate: input.sample_rate,
                oracle: input.oracle.clone(),
            }])["status"],
            "passed"
        );
        input.oracle["sides"][1]["annotations"] = json!(
            (0..4)
                .map(|beat| json!({"host":beat*96000+24000}))
                .collect::<Vec<_>>()
        );
        let receipt = score(&[input]);
        assert_eq!(receipt["status"], "indeterminate");
        assert_eq!(receipt["windows"][0]["reason"], "insufficient_common_beats");
    }

    #[kithara::test]
    fn oracle_failure_and_indeterminate_verdicts_are_preserved() {
        let mut failed = window(0, 0, 0);
        failed.oracle["verdict"] = json!("Failed");
        let receipt = score(&[failed]);
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["windows"][0]["oracle"]["verdict"], "Failed");
        let mut unknown = window(0, 0, 0);
        unknown.oracle["verdict"] =
            json!({"Indeterminate":"kick cancellation on the Host timeline"});
        let receipt = score(&[unknown]);
        assert_eq!(receipt["status"], "indeterminate");
        assert_eq!(
            receipt["windows"][0]["oracle"]["verdict"]["Indeterminate"],
            "kick cancellation on the Host timeline"
        );
    }

    #[kithara::test]
    fn incomplete_evidence_cannot_be_diluted_by_valid_windows() {
        let mut sparse = window(4, 0, 0);
        sparse.oracle["sides"][0]["annotations"] = json!([]);
        sparse.oracle["sides"][0]["offsets"] = json!([]);
        let receipt = score(&[window(0, 960, 0), sparse]);
        assert_eq!(receipt["status"], "indeterminate");
        assert_eq!(receipt["windows"][0]["status"], "failed");
        assert_eq!(receipt["aggregate"]["scored_window_count"], 1);
        assert_eq!(score(&[])["status"], "indeterminate");
    }

    #[kithara::test]
    fn a_failed_window_survives_a_passing_pooled_percentile() {
        let mut windows = [window(0, 0, 0), window(4, 0, 0)];
        windows[1].oracle["sides"][1]["offsets"][15] = json!(-768);
        let receipt = score(&windows);
        assert_eq!(receipt["windows"][0]["status"], "passed");
        assert_eq!(receipt["windows"][1]["mutual_abs_p95_ms"], 16.0);
        assert_eq!(receipt["aggregate"]["mutual_abs_p95_ms"], 0.0);
        assert_eq!(receipt["aggregate"]["scored_window_count"], 2);
        assert_eq!(receipt["status"], "failed");
    }

    #[kithara::test]
    fn oracle_backbeat_twenty_ms_failure_has_eight_attacks() {
        let rate = 48_000_u32;
        let beats: Vec<_> = (0..=16).map(|beat| i64::from(beat) * 24_000).collect();
        let attacks: Vec<_> = beats[1..16]
            .iter()
            .step_by(2)
            .map(|&host| Attack {
                source: u64::try_from(host).expect("nonnegative Host frame"),
                consumed: Some(host),
                host,
            })
            .collect();
        let mut pcm = vec![[0.0_f32; 2]; 384000];
        for attack in &attacks {
            let start = usize::try_from(attack.host).expect("Host frame");
            for (i, frame) in pcm[start..].iter_mut().take(1920).enumerate() {
                let time = f32::from(u16::try_from(i).expect("short pulse")) / 48_000.0;
                let sample = [780.0_f32, 1510.0, 2190.0, 3010.0]
                    .into_iter()
                    .map(|hz| (time * hz * TAU).cos() * (-90.0 * time).exp() * 0.12)
                    .sum();
                *frame = [sample; 2];
            }
        }
        let deck = Deck {
            profile: Percussion::Backbeat,
            pcm: &pcm,
            attacks: &attacks,
        };
        let [aligned, shifted] = measure_with_twin(rate, 0..384000, &beats, [deck; 2]);
        assert!(aligned.complete, "{aligned:?}");
        assert_eq!(shifted.windows[0].verdict, Verdict::Failed);
        assert_eq!(shifted.windows[0].sides[1].offsets.len(), 8);
        for (report, expected) in [(&aligned, "passed"), (&shifted, "failed")] {
            let window = Window {
                start_bar: 0,
                sample_rate: rate,
                oracle: serde_json::to_value(&report.windows[0]).expect("oracle window"),
            };
            let receipt = score(&[window]);
            assert_eq!(receipt["status"], expected, "{receipt}");
            assert_eq!(receipt["windows"][0]["common_beat_count"], 8);
        }
    }

    #[kithara::test]
    fn malformed_identity_or_window_geometry_cannot_pass() {
        for (path, replacement) in [
            ("/frames/end", json!(383999)),
            ("/verdict", json!("unknown")),
            ("/verdict", json!({"Unknown":"reason"})),
            ("/sides/0/annotations/1/host", json!(0)),
            ("/sides/1/annotations/1/host", json!(1)),
            ("/sides/1/offsets/0", Value::Null),
        ] {
            let mut input = window(0, 0, 0);
            *input.oracle.pointer_mut(path).expect("fixture field") = replacement;
            assert_eq!(score(&[input])["status"], "indeterminate", "{path}");
        }
    }
}
