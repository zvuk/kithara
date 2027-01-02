use std::{
    io::Cursor,
    iter::once,
    num::{NonZeroU32, NonZeroU64},
};

use clap::Parser;
use kithara::{
    analysis::{
        AnalysisError, AnalysisFingerprint, AnalysisOutcome, AnalysisProgress, AnalysisToken,
        BeatArtifact, BeatSnapshot, BeatState, Bucket, JsonFields, KeyEstimate, Mode, MusicalKey,
        PitchClass, RangeSet, TrackAnalysis, Waveform,
    },
    decode::DecoderBackend,
    platform::{CancelScope, time::Duration},
};
use kithara_test_fixtures::assets;
use serde_json::{Value, json};

use super::{binary, json_file, json_line};
use crate::{
    Args, Batch,
    analysis::{Engine, jobs},
    input::{Artifact, Track, decoder_backend, json_fields},
};

fn publication() -> AnalysisProgress {
    let beat = BeatSnapshot::new(
        BeatArtifact::new(
            120.0,
            vec![
                (0, Some(0.8)),
                (24_000, None),
                (48_000, Some(0.6)),
                (72_000, Some(0.9)),
            ],
            vec![(0, Some(0.7))],
        ),
        BeatState::Final,
        once(36_000..40_000).collect(),
    );
    let waveform = Waveform::try_new(
        vec![
            Bucket::new([0.1, 0.4, 0.2, 0.6], [0.8, 0.2, 0.3, 1.0]),
            Bucket::new([0.8, 0.2, 0.3, 1.0], [0.1, 0.4, 0.2, 0.6]),
        ],
        NonZeroU64::new(640).expect("span"),
    )
    .expect("waveform");
    let key = KeyEstimate::new(
        MusicalKey {
            tonic: PitchClass::A,
            mode: Mode::Minor,
        },
        0.71,
    )
    .expect("key");
    let analysis = TrackAnalysis::builder()
        .token(AnalysisToken::from("t1"))
        .source_sample_rate(NonZeroU32::new(48_000).expect("rate"))
        .media_origin(Duration::ZERO)
        .extent(96_000)
        .coverage(RangeSet::from_iter(once(0..96_000)))
        .settled(true)
        .revision(0)
        .fingerprint(
            AnalysisFingerprint::builder()
                .waveform("wave:fold10:v3")
                .beat("beat:test")
                .key("key:test")
                .build(),
        )
        .beat(beat)
        .waveform(waveform)
        .key(key)
        .build();
    AnalysisProgress::try_from(analysis).expect("settled analysis")
}

fn track() -> Track {
    Track {
        id: "t1".to_owned(),
        src: "/music/one.flac".to_owned(),
    }
}

fn selected() -> JsonFields {
    json_fields(&[
        Artifact::Waveform,
        Artifact::Beat,
        Artifact::Key,
        Artifact::Energy,
        Artifact::Loudness,
        Artifact::Bounds,
    ])
}

#[kithara::test]
fn full_record_preserves_every_artifact_and_confidence() {
    let progress = publication();
    let analysis = progress.analysis().clone();
    let record: Value = serde_json::from_slice(
        &json_line(
            &track(),
            &Ok(AnalysisOutcome::Complete(progress)),
            selected(),
            DecoderBackend::Symphonia,
        )
        .expect("encode"),
    )
    .expect("json");
    assert_eq!(record["id"], "t1");
    assert_eq!(record["src"], "/music/one.flac");
    assert_eq!(record["status"], "complete");
    assert_eq!(record["decoder_backend"], "symphonia");
    assert_eq!(record["source"]["sample_rate"], 48_000);
    assert_eq!(record["source"]["media_origin_s"], 0.0);
    assert_eq!(record["source"]["extent_frames"], 96_000);
    assert_eq!(record["coverage"], json!([[0, 96_000]]));
    assert_eq!(record["missing"], json!([]));
    assert_eq!(record["fingerprint"]["waveform"], "wave:fold10:v3");
    assert_eq!(record["fingerprint"]["beat"], "beat:test");
    assert_eq!(record["fingerprint"]["key"], "key:test");
    assert_eq!(record["beat"]["bpm"], 120.0);
    assert!(record["grid"].is_object());
    assert!(record["grid_support"]["clean_spans"].is_array());
    assert_eq!(record["analysis"]["id"], "t1");
    assert_eq!(record["analysis"]["sr"], 48_000);
    assert_eq!(record["analysis"]["origin"], 0.0);
    assert_eq!(record["analysis"]["extent"], 96_000);
    assert_eq!(record["analysis"]["complete"], true);
    assert_eq!(record["analysis"]["beat_confidence"], json!(0.7500038));
    assert_eq!(record["analysis"]["key"]["camelot"], "8A");
    assert_eq!(record["analysis"]["key"]["strength"], json!(0.71));
    assert!(record["analysis"]["waveform"].is_object());
    assert!(record["analysis"]["grid"].is_object());
    assert!(record.get("grid_unavailable").is_none());
    let restored = TrackAnalysis::from_json(
        &serde_json::to_string(&record["analysis"]).expect("analysis json"),
    )
    .expect("json v1");
    assert_eq!(restored.token().as_str(), analysis.token().as_str());
    assert!(restored.waveform().is_some());
    assert!(restored.grid().is_some());
    assert_eq!(restored.musical_key().expect("key").camelot(), "8A");
}

#[kithara::test]
fn directory_json_round_trips_through_from_json() {
    let progress = publication();
    let bytes = json_file(
        &track(),
        &Ok(AnalysisOutcome::Complete(progress)),
        selected(),
    )
    .expect("encode")
    .expect("settled document");
    let text = String::from_utf8(bytes).expect("utf8");
    let restored = TrackAnalysis::from_json(&text).expect("json v1");
    assert_eq!(restored.token().as_str(), "t1");
    assert!(restored.is_complete());
    assert!(restored.waveform().is_some());
    assert!(restored.grid().is_some());
    assert_eq!(restored.musical_key().expect("key").camelot(), "8A");
}

#[kithara::test]
fn failures_and_cancellations_never_export_the_last_publication() {
    let cases = [
        (
            AnalysisOutcome::Failed {
                error: AnalysisError::Empty,
                last: Some(publication()),
            },
            "failed",
        ),
        (
            AnalysisOutcome::Cancelled {
                last: Some(publication()),
            },
            "cancelled",
        ),
    ];
    for (outcome, status) in cases {
        let record: Value = serde_json::from_slice(
            &json_line(
                &track(),
                &Ok(outcome),
                selected(),
                DecoderBackend::default(),
            )
            .expect("encode"),
        )
        .expect("json");
        assert_eq!(record["status"], status);
        assert_eq!(
            record.as_object().expect("object").len(),
            if status == "failed" { 4 } else { 3 }
        );
        assert!(record.get("analysis").is_none());
        if status == "failed" {
            assert_eq!(record["error"], AnalysisError::Empty.to_string());
        }
    }
}

#[kithara::test]
fn failed_and_cancelled_directory_json_writes_no_document() {
    for outcome in [
        AnalysisOutcome::Failed {
            error: AnalysisError::Empty,
            last: Some(publication()),
        },
        AnalysisOutcome::Cancelled {
            last: Some(publication()),
        },
    ] {
        assert!(
            json_file(&track(), &Ok(outcome), selected())
                .expect("encode")
                .is_none()
        );
    }
}

#[kithara::test]
fn incomplete_record_keeps_gaps_and_an_unmapped_origin() {
    let analysis = TrackAnalysis::builder()
        .token(AnalysisToken::from("t1"))
        .source_sample_rate(NonZeroU32::new(44_100).expect("rate"))
        .extent(100)
        .coverage(RangeSet::from_iter([0..20, 40..100]))
        .revision(0)
        .settled(true)
        .build();
    let progress = AnalysisProgress::try_from(analysis).expect("settled");
    let record: Value = serde_json::from_slice(
        &json_line(
            &track(),
            &Ok(AnalysisOutcome::Incomplete(progress)),
            selected(),
            DecoderBackend::default(),
        )
        .expect("encode"),
    )
    .expect("json");
    assert_eq!(record["status"], "incomplete");
    assert_eq!(record["analysis"]["missing"], json!([[20, 40]]));
    assert!(record["analysis"].get("origin").is_none());
    assert!(record["analysis"].get("grid").is_none());
    assert!(record["grid_unavailable"].as_str().is_some());
    assert!(record["analysis"].get("key").is_none());
    assert!(record["analysis"].get("waveform").is_none());
}

#[kithara::test]
fn an_incomplete_binary_record_reads_back_with_the_json_missing_ranges() {
    let analysis = TrackAnalysis::builder()
        .token(AnalysisToken::from("t1"))
        .source_sample_rate(NonZeroU32::new(44_100).expect("rate"))
        .extent(100)
        .coverage(RangeSet::from_iter([0..20, 40..100]))
        .revision(0)
        .settled(true)
        .build();
    let outcome = Ok(AnalysisOutcome::Incomplete(
        AnalysisProgress::try_from(analysis).expect("settled"),
    ));
    let record: Value = serde_json::from_slice(
        &json_line(&track(), &outcome, selected(), DecoderBackend::default()).expect("json"),
    )
    .expect("record");
    let bytes = binary(&track(), &outcome, selected(), false)
        .expect("encode")
        .expect("a settled pass has a document");

    let document = TrackAnalysis::try_from(bytes.as_slice()).expect("an analysis document");
    assert!(document.is_settled());
    assert!(!document.is_complete());
    let missing: Vec<[u64; 2]> = document
        .missing()
        .iter()
        .map(|range| [range.start, range.end])
        .collect();
    assert_eq!(json!(missing), record["analysis"]["missing"]);
    assert_eq!(document.token().as_str(), "t1");
}

#[kithara::test]
fn failed_and_cancelled_passes_have_no_binary_record() {
    for outcome in [
        AnalysisOutcome::Failed {
            error: AnalysisError::Empty,
            last: Some(publication()),
        },
        AnalysisOutcome::Cancelled {
            last: Some(publication()),
        },
    ] {
        assert!(
            binary(&track(), &Ok(outcome), selected(), false)
                .expect("encode")
                .is_none()
        );
    }
}

#[kithara::test]
fn binary_omits_raw_beats_unless_requested() {
    let progress = publication();
    let outcome = Ok(AnalysisOutcome::Complete(progress));
    let without = binary(&track(), &outcome, selected(), false)
        .expect("encode")
        .expect("document");
    let with = binary(&track(), &outcome, selected(), true)
        .expect("encode")
        .expect("document");
    let omitted = TrackAnalysis::try_from(without.as_slice()).expect("document");
    let included = TrackAnalysis::try_from(with.as_slice()).expect("document");
    assert!(omitted.beat().is_none());
    assert!(omitted.grid().is_some());
    assert!(included.beat().is_some());
}

#[kithara::test]
fn json_fields_follow_the_selected_artifacts() {
    assert_eq!(
        json_fields(&[Artifact::Beat]),
        JsonFields::PROVENANCE | JsonFields::GRID | JsonFields::BEAT_CONFIDENCE
    );
    assert_eq!(
        json_fields(&[Artifact::Key]),
        JsonFields::PROVENANCE | JsonFields::KEY
    );
    assert_eq!(
        json_fields(&[Artifact::Bounds]),
        JsonFields::PROVENANCE | JsonFields::BOUNDS
    );
    assert_eq!(
        json_fields(&[
            Artifact::Beat,
            Artifact::Key,
            Artifact::Energy,
            Artifact::Loudness,
            Artifact::Bounds
        ]),
        JsonFields::PROVENANCE
            | JsonFields::GRID
            | JsonFields::BEAT_CONFIDENCE
            | JsonFields::KEY
            | JsonFields::ENERGY
            | JsonFields::LOUDNESS
            | JsonFields::BOUNDS
    );
}

#[kithara::test(tokio, native)]
async fn silence_has_a_null_key_and_the_key_fingerprint() {
    let path = assets::signal_wav_silence_1s().path().expect("fixture");
    let args = Args::try_parse_from([
        "analyze",
        "--artifacts",
        "key",
        path.to_str().expect("path"),
    ])
    .expect("args");
    let batch = Batch::try_new(args, Cursor::new("")).expect("input");
    let scope = CancelScope::new(None);
    let engine = Engine::try_new(&batch.args, jobs(&batch.args).expect("jobs"), scope.token())
        .expect("engine");
    let result = engine.analyze(&batch.tracks[0]).await;
    let record: Value = serde_json::from_slice(
        &json_line(
            &batch.tracks[0],
            &result,
            json_fields(&batch.args.artifacts),
            decoder_backend(&batch.args),
        )
        .expect("encode"),
    )
    .expect("json");
    assert_eq!(record["status"], "complete");
    let analysis = &record["analysis"];
    let frames = analysis["extent"].as_u64().expect("decoded frames");
    assert!(frames > 0);
    assert!(analysis.get("key").is_none());
    assert!(analysis["tags"]["key"].as_str().is_some());
    assert!(analysis["tags"].get("waveform").is_none());
    assert!(analysis["tags"].get("beat").is_none());
}
