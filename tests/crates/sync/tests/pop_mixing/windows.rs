use std::{collections::BTreeMap, num::NonZeroU32, ops::Range};

use kithara::{
    platform::time::Duration,
    signal::{AudioSpec, rescale_frame_ceil},
};
use kithara_integration_tests::cochlea::phase::{Deck, Percussion, measure_phase};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const BEATS_PER_WINDOW: u64 = 16;
const MIN_COMMON_ATTACKS: usize = 4;
const SIDE_LIMIT_MS: f64 = 7.5;
const MUTUAL_LIMIT_MS: f64 = 15.0;

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Window {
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

fn frame_p95(offsets: &[i64]) -> u64 {
    let mut ordered: Vec<_> = offsets.iter().map(|offset| offset.unsigned_abs()).collect();
    ordered.sort_unstable();
    ordered[(ordered.len() * 95).div_ceil(100) - 1]
}

fn milliseconds(frames: i64, rate: u32) -> f64 {
    serde_json::Number::from(frames)
        .as_f64()
        .expect("finite integer frames")
        * 1000.0
        / f64::from(rate)
}

fn unique_owner<I: Iterator<Item = (i64, i64)>>(
    annotations: I,
    candidate: i64,
    beat: i64,
    rate: u32,
) -> bool {
    let mut owners =
        annotations.filter(|&(_, consumed)| consumed.abs_diff(candidate) <= u64::from(rate) / 12);
    owners.next().map(|(host, _)| host) == Some(beat) && owners.next().is_none()
}

fn side_offsets(side: &Value, window: &Window) -> Result<Vec<(i64, i64)>, &'static str> {
    if !matches!(side["profile"].as_str(), Some("Kick" | "Backbeat")) {
        return Err("profile");
    }
    let notes = side["annotations"].as_array().ok_or("annotations")?;
    let offsets = side["offsets"].as_array().ok_or("offsets")?;
    let candidates: Vec<_> = side["candidates"]
        .as_array()
        .ok_or("candidates")?
        .iter()
        .map(Value::as_i64)
        .collect::<Option<_>>()
        .ok_or("candidates")?;
    if !side["inverted"].as_array().ok_or("inverted")?.is_empty() {
        return Err("inverted");
    }
    if notes.len() != offsets.len()
        || candidates.len() != notes.len()
        || !candidates.windows(2).all(|pair| pair[0] < pair[1])
    {
        return Err("unmatched_offsets");
    }
    if notes.len() < MIN_COMMON_ATTACKS {
        return Err("sparse");
    }
    let start = window.oracle["frames"]["start"].as_i64().ok_or("frames")?;
    let end = window.oracle["frames"]["end"].as_i64().ok_or("frames")?;
    let period = i64::from(window.sample_rate) / 2;
    let mut measured = Vec::with_capacity(notes.len());
    let mut previous = None;
    for (note, offset) in notes.iter().zip(offsets) {
        let beat = note["host"].as_i64().ok_or("host_beat")?;
        let source = note["source"].as_u64().ok_or("source")?;
        let consumed = note["consumed"].as_i64().ok_or("consumed")?;
        if !(start..end).contains(&beat)
            || beat % period != 0
            || previous
                .is_some_and(|(host, raw, pcm)| host >= beat || raw >= source || pcm >= consumed)
        {
            return Err("annotation_order");
        }
        let offset = offset.as_i64().ok_or("offset")?;
        let candidate = beat.checked_add(offset).ok_or("offset")?;
        if !candidates.contains(&candidate) {
            return Err("candidate_offset");
        }
        let annotations = notes
            .iter()
            .filter_map(|note| Some((note["host"].as_i64()?, note["consumed"].as_i64()?)));
        if !unique_owner(annotations, candidate, beat, window.sample_rate) {
            return Err("candidate_owner");
        }
        previous = Some((beat, source, consumed));
        measured.push((beat, offset));
    }
    let offsets: Vec<_> = measured.iter().map(|&(_, offset)| offset).collect();
    if side["p95"].as_u64() != Some(frame_p95(&offsets)) {
        return Err("side_p95");
    }
    Ok(measured)
}

fn measure_window(window: &Window) -> Result<Measurements, &'static str> {
    if !matches!(window.sample_rate, 44_100 | 48_000) {
        return Err("sample_rate");
    }
    let start = window.oracle["frames"]["start"].as_u64().ok_or("frames")?;
    let end = window.oracle["frames"]["end"].as_u64().ok_or("frames")?;
    if end.checked_sub(start) != Some(BEATS_PER_WINDOW * u64::from(window.sample_rate) / 2) {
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
    let mut mutual = Vec::new();
    for (beat, offset) in &left {
        if let Some((_, other)) = right.iter().find(|(host, _)| host == beat) {
            mutual.push(other.checked_sub(*offset).ok_or("mutual_offset")?);
        }
    }
    if mutual.len() < MIN_COMMON_ATTACKS {
        return Err("insufficient_common_beats");
    }
    let published: Vec<_> = window.oracle["mutual"]
        .as_array()
        .ok_or("mutual")?
        .iter()
        .map(Value::as_i64)
        .collect::<Option<_>>()
        .ok_or("mutual")?;
    if mutual != published || window.oracle["mutual_p95"].as_u64() != Some(frame_p95(&mutual)) {
        return Err("mutual_evidence");
    }
    for field in ["min_kick_correlation", "min_kick_host_correlation"] {
        let correlation = window.oracle.get(field).ok_or("correlation")?;
        if correlation.is_null() {
            continue;
        }
        let value = correlation.as_f64().ok_or("correlation")?;
        if !(-1.0..=1.0).contains(&value) || value < 0.0 && window.oracle["verdict"] == "Passed" {
            return Err("correlation");
        }
    }
    Ok(Measurements {
        left: left
            .into_iter()
            .map(|(_, offset)| milliseconds(offset, window.sample_rate))
            .collect(),
        right: right
            .into_iter()
            .map(|(_, offset)| milliseconds(offset, window.sample_rate))
            .collect(),
        mutual: mutual
            .into_iter()
            .map(|offset| milliseconds(offset, window.sample_rate))
            .collect(),
    })
}

fn check_overlap(window: &Window, frames: &Range<i64>) {
    let qualified = matches!(window.oracle["verdict"].as_str(), Some("Passed" | "Failed"));
    let context = i64::from(window.sample_rate / 1000) * 7;
    for side in window.oracle["sides"].as_array().expect("oracle sides") {
        for candidate in side["candidates"].as_array().expect("oracle candidates") {
            let candidate = candidate.as_i64().expect("candidate frame");
            assert!(
                frames.contains(&candidate),
                "candidate outside captured overlap"
            );
            if qualified {
                assert!(
                    candidate > frames.start && frames.end - candidate >= context,
                    "candidate lacks native PCM context"
                );
            }
        }
        for note in side["annotations"].as_array().expect("oracle annotations") {
            if let Some(consumed) = note["consumed"].as_i64() {
                assert!(
                    frames.contains(&consumed),
                    "consumed position outside captured overlap"
                );
            }
        }
    }
}

pub(super) fn check_coverage(windows: &[Window], rate: u32, frames: Range<i64>) {
    if windows.is_empty() {
        return;
    }
    assert!(matches!(rate, 44_100 | 48_000));
    assert!(frames.start >= 0 && frames.start < frames.end);
    let period = i64::from(rate) / 2;
    let beats: Vec<_> = (frames.start / period..=frames.end / period + 1)
        .map(|beat| beat * period)
        .collect();
    let empty = Deck {
        profile: Percussion::Backbeat,
        pcm: &[],
        attacks: &[],
    };
    let expected = measure_phase(rate, frames.clone(), &beats, &[empty; 2]);
    assert_eq!(windows.len(), expected.windows.len(), "every oracle window");
    for (actual, expected) in windows.iter().zip(expected.windows) {
        assert_eq!(actual.sample_rate, rate);
        check_overlap(actual, &frames);
        assert_eq!(
            actual.oracle["frames"]["start"].as_i64(),
            Some(expected.frames.start)
        );
        assert_eq!(
            actual.oracle["frames"]["end"].as_i64(),
            Some(expected.frames.end)
        );
    }
}

pub(super) fn check_sources(windows: &[Window], sources: [&Value; 2]) {
    if windows.is_empty() {
        return;
    }
    for (deck, source) in sources.into_iter().enumerate() {
        let rate = u32::try_from(source["sample_rate"].as_u64().expect("source sample rate"))
            .expect("source rate fits u32");
        let spec = AudioSpec::mono(NonZeroU32::new(rate).expect("nonzero source rate"));
        let origin =
            Duration::try_from_secs_f64(source["media_origin_s"].as_f64().expect("media origin"))
                .expect("finite nonnegative media origin");
        let origin = spec.frame_at(origin).expect("decoded origin frame");
        let extent = source["extent_frames"].as_u64().expect("source extent");
        let media_frames = extent
            .checked_sub(origin)
            .expect("origin within source extent");
        assert!(media_frames > 0, "source has a media interval");
        for window in windows {
            let rate = NonZeroU32::new(window.sample_rate).expect("oracle rate");
            let end = rescale_frame_ceil(media_frames, spec.sample_rate, rate)
                .expect("exclusive oracle frame endpoint");
            for note in window.oracle["sides"][deck]["annotations"]
                .as_array()
                .expect("annotations")
            {
                let frame = note["source"].as_u64().expect("annotated source frame");
                assert!(frame < end, "attack outside measured source extent");
            }
        }
    }
}

fn shared_evidence(windows: &[Window]) -> Result<(), &'static str> {
    let Some(first) = windows.first() else {
        return Ok(());
    };
    for deck in 0..2 {
        let mut known: BTreeMap<i64, (&Value, Option<&Value>)> = BTreeMap::new();
        for window in windows {
            if window.sample_rate != first.sample_rate {
                return Err("sample_rate");
            }
            let side = &window.oracle["sides"][deck];
            if side["profile"] != first.oracle["sides"][deck]["profile"] {
                return Err("conflicting_profile");
            }
            let notes = side["annotations"].as_array().ok_or("annotations")?;
            let offsets = side["offsets"].as_array().ok_or("offsets")?;
            for (index, note) in notes.iter().enumerate() {
                let host = note["host"].as_i64().ok_or("host_beat")?;
                let offset = offsets.get(index);
                if let Some((previous, existing)) = known.get_mut(&host) {
                    if *previous != note {
                        return Err("conflicting_annotation");
                    }
                    if let (Some(before), Some(after)) = (*existing, offset)
                        && before != after
                    {
                        return Err("conflicting_offset");
                    }
                    if existing.is_none() {
                        *existing = offset;
                    }
                } else {
                    known.insert(host, (note, offset));
                }
            }
        }
        for window in windows {
            let start = window.oracle["frames"]["start"].as_i64().ok_or("frames")?;
            let end = window.oracle["frames"]["end"].as_i64().ok_or("frames")?;
            if start >= end {
                return Err("frames");
            }
            let side = &window.oracle["sides"][deck];
            let notes = side["annotations"].as_array().ok_or("annotations")?;
            let actual: Vec<_> = notes
                .iter()
                .map(|note| note["host"].as_i64())
                .collect::<Option<_>>()
                .ok_or("host_beat")?;
            let expected: Vec<_> = known.range(start..end).map(|(&host, _)| host).collect();
            if actual != expected {
                return Err("missing_shared_annotation");
            }
            if window.oracle["verdict"] != "Passed" {
                continue;
            }
            let offsets = side["offsets"].as_array().ok_or("offsets")?;
            for (note, offset) in notes.iter().zip(offsets) {
                let beat = note["host"].as_i64().ok_or("host_beat")?;
                let candidate = beat
                    .checked_add(offset.as_i64().ok_or("offset")?)
                    .ok_or("offset")?;
                let annotations = known.iter().filter_map(|(&host, (note, _))| {
                    note["consumed"].as_i64().map(|consumed| (host, consumed))
                });
                if !unique_owner(annotations, candidate, beat, window.sample_rate) {
                    return Err("candidate_owner");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn score(windows: &[Window]) -> Value {
    let mut receipts = Vec::with_capacity(windows.len());
    let mut pooled = Measurements {
        left: Vec::new(),
        right: Vec::new(),
        mutual: Vec::new(),
    };
    let mut invalid = Vec::new();
    if let Err(reason) = shared_evidence(windows) {
        invalid.push(reason);
    }
    let mut failed = false;
    let mut scored = 0;
    for window in windows {
        failed |= window.oracle["verdict"] == "Failed";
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
    aggregate["incomplete_reasons"] = json!(invalid);
    if failed {
        aggregate["status"] = json!("failed");
        aggregate["reason"] = json!("failed_window");
    } else if !invalid.is_empty() {
        aggregate["status"] = json!("indeterminate");
        aggregate["reason"] = json!(invalid.join(", "));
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
    use std::{f32::consts::TAU, ops::Range, panic::catch_unwind};

    use kithara_integration_tests::cochlea::phase::{
        Attack, Deck, Percussion, Side, Verdict, Window as OracleWindow, measure_with_twin,
    };
    use serde_json::{Value, from_value, json};

    use super::{Window, check_coverage, check_sources, frame_p95, score};

    fn side(hosts: &[i64], offsets: Vec<i64>) -> Side {
        let annotations = hosts
            .iter()
            .map(|&host| Attack {
                source: u64::try_from(host).expect("nonnegative Host frame"),
                consumed: Some(host),
                host,
            })
            .collect();
        let candidates = hosts
            .iter()
            .zip(&offsets)
            .map(|(host, offset)| host + offset)
            .collect();
        let p95 = (!offsets.is_empty()).then(|| frame_p95(&offsets));
        Side {
            profile: Percussion::Backbeat,
            annotations,
            offsets,
            candidates,
            inverted: Vec::new(),
            p95,
        }
    }

    fn input(frames: Range<i64>, sides: [Side; 2], verdict: Verdict) -> Window {
        let mutual: Vec<_> = sides[0]
            .annotations
            .iter()
            .zip(&sides[0].offsets)
            .filter_map(|(a, x)| {
                sides[1]
                    .annotations
                    .iter()
                    .zip(&sides[1].offsets)
                    .find(|(b, _)| b.host == a.host)
                    .map(|(_, y)| y - x)
            })
            .collect();
        let mutual_p95 = (!mutual.is_empty()).then(|| frame_p95(&mutual));
        let oracle = OracleWindow {
            frames,
            sides,
            mutual,
            mutual_p95,
            min_kick_correlation: None,
            min_kick_host_correlation: None,
            verdict,
        };
        Window {
            sample_rate: 48_000,
            oracle: serde_json::to_value(oracle).expect("oracle window"),
        }
    }

    fn window(first_beat: u32, left: i32, right: i32) -> Window {
        let start = i64::from(first_beat) * 24_000;
        let hosts: Vec<_> = (0..16)
            .map(|beat| start + i64::from(beat) * 24_000)
            .collect();
        let failed = left.unsigned_abs() > 360
            || right.unsigned_abs() > 360
            || (i64::from(right) - i64::from(left)).unsigned_abs() > 720;
        input(
            start..start + 384_000,
            [
                side(&hosts, vec![i64::from(left); 16]),
                side(&hosts, vec![i64::from(right); 16]),
            ],
            if failed {
                Verdict::Failed
            } else {
                Verdict::Passed
            },
        )
    }

    #[kithara::test]
    fn signed_receipts_and_exact_limits_pass() {
        let windows = [window(4, 360, -360), window(20, -96, 96)];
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
        let hosts = [0, 4].map(|first| {
            (first..first + 8)
                .map(|beat| i64::from(beat) * 24_000)
                .collect::<Vec<_>>()
        });
        let sides =
            [0, 1].map(|i| side(&hosts[i], hosts[i].iter().map(|host| host / 2000).collect()));
        let receipt = score(&[input(0..384_000, sides, Verdict::Passed)]);
        assert_eq!(receipt["status"], "passed");
        assert_eq!(receipt["windows"][0]["common_beat_count"], 4);
        assert_eq!(receipt["windows"][0]["mutual_abs_p95_ms"], 0.0);
    }

    #[kithara::test]
    fn four_common_attacks_suffice_but_disjoint_annotations_do_not() {
        let hosts: Vec<_> = (0..4).map(|beat| i64::from(beat) * 96_000).collect();
        let sides = [side(&hosts, vec![0; 4]), side(&hosts, vec![0; 4])];
        assert_eq!(
            score(&[input(0..384_000, sides, Verdict::Passed)])["status"],
            "passed"
        );
        let shifted: Vec<_> = hosts.iter().map(|host| host + 24_000).collect();
        let sides = [side(&hosts, vec![0; 4]), side(&shifted, vec![0; 4])];
        let receipt = score(&[input(0..384_000, sides, Verdict::Passed)]);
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
    fn failed_windows_survive_incomplete_evidence() {
        let mut sparse = window(16, 0, 0);
        sparse.oracle["sides"][0]["annotations"] = json!([]);
        sparse.oracle["sides"][0]["offsets"] = json!([]);
        let receipt = score(&[window(0, 960, 0), sparse]);
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["windows"][0]["status"], "failed");
        assert_eq!(receipt["windows"][1]["status"], "indeterminate");
        assert_eq!(receipt["aggregate"]["scored_window_count"], 1);
        assert!(
            !receipt["aggregate"]["incomplete_reasons"]
                .as_array()
                .expect("reasons")
                .is_empty()
        );
        assert_eq!(score(&[])["status"], "indeterminate");
    }

    #[kithara::test]
    fn a_failed_window_survives_a_passing_pooled_percentile() {
        let hosts: Vec<_> = (16..32).map(|beat| i64::from(beat) * 24_000).collect();
        let mut offsets = vec![0; 16];
        offsets[15] = -768;
        let failed = input(
            384_000..768_000,
            [side(&hosts, vec![0; 16]), side(&hosts, offsets)],
            Verdict::Failed,
        );
        let receipt = score(&[window(0, 0, 0), failed]);
        assert_eq!(receipt["windows"][0]["status"], "passed");
        assert_eq!(receipt["windows"][1]["mutual_abs_p95_ms"], 16.0);
        assert_eq!(receipt["aggregate"]["mutual_abs_p95_ms"], 0.0);
        assert_eq!(receipt["aggregate"]["scored_window_count"], 2);
        assert_eq!(receipt["status"], "failed");
    }

    #[kithara::test]
    fn every_sliding_window_preserves_a_late_twenty_ms_failure() {
        let windows: Vec<_> = (4..=8)
            .map(|first| {
                let start = i64::from(first) * 24_000;
                let hosts: Vec<_> = (0..16)
                    .map(|beat| start + i64::from(beat) * 24_000)
                    .filter(|&host| host > 96_000)
                    .collect();
                let offsets: Vec<_> = hosts
                    .iter()
                    .map(|&host| if host == 504_000 { 960 } else { 0 })
                    .collect();
                let failed = offsets.contains(&960);
                input(
                    start..start + 384_000,
                    [side(&hosts, vec![0; hosts.len()]), side(&hosts, offsets)],
                    if failed {
                        Verdict::Failed
                    } else {
                        Verdict::Passed
                    },
                )
            })
            .collect();
        check_coverage(&windows, 48_000, 96_000..576_000);
        assert!(catch_unwind(|| check_coverage(&windows[..1], 48_000, 96_000..576_000)).is_err());
        let receipt = score(&windows);
        assert_eq!(receipt["windows"][0]["status"], "passed");
        assert_eq!(receipt["windows"][4]["status"], "failed");
        assert_eq!(receipt["status"], "failed");
    }

    #[kithara::test]
    fn full_overlap_bounds_preserve_early_attacks_at_internal_boundaries() {
        let invalid: Vec<_> = (4..=8).map(|first| window(first, -96, -96)).collect();
        assert!(catch_unwind(|| check_coverage(&invalid, 48_000, 96_000..576_000)).is_err());
        let mut outside: Vec<_> = (4..=8).map(|first| window(first, 96, 96)).collect();
        outside[0].oracle["sides"][0]["annotations"][0]["consumed"] = json!(95_999);
        assert!(catch_unwind(|| check_coverage(&outside, 48_000, 96_000..576_000)).is_err());
        let valid: Vec<_> = (4..=8)
            .map(|first| {
                let start = i64::from(first) * 24_000;
                let hosts: Vec<_> = (0..16)
                    .map(|beat| start + i64::from(beat) * 24_000)
                    .filter(|&host| host > 96_000)
                    .collect();
                input(
                    start..start + 384_000,
                    [
                        side(&hosts, vec![-96; hosts.len()]),
                        side(&hosts, vec![-96; hosts.len()]),
                    ],
                    Verdict::Passed,
                )
            })
            .collect();
        check_coverage(&valid, 48_000, 96_000..576_000);
        assert_eq!(score(&valid)["status"], "passed");
        assert!(
            valid[1].oracle["sides"][0]["candidates"][0]
                .as_i64()
                .expect("candidate")
                < valid[1].oracle["frames"]["start"]
                    .as_i64()
                    .expect("window start")
        );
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
        let mut pcm = vec![[0.0_f32; 2]; 384_000];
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
        let [aligned, shifted] = measure_with_twin(rate, 0..384_000, &beats, [deck; 2]);
        assert!(aligned.complete, "{aligned:?}");
        assert_eq!(shifted.windows[0].verdict, Verdict::Failed);
        assert_eq!(shifted.windows[0].sides[1].offsets.len(), 8);
        for (report, expected) in [(&aligned, "passed"), (&shifted, "failed")] {
            let window = Window {
                sample_rate: rate,
                oracle: serde_json::to_value(&report.windows[0]).expect("oracle window"),
            };
            let receipt = score(&[window]);
            assert_eq!(receipt["status"], expected, "{receipt}");
            assert_eq!(receipt["windows"][0]["common_beat_count"], 8);
        }
    }

    #[kithara::test]
    fn consumed_candidate_ownership_uses_the_native_radius() {
        for (consumed, expected) in [(124_096, "passed"), (124_097, "indeterminate")] {
            let mut input = window(4, 96, 96);
            input.oracle["sides"][0]["annotations"][1]["consumed"] = json!(consumed);
            assert_eq!(score(&[input])["status"], expected);
        }
    }

    #[kithara::test]
    fn shared_host_beats_cannot_change_across_windows() {
        let matching = [window(4, 96, 96), window(5, 96, 96)];
        check_coverage(&matching, 48_000, 96_000..504_000);
        assert_eq!(score(&matching)["status"], "passed");
        let contradictory = [window(4, 96, 96), window(5, 192, 192)];
        check_coverage(&contradictory, 48_000, 96_000..504_000);
        assert_eq!(score(&contradictory)["status"], "indeterminate");
        for field in ["source", "consumed"] {
            let mut inputs = [window(4, 96, 96), window(5, 96, 96)];
            inputs[1].oracle["sides"][0]["annotations"][0][field] = json!(120_001);
            assert_eq!(score(&inputs)["status"], "indeterminate", "{field}");
        }
    }

    #[kithara::test]
    fn source_coordinates_use_recorded_extent_rate_and_media_origin() {
        let source = json!({"sample_rate":48000, "media_origin_s":0.0, "extent_frames":1440000});
        let mut valid = window(4, 96, 96);
        check_sources(&[window(4, 96, 96)], [&source, &source]);
        valid.oracle["sides"][0]["annotations"][15]["source"] = json!(2_880_000);
        assert!(catch_unwind(|| check_sources(&[valid], [&source, &source])).is_err());
        let native = json!({"sample_rate":44100, "media_origin_s":0.1, "extent_frames":1327410});
        let mut before_end = window(4, 96, 96);
        before_end.oracle["sides"][0]["annotations"][15]["source"] = json!(1_439_999);
        check_sources(&[before_end], [&native, &source]);
        let mut at_end = window(4, 96, 96);
        at_end.oracle["sides"][0]["annotations"][15]["source"] = json!(1_440_000);
        assert!(catch_unwind(|| check_sources(&[at_end], [&native, &source])).is_err());
    }

    #[kithara::test]
    fn fractional_nanosecond_origin_keeps_eof_exclusive() {
        let source = json!({"sample_rate":48000, "media_origin_s":1105.0/48000.0,
            "extent_frames":1440000});
        let mut before_end = window(4, 96, 96);
        before_end.oracle["sides"][0]["annotations"][15]["source"] = json!(1_438_894);
        check_sources(&[before_end], [&source, &source]);
        let mut at_end = window(4, 96, 96);
        at_end.oracle["sides"][0]["annotations"][15]["source"] = json!(1_438_895);
        assert!(catch_unwind(|| check_sources(&[at_end], [&source, &source])).is_err());
    }

    #[kithara::test]
    fn incomplete_or_contradictory_native_receipts_cannot_pass() {
        for path in [
            "/sides/0/profile",
            "/sides/0/candidates",
            "/sides/0/inverted",
            "/sides/0/p95",
            "/sides/0/annotations/0/source",
            "/sides/0/annotations/0/consumed",
            "/mutual",
            "/mutual_p95",
            "/min_kick_correlation",
            "/min_kick_host_correlation",
        ] {
            let mut input = window(0, 0, 0);
            *input.oracle.pointer_mut(path).expect("fixture field") = Value::Null;
            if path.starts_with("/min_kick_") {
                input
                    .oracle
                    .as_object_mut()
                    .expect("oracle")
                    .remove(&path[1..]);
            }
            assert_eq!(score(&[input])["status"], "indeterminate", "{path}");
        }
        for (path, replacement) in [
            ("/frames/end", json!(383_999)),
            ("/verdict", json!("unknown")),
            ("/verdict", json!({"Unknown":"reason"})),
            ("/sides/0/annotations/1/source", json!(0)),
            ("/sides/0/annotations/1/host", json!(0)),
            ("/sides/0/annotations/1/consumed", json!(0)),
            ("/sides/0/inverted", json!([24_000])),
            ("/sides/0/p95", json!(1)),
            ("/sides/0/candidates/0", json!(-1)),
            ("/mutual/0", json!(1)),
            ("/mutual_p95", json!(1)),
            ("/min_kick_correlation", json!(-0.5)),
            ("/min_kick_host_correlation", json!(-0.5)),
        ] {
            let mut input = window(0, 0, 0);
            *input.oracle.pointer_mut(path).expect("fixture field") = replacement;
            assert_eq!(score(&[input])["status"], "indeterminate", "{path}");
        }
    }
}
