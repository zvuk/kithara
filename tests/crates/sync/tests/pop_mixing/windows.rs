use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const BEATS_PER_WINDOW: usize = 16;
const SIDE_LIMIT_MS: f64 = 7.5;
const MUTUAL_LIMIT_MS: f64 = 15.0;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Window {
    pub(super) start_bar: u32,
    pub(super) left_ms: Vec<f64>,
    pub(super) right_ms: Vec<f64>,
}

#[derive(Clone, Copy)]
struct Scores {
    left: f64,
    right: f64,
    mutual: f64,
}

impl Scores {
    fn failed(self) -> bool {
        self.left > SIDE_LIMIT_MS || self.right > SIDE_LIMIT_MS || self.mutual > MUTUAL_LIMIT_MS
    }
}

fn p95<I: Iterator<Item = f64>>(errors: I) -> f64 {
    let mut errors: Vec<f64> = errors.map(f64::abs).collect();
    errors.sort_by(f64::total_cmp);
    let rank = (errors.len() * 95).div_ceil(100);
    errors[rank - 1]
}

fn measure(left: &[f64], right: &[f64]) -> Scores {
    Scores {
        left: p95(left.iter().copied()),
        right: p95(right.iter().copied()),
        mutual: p95(left.iter().zip(right).map(|(left, right)| left - right)),
    }
}

fn measure_window(window: &Window) -> Result<Scores, &'static str> {
    if window.left_ms.is_empty() || window.right_ms.is_empty() {
        return Err("empty");
    }
    if window.left_ms.len() < BEATS_PER_WINDOW || window.right_ms.len() < BEATS_PER_WINDOW {
        return Err("sparse");
    }
    if window.left_ms.len() != BEATS_PER_WINDOW || window.right_ms.len() != BEATS_PER_WINDOW {
        return Err("not_four_bars");
    }
    if window
        .left_ms
        .iter()
        .chain(&window.right_ms)
        .any(|v| !v.is_finite())
    {
        return Err("nonfinite");
    }
    Ok(measure(&window.left_ms, &window.right_ms))
}

fn report(result: Result<Scores, &'static str>) -> Value {
    let (scores, status, reason) = match result {
        Ok(scores) if scores.failed() => (Some(scores), "failed", Some("above_limit")),
        Ok(scores) => (Some(scores), "passed", None),
        Err(reason) => (None, "indeterminate", Some(reason)),
    };
    json!({
        "status": status,
        "reason": reason,
        "left_abs_p95_ms": scores.map(|s| s.left),
        "right_abs_p95_ms": scores.map(|s| s.right),
        "mutual_abs_p95_ms": scores.map(|s| s.mutual),
    })
}

pub(super) fn score(windows: &[Window]) -> Value {
    let mut receipts = Vec::with_capacity(windows.len());
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut invalid = Vec::new();
    let mut failed = false;
    for window in windows {
        let result = measure_window(window);
        match result {
            Ok(scores) => {
                failed |= scores.failed();
                left.extend_from_slice(&window.left_ms);
                right.extend_from_slice(&window.right_ms);
            }
            Err(reason) if !invalid.contains(&reason) => invalid.push(reason),
            Err(_) => {}
        }
        let mut receipt = report(result);
        receipt["start_bar"] = json!(window.start_bar);
        receipt["left_beat_count"] = json!(window.left_ms.len());
        receipt["right_beat_count"] = json!(window.right_ms.len());
        receipts.push(receipt);
    }
    let pooled = if left.is_empty() {
        Err(if windows.is_empty() {
            "empty"
        } else {
            "invalid_windows"
        })
    } else {
        Ok(measure(&left, &right))
    };
    let mut aggregate = report(pooled);
    if !invalid.is_empty() {
        aggregate["status"] = json!("indeterminate");
        aggregate["reason"] = json!(invalid.join(", "));
    } else if failed {
        aggregate["status"] = json!("failed");
        aggregate["reason"] = json!("above_limit");
    }
    aggregate["window_count"] = json!(windows.len());
    aggregate["scored_window_count"] = json!(left.len() / BEATS_PER_WINDOW);
    aggregate["beat_count"] = json!(left.len());
    json!({
        "status": aggregate["status"],
        "criteria": {
            "bars": 4,
            "beats_per_bar": 4,
            "beats_per_window": BEATS_PER_WINDOW,
            "side_abs_p95_ms_max": SIDE_LIMIT_MS,
            "mutual_abs_p95_ms_max": MUTUAL_LIMIT_MS,
            "mutual_definition": "abs(left_ms - right_ms)",
            "percentile": 95,
            "p95_method": "nearest_rank",
        },
        "windows": receipts,
        "aggregate": aggregate,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, from_value};

    use super::{Window, score};

    fn window(start_bar: u32, left: f64, right: f64) -> Window {
        Window {
            start_bar,
            left_ms: vec![left; 16],
            right_ms: vec![right; 16],
        }
    }

    #[kithara::test]
    fn signed_receipts_and_exact_limits_pass() {
        let windows = [window(1, 7.5, -7.5), window(5, -2.0, 2.0)];
        let receipt = score(&windows);
        assert_eq!(receipt["status"], "passed");
        assert_eq!(receipt["windows"][0]["start_bar"], 1);
        assert_eq!(receipt["windows"][0]["left_abs_p95_ms"], 7.5);
        assert_eq!(receipt["windows"][0]["right_abs_p95_ms"], 7.5);
        assert_eq!(receipt["windows"][0]["mutual_abs_p95_ms"], 15.0);
        assert_eq!(receipt["aggregate"]["mutual_abs_p95_ms"], 15.0);
        let serialized = serde_json::to_value(&windows[0]).expect("Window serializes");
        let decoded: Window = from_value(serialized.clone()).expect("Window deserializes");
        assert_eq!(
            serde_json::to_value(decoded).expect("Window serializes"),
            serialized
        );
    }

    #[kithara::test]
    fn excess_is_failed_per_window_and_aggregate() {
        let receipt = score(&[window(1, 0.0, 0.0), window(5, -7.6, 7.6)]);
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["windows"][0]["status"], "passed");
        assert_eq!(receipt["windows"][1]["status"], "failed");
        assert_eq!(receipt["windows"][1]["left_abs_p95_ms"], 7.6);
        assert_eq!(receipt["windows"][1]["mutual_abs_p95_ms"], 15.2);
        assert_eq!(receipt["aggregate"]["status"], "failed");
        assert_eq!(receipt["aggregate"]["reason"], "above_limit");
    }

    #[kithara::test]
    fn missing_sparse_or_nonfinite_evidence_is_indeterminate() {
        let empty = score(&[]);
        assert_eq!(empty["status"], "indeterminate");
        assert_eq!(empty["aggregate"]["reason"], "empty");
        let empty_window = Window {
            start_bar: 1,
            left_ms: vec![],
            right_ms: vec![],
        };
        assert_eq!(score(&[empty_window])["windows"][0]["reason"], "empty");
        let mut sparse = window(1, 0.0, 0.0);
        sparse.left_ms.truncate(15);
        let mut surplus = window(5, 0.0, 0.0);
        surplus.right_ms.push(0.0);
        let nonfinite = window(9, f64::NAN, f64::INFINITY);
        let receipt = score(&[sparse, surplus, nonfinite]);
        assert_eq!(receipt["status"], "indeterminate");
        assert_eq!(
            receipt["aggregate"]["reason"],
            "sparse, not_four_bars, nonfinite"
        );
        for (index, reason) in ["sparse", "not_four_bars", "nonfinite"].iter().enumerate() {
            assert_eq!(receipt["windows"][index]["reason"], *reason);
            assert_eq!(receipt["windows"][index]["left_abs_p95_ms"], Value::Null);
        }
    }

    #[kithara::test]
    fn incomplete_evidence_cannot_be_diluted_by_valid_windows() {
        let mut sparse = window(5, 0.0, 0.0);
        sparse.left_ms.pop();
        let receipt = score(&[window(1, 20.0, 0.0), sparse]);
        assert_eq!(receipt["status"], "indeterminate");
        assert_eq!(receipt["windows"][0]["status"], "failed");
        assert_eq!(receipt["aggregate"]["scored_window_count"], 1);
        assert_eq!(receipt["aggregate"]["beat_count"], 16);
    }

    #[kithara::test]
    fn a_failed_window_survives_a_passing_pooled_percentile() {
        let mut windows = [window(0, 0.0, 0.0), window(4, 0.0, 0.0)];
        windows[1].right_ms[15] = -16.0;
        let receipt = score(&windows);
        assert_eq!(receipt["windows"][0]["status"], "passed");
        assert_eq!(receipt["windows"][1]["mutual_abs_p95_ms"], 16.0);
        assert_eq!(receipt["aggregate"]["mutual_abs_p95_ms"], 0.0);
        assert_eq!(receipt["aggregate"]["scored_window_count"], 2);
        assert_eq!(receipt["status"], "failed");
    }
}
