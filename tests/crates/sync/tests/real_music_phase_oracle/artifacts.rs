use std::{
    fs, io,
    path::{Path, PathBuf},
};

use kithara_integration_tests::{
    audio_artifact::{AudioArtifactSet, audio_artifact_path},
    cochlea::phase::{Attack, Deck, Percussion, PhaseReport, Verdict, measure_with_twin},
    kithara,
};
use kithara_test_fixtures::analysis_beat_fixtures::{pop_backbeats, pop_controls};
use kithara_test_utils::TestTempDir;
use serde::Serialize;
use serde_json::Value;

use super::deck::ControlDeck;

const ENGINE_ID: &str =
    "kithara-sync-tests deterministic phase listening producer (AudioArtifactSet IEEE-f32 WAV)";
const LISTENING_AWAITING_REVIEW: &str = "rendered_awaiting_human_review";
const STATUS_NOT_RUN: &str = "not run";

#[derive(Serialize)]
struct DeckIdentity {
    profile: Percussion,
    fixture: String,
    provenance: String,
}

#[derive(Serialize)]
struct ListeningArtifactReceipt {
    worst_window: Option<usize>,
    wav_path: PathBuf,
    phase_report: PhaseReport,
    case_id: String,
    cohort: String,
    corpus: String,
    engine: String,
    listening_status: String,
    numeric_verdict: String,
    decks: [DeckIdentity; 2],
    wav_created: bool,
    channels: u16,
    sample_rate: u32,
    frames: u64,
    wav_bytes: u64,
    failed_windows: usize,
    indeterminate_windows: usize,
    passed_windows: usize,
    window_count: usize,
}

struct ProducedArtifact {
    receipt: ListeningArtifactReceipt,
    index_path: PathBuf,
    manifest_path: PathBuf,
    wav_path: PathBuf,
}

#[derive(Serialize)]
struct CorpusReceiptRow {
    reason: Option<String>,
    wav_path: Option<PathBuf>,
    cohort: String,
    corpus: String,
    engine: String,
    listening_status: String,
    numeric_verdict: String,
    status: String,
    inputs: Vec<String>,
}

#[derive(Serialize)]
struct CorpusListeningReceipt {
    engine: String,
    overall_listening_status: String,
    rows: Vec<CorpusReceiptRow>,
    all_numeric_controls_discriminate_20ms: bool,
}

struct ArtifactRequest<'a> {
    incoming: &'a [[f32; 2]],
    outgoing: &'a [[f32; 2]],
    case_id: &'a str,
    cohort: &'a str,
    corpus: &'a str,
    report: PhaseReport,
    decks: [DeckIdentity; 2],
}

fn deck_identity(fixture: &str, profile: Percussion, provenance: &str) -> DeckIdentity {
    DeckIdentity {
        profile,
        fixture: fixture.to_owned(),
        provenance: provenance.to_owned(),
    }
}

fn mix_decks(outgoing: &[[f32; 2]], incoming: &[[f32; 2]]) -> Vec<f32> {
    assert_eq!(
        outgoing.len(),
        incoming.len(),
        "listening mix decks must match in length"
    );
    outgoing
        .iter()
        .zip(incoming)
        .flat_map(|(left, right)| [0.5 * (left[0] + right[0]), 0.5 * (left[1] + right[1])])
        .collect()
}

fn numeric_verdict_label(report: &PhaseReport) -> &'static str {
    if report.complete {
        "passed"
    } else if report
        .windows
        .iter()
        .any(|window| window.verdict == Verdict::Failed)
    {
        "failed"
    } else {
        "indeterminate"
    }
}

fn decode_f32_wav(bytes: &[u8], expected_rate: u32, expected_channels: u16) -> Vec<f32> {
    const HEADER: usize = 44;

    assert!(bytes.len() >= HEADER, "WAV must contain a 44-byte header");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..16], b"WAVEfmt ");
    assert_eq!(
        u32::from_le_bytes(bytes[16..20].try_into().expect("fmt chunk size")),
        16
    );
    assert_eq!(
        u16::from_le_bytes(bytes[20..22].try_into().expect("IEEE float tag")),
        3
    );
    assert_eq!(
        u16::from_le_bytes(bytes[22..24].try_into().expect("channel count")),
        expected_channels
    );
    assert_eq!(
        u32::from_le_bytes(bytes[24..28].try_into().expect("sample rate")),
        expected_rate
    );
    assert_eq!(
        u16::from_le_bytes(bytes[34..36].try_into().expect("bits per sample")),
        32
    );
    assert_eq!(&bytes[36..40], b"data");
    let data_bytes = usize::try_from(u32::from_le_bytes(
        bytes[40..44].try_into().expect("data chunk size"),
    ))
    .expect("WAV data size fits usize");
    assert_eq!(bytes.len(), HEADER + data_bytes);
    let (chunks, remainder) = bytes[HEADER..].as_chunks::<4>();
    assert!(remainder.is_empty(), "WAV payload must hold f32 samples");
    chunks
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

fn produce_listening_artifact(
    root: &Path,
    request: ArtifactRequest<'_>,
) -> io::Result<ProducedArtifact> {
    let ArtifactRequest {
        incoming,
        outgoing,
        case_id,
        cohort,
        corpus,
        report,
        decks,
    } = request;
    let rate = report.rate;
    let frames = u64::try_from(outgoing.len()).expect("frame count fits u64");
    let mixed = mix_decks(outgoing, incoming);

    let set = AudioArtifactSet::new(root, case_id, rate, 2)?;
    let mut recording = set.recording("mix", Some(frames))?;
    recording.push(&mixed).map_err(io::Error::other)?;
    let wav_reader = AudioArtifactSet::finish(recording)?;
    let wav_path = audio_artifact_path(&wav_reader)?;
    let wav_bytes = fs::metadata(&wav_path)?.len();

    let passed_windows = report
        .windows
        .iter()
        .filter(|window| window.verdict == Verdict::Passed)
        .count();
    let failed_windows = report
        .windows
        .iter()
        .filter(|window| window.verdict == Verdict::Failed)
        .count();
    let indeterminate_windows = report
        .windows
        .iter()
        .filter(|window| matches!(window.verdict, Verdict::Indeterminate(_)))
        .count();
    let window_count = report.windows.len();
    let worst_window = report.worst;
    let numeric_verdict = numeric_verdict_label(&report).to_owned();

    let receipt = ListeningArtifactReceipt {
        worst_window,
        wav_path: wav_path.clone(),
        phase_report: report,
        case_id: case_id.to_owned(),
        cohort: cohort.to_owned(),
        corpus: corpus.to_owned(),
        engine: ENGINE_ID.to_owned(),
        listening_status: LISTENING_AWAITING_REVIEW.to_owned(),
        numeric_verdict,
        decks,
        wav_created: true,
        channels: 2,
        sample_rate: rate,
        frames,
        wav_bytes,
        failed_windows,
        indeterminate_windows,
        passed_windows,
        window_count,
    };

    let manifest_reader = set.write_manifest(&receipt)?;
    let manifest_path = audio_artifact_path(&manifest_reader)?;
    set.append_index(&manifest_path, Some(&wav_path), None)?;

    Ok(ProducedArtifact {
        receipt,
        index_path: root.join("index.jsonl"),
        manifest_path,
        wav_path,
    })
}

fn kick_artifact(
    root: &Path,
    case_id: &str,
    outgoing: &ControlDeck,
    incoming: &ControlDeck,
    incoming_fixture: &str,
    incoming_provenance: &str,
) -> ProducedArtifact {
    let outgoing_fixture = format!("synthetic-kick-outgoing-{}", outgoing.rate);
    produce_listening_artifact(
        root,
        ArtifactRequest {
            incoming: &incoming.pcm,
            outgoing: &outgoing.pcm,
            case_id,
            cohort: "queue321-five-track-control",
            corpus: "deterministic_control",
            report: outgoing.check(incoming),
            decks: [
                deck_identity(
                    &outgoing_fixture,
                    Percussion::Kick,
                    "deterministic kick control",
                ),
                deck_identity(incoming_fixture, Percussion::Kick, incoming_provenance),
            ],
        },
    )
    .expect("kick listening artifact")
}

fn pop_backbeat_artifacts(root: &Path, prefix: &str) -> [ProducedArtifact; 2] {
    const RATE: u32 = 48_000;
    const DELAY: usize = 960;

    let beats: Vec<i64> = (0..=16).map(|beat| i64::from(beat) * 24_000).collect();
    let attacks: Vec<Attack> = beats[1..16]
        .iter()
        .step_by(2)
        .map(|&host| Attack {
            source: u64::try_from(host).expect("host frame is nonnegative"),
            consumed: Some(host),
            host,
        })
        .collect();
    let aligned_pcm = pop_backbeats();
    let mut shifted_pcm = vec![[0.0_f32; 2]; aligned_pcm.len()];
    shifted_pcm[DELAY..].copy_from_slice(&aligned_pcm[..aligned_pcm.len() - DELAY]);
    let deck = Deck {
        profile: Percussion::Backbeat,
        pcm: &aligned_pcm,
        attacks: &attacks,
    };
    let [aligned_report, shifted_report] = measure_with_twin(RATE, 0..384_000, &beats, [deck; 2]);
    let aligned_case = format!("{prefix}-aligned");
    let shifted_case = format!("{prefix}-shifted-20ms");

    let aligned = produce_listening_artifact(
        root,
        ArtifactRequest {
            incoming: &aligned_pcm,
            outgoing: &aligned_pcm,
            case_id: &aligned_case,
            cohort: "validation-pop-mixing-matrix-control",
            corpus: "deterministic_control",
            report: aligned_report,
            decks: [
                deck_identity(
                    "pop_backbeat_solo",
                    Percussion::Backbeat,
                    "kithara-test-fixtures pop_backbeats",
                ),
                deck_identity(
                    "pop_backbeat_solo",
                    Percussion::Backbeat,
                    "kithara-test-fixtures pop_backbeats",
                ),
            ],
        },
    )
    .expect("aligned pop backbeat WAV");

    let shifted = produce_listening_artifact(
        root,
        ArtifactRequest {
            incoming: &shifted_pcm,
            outgoing: &aligned_pcm,
            case_id: &shifted_case,
            cohort: "validation-pop-mixing-matrix-control",
            corpus: "deterministic_control",
            report: shifted_report,
            decks: [
                deck_identity(
                    "pop_backbeat_solo",
                    Percussion::Backbeat,
                    "kithara-test-fixtures pop_backbeats",
                ),
                deck_identity(
                    "pop_backbeat_solo_shifted_20ms",
                    Percussion::Backbeat,
                    "kithara-test-fixtures pop_backbeats +20 ms twin",
                ),
            ],
        },
    )
    .expect("shifted pop backbeat WAV");

    [aligned, shifted]
}

fn control_row(artifact: &ProducedArtifact) -> CorpusReceiptRow {
    CorpusReceiptRow {
        reason: None,
        wav_path: Some(artifact.wav_path.clone()),
        cohort: artifact.receipt.cohort.clone(),
        corpus: artifact.receipt.corpus.clone(),
        engine: artifact.receipt.engine.clone(),
        listening_status: artifact.receipt.listening_status.clone(),
        numeric_verdict: artifact.receipt.numeric_verdict.clone(),
        status: "measured_control".to_owned(),
        inputs: artifact
            .receipt
            .decks
            .iter()
            .map(|deck| deck.fixture.clone())
            .collect(),
    }
}

fn not_run_row(cohort: &str, corpus: &str, inputs: Vec<String>, reason: &str) -> CorpusReceiptRow {
    CorpusReceiptRow {
        reason: Some(reason.to_owned()),
        wav_path: None,
        cohort: cohort.to_owned(),
        corpus: corpus.to_owned(),
        engine: ENGINE_ID.to_owned(),
        listening_status: STATUS_NOT_RUN.to_owned(),
        numeric_verdict: STATUS_NOT_RUN.to_owned(),
        status: STATUS_NOT_RUN.to_owned(),
        inputs,
    }
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_listening_artifact_producer_renders_deterministic_wav_and_receipt(
    #[case] rate: u32,
) {
    let delay = usize::try_from(rate).expect("sample rate fits usize") / 50;
    let mut reference = ControlDeck::new(rate, Percussion::Kick, 16);
    reference.render(0);
    let mut shifted = ControlDeck::new(rate, Percussion::Kick, 16);
    shifted.render(delay);

    let root_a = TestTempDir::new();
    let root_b = TestTempDir::new();
    let incoming_aligned = format!("synthetic-kick-incoming-{rate}");
    let aligned_a = kick_artifact(
        root_a.path(),
        "queue-kick-aligned",
        &reference,
        &reference,
        &incoming_aligned,
        "deterministic kick control",
    );
    let aligned_b = kick_artifact(
        root_b.path(),
        "queue-kick-aligned",
        &reference,
        &reference,
        &incoming_aligned,
        "deterministic kick control",
    );

    let bytes_a = fs::read(&aligned_a.wav_path).expect("read first WAV");
    let bytes_b = fs::read(&aligned_b.wav_path).expect("read second WAV");
    assert_eq!(bytes_a, bytes_b, "listening WAV output must be byte-exact");
    let decoded = decode_f32_wav(&bytes_a, rate, 2);
    let expected_mix = mix_decks(&reference.pcm, &reference.pcm);
    assert_eq!(decoded.len(), expected_mix.len());
    for (actual, expected) in decoded.iter().zip(&expected_mix) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }
    assert!(decoded.iter().any(|sample| sample.abs() > 0.01));

    assert!(aligned_a.receipt.wav_created);
    assert_eq!(aligned_a.receipt.numeric_verdict, "passed");
    assert_eq!(
        aligned_a.receipt.listening_status,
        LISTENING_AWAITING_REVIEW
    );
    assert_eq!(aligned_a.receipt.passed_windows, 1);
    assert_eq!(aligned_a.receipt.failed_windows, 0);
    assert_eq!(aligned_a.receipt.indeterminate_windows, 0);

    let incoming_shifted = format!("synthetic-kick-incoming-plus-20ms-{rate}");
    let shifted_artifact = kick_artifact(
        root_a.path(),
        "queue-kick-shifted-20ms",
        &reference,
        &shifted,
        &incoming_shifted,
        "deterministic kick +20 ms negative twin",
    );
    let shifted_bytes = fs::read(&shifted_artifact.wav_path).expect("read shifted WAV");
    let shifted_decoded = decode_f32_wav(&shifted_bytes, rate, 2);
    assert_eq!(shifted_decoded.len(), expected_mix.len());
    assert!(shifted_artifact.receipt.wav_created);
    assert_eq!(shifted_artifact.receipt.numeric_verdict, "failed");
    assert_eq!(shifted_artifact.receipt.failed_windows, 1);
    assert!(
        aligned_a
            .receipt
            .phase_report
            .discriminates_20ms(&shifted_artifact.receipt.phase_report)
    );

    let manifest: Value =
        serde_json::from_slice(&fs::read(&shifted_artifact.manifest_path).expect("read manifest"))
            .expect("valid manifest JSON");
    assert_eq!(manifest["case_id"], "queue-kick-shifted-20ms");
    assert_eq!(manifest["engine"], ENGINE_ID);
    assert_eq!(manifest["numeric_verdict"], "failed");
    assert_eq!(manifest["wav_created"], true);
    assert_eq!(manifest["listening_status"], LISTENING_AWAITING_REVIEW);

    let index = fs::read_to_string(&aligned_a.index_path).expect("read index.jsonl");
    assert_eq!(index.lines().count(), 2);
}

#[kithara::test(native)]
fn real_music_phase_pop_cohort_listening_artifacts_cover_all_five_rhythm_classes() {
    let root = TestTempDir::new();
    let [aligned, shifted] = pop_backbeat_artifacts(root.path(), "pop-backbeat");
    assert!(
        aligned
            .receipt
            .phase_report
            .discriminates_20ms(&shifted.receipt.phase_report)
    );

    let aligned_bytes = fs::read(&aligned.wav_path).expect("aligned pop WAV");
    let shifted_bytes = fs::read(&shifted.wav_path).expect("shifted pop WAV");
    let aligned_samples = decode_f32_wav(&aligned_bytes, 48_000, 2);
    let shifted_samples = decode_f32_wav(&shifted_bytes, 48_000, 2);
    assert_eq!(aligned_samples.len(), 384_000 * 2);
    assert_eq!(shifted_samples.len(), 384_000 * 2);
    assert_ne!(aligned_bytes, shifted_bytes);
    assert_eq!(aligned.receipt.numeric_verdict, "passed");
    assert_eq!(shifted.receipt.numeric_verdict, "failed");
    assert!(shifted.receipt.wav_created);

    let classes: Vec<(&str, u32)> = pop_controls()
        .into_iter()
        .map(|(class, bpm, wav)| {
            assert_eq!(&wav.bytes()[..4], b"RIFF", "{class} control WAV header");
            (class, bpm)
        })
        .collect();
    assert_eq!(
        classes,
        [
            ("dance", 80),
            ("backbeat", 120),
            ("halftime", 150),
            ("kickless", 100),
            ("syncopated", 125),
        ]
    );
}

fn absent_corpus_rows() -> Vec<CorpusReceiptRow> {
    vec![
        not_run_row(
            "queue321-five-track-licensed",
            "external_licensed",
            vec![
                "library_flac_48k_zvuk_48087747".to_owned(),
                "library_flac_48k_zvuk_158047584".to_owned(),
                "library_flac_48k_zvuk_176114086".to_owned(),
                "library_flac_48k_zvuk_113675858".to_owned(),
                "library_flac_48k_zvuk_122881119".to_owned(),
            ],
            "KITHARA_QUEUE_PHASE_NOTES absent",
        ),
        not_run_row(
            "validation-pop-mixing-matrix",
            "external_licensed",
            vec![
                "dance".to_owned(),
                "backbeat".to_owned(),
                "halftime".to_owned(),
                "kickless".to_owned(),
                "syncopated".to_owned(),
            ],
            "KITHARA_POP_ROOT absent",
        ),
        not_run_row(
            "ambient-beatless",
            "unmeasured_genre",
            vec!["unqualified-beatless-genre".to_owned()],
            "genre outside calibrated percussion profiles",
        ),
    ]
}

#[kithara::test(native)]
fn real_music_phase_listening_receipt_reports_not_run_for_absent_corpora_and_unmeasured_genres() {
    let root = TestTempDir::new();
    let mut kick_ref = ControlDeck::new(48_000, Percussion::Kick, 16);
    kick_ref.render(0);
    let mut kick_shifted = ControlDeck::new(48_000, Percussion::Kick, 16);
    kick_shifted.render(960);

    let kick_aligned = kick_artifact(
        root.path(),
        "receipt-kick-aligned",
        &kick_ref,
        &kick_ref,
        "synthetic-kick-48k",
        "deterministic kick control",
    );
    let kick_negative = kick_artifact(
        root.path(),
        "receipt-kick-shifted-20ms",
        &kick_ref,
        &kick_shifted,
        "synthetic-kick-48k-plus-20ms",
        "deterministic kick +20 ms twin",
    );
    let [pop_aligned, pop_negative] = pop_backbeat_artifacts(root.path(), "receipt-pop-backbeat");

    let discriminates = kick_aligned
        .receipt
        .phase_report
        .discriminates_20ms(&kick_negative.receipt.phase_report)
        && pop_aligned
            .receipt
            .phase_report
            .discriminates_20ms(&pop_negative.receipt.phase_report);

    let mut rows = vec![
        control_row(&kick_aligned),
        control_row(&kick_negative),
        control_row(&pop_aligned),
        control_row(&pop_negative),
    ];
    rows.extend(absent_corpus_rows());

    let summary = CorpusListeningReceipt {
        engine: ENGINE_ID.to_owned(),
        overall_listening_status: STATUS_NOT_RUN.to_owned(),
        rows,
        all_numeric_controls_discriminate_20ms: discriminates,
    };

    let receipt_path = root.path().join("listening-receipt.json");
    let encoded = serde_json::to_vec_pretty(&summary).expect("serialize listening receipt");
    fs::write(&receipt_path, &encoded).expect("write listening receipt");
    let parsed: Value = serde_json::from_slice(&fs::read(&receipt_path).expect("read receipt"))
        .expect("parse listening receipt");

    assert_eq!(parsed["all_numeric_controls_discriminate_20ms"], true);
    assert_eq!(parsed["engine"], ENGINE_ID);
    assert_eq!(parsed["overall_listening_status"], STATUS_NOT_RUN);

    let rows = parsed["rows"].as_array().expect("receipt rows");
    assert_eq!(rows.len(), 7);
    for row in rows {
        assert_eq!(row["engine"], ENGINE_ID);
        assert!(
            row["inputs"]
                .as_array()
                .is_some_and(|inputs| !inputs.is_empty())
        );
        if row["corpus"] == "deterministic_control" {
            assert_eq!(row["listening_status"], LISTENING_AWAITING_REVIEW);
            assert!(row["wav_path"].is_string());
        } else {
            assert_eq!(row["status"], STATUS_NOT_RUN);
            assert_eq!(row["numeric_verdict"], STATUS_NOT_RUN);
            assert_eq!(row["listening_status"], STATUS_NOT_RUN);
            assert!(row["wav_path"].is_null());
            assert_ne!(row["status"], "passed");
            assert_ne!(row["numeric_verdict"], "passed");
            assert_ne!(row["listening_status"], "passed");
        }
    }
}
