use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use kithara_integration_tests::{
    audio_artifact::{AudioArtifactSet, audio_artifact_path},
    cochlea::phase::{
        Attack, Deck, Percussion, PhaseReport, Verdict, measure_phase, measure_with_twin,
    },
    kithara,
};
use kithara_test_fixtures::analysis_beat_fixtures::{pop_backbeats, pop_controls};
use kithara_test_utils::TestTempDir;
use serde::Serialize;
use serde_json::{Value, json};

use super::deck::ControlDeck;

const ARTIFACT_DIR_ENV: &str = "KITHARA_AUDIO_ARTIFACT_DIR";
const ENGINE_ID: &str =
    "kithara-sync-tests deterministic phase listening producer (AudioArtifactSet IEEE-f32 WAV)";
const LISTENING_AWAITING_REVIEW: &str = "rendered_awaiting_human_review";
const QUEUE_REAL_SOURCES: [&str; 5] = [
    "library_flac_48k_zvuk_48087747",
    "library_flac_48k_zvuk_158047584",
    "library_flac_48k_zvuk_176114086",
    "library_flac_48k_zvuk_113675858",
    "library_flac_48k_zvuk_122881119",
];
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

struct PublishedBundle {
    summary: CorpusListeningReceipt,
    index_path: PathBuf,
    receipt_path: PathBuf,
    manifest_paths: Vec<PathBuf>,
    wav_paths: Vec<PathBuf>,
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

fn artifact_root_from_env_or(fallback: &Path) -> PathBuf {
    env::var_os(ARTIFACT_DIR_ENV).map_or_else(|| fallback.to_path_buf(), PathBuf::from)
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

fn decode_mono_i16_wav_to_stereo(bytes: &[u8]) -> (u32, Vec<[f32; 2]>) {
    const HEADER: usize = 44;

    assert!(bytes.len() >= HEADER, "PCM16 WAV must contain header");
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(
        u16::from_le_bytes(bytes[20..22].try_into().expect("PCM16 format tag")),
        1
    );
    assert_eq!(
        u16::from_le_bytes(bytes[22..24].try_into().expect("mono channel count")),
        1
    );
    let rate = u32::from_le_bytes(bytes[24..28].try_into().expect("PCM16 sample rate"));
    assert_eq!(
        u16::from_le_bytes(bytes[34..36].try_into().expect("16-bit depth")),
        16
    );
    let (chunks, remainder) = bytes[HEADER..].as_chunks::<2>();
    assert!(remainder.is_empty(), "PCM16 payload must hold i16 samples");
    let pcm = chunks
        .iter()
        .map(|pair| {
            let sample = f32::from(i16::from_le_bytes(*pair)) / 32_768.0;
            [sample, sample]
        })
        .collect();
    (rate, pcm)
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

fn measure_pop_class_artifact(
    root: &Path,
    class: &str,
    bpm: u32,
    wav_bytes: &[u8],
) -> (ProducedArtifact, Vec<f32>) {
    const TOTAL_BEATS: usize = 64;

    let (rate, pcm) = decode_mono_i16_wav_to_stereo(wav_bytes);
    let beat_frames = i64::try_from(pcm.len() / TOTAL_BEATS).expect("beat frames fit i64");
    let beats: Vec<i64> = (0..=TOTAL_BEATS)
        .map(|beat| i64::try_from(beat).expect("beat fits i64") * beat_frames)
        .collect();
    let profile = match class {
        "dance" | "syncopated" => Percussion::Kick,
        _ => Percussion::Backbeat,
    };
    let attack_beats: Vec<usize> = match class {
        "dance" => (0..TOTAL_BEATS).collect(),
        "syncopated" => (0..TOTAL_BEATS).step_by(4).collect(),
        "halftime" => (2..TOTAL_BEATS).step_by(4).collect(),
        "kickless" => (17..48).step_by(2).collect(),
        _ => (1..TOTAL_BEATS).step_by(2).collect(),
    };
    let attacks: Vec<Attack> = attack_beats
        .into_iter()
        .map(|beat| {
            let host = beats[beat];
            Attack {
                source: u64::try_from(host).expect("host beat is nonnegative"),
                consumed: Some(host),
                host,
            }
        })
        .collect();
    let deck = Deck {
        profile,
        pcm: &pcm,
        attacks: &attacks,
    };
    let report = measure_phase(
        rate,
        0..i64::try_from(pcm.len()).expect("PCM len fits i64"),
        &beats,
        &[deck; 2],
    );
    let case_id = format!("pop-class-{class}-{bpm}");
    let fixture = format!("pop_wav_{class}_{bpm}");
    let expected_mix = mix_decks(&pcm, &pcm);
    let artifact = produce_listening_artifact(
        root,
        ArtifactRequest {
            incoming: &pcm,
            outgoing: &pcm,
            case_id: &case_id,
            cohort: "validation-pop-mixing-matrix-class-control",
            corpus: "deterministic_control",
            report,
            decks: [
                deck_identity(&fixture, profile, "kithara-test-fixtures pop_controls"),
                deck_identity(&fixture, profile, "kithara-test-fixtures pop_controls"),
            ],
        },
    )
    .expect("pop class listening artifact");
    (artifact, expected_mix)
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

fn queue_capture_matches_notes(phase: &Value, expected: &BTreeMap<String, String>) -> bool {
    let Some(inputs) = phase["inputs"].as_array() else {
        return false;
    };
    let inputs_match = inputs.len() == QUEUE_REAL_SOURCES.len()
        && inputs
            .iter()
            .zip(QUEUE_REAL_SOURCES)
            .all(|(actual, name)| actual.as_str() == Some(name));
    if !inputs_match {
        return false;
    }
    let Some(transitions) = phase["transitions"].as_array() else {
        return false;
    };
    if transitions.len() != QUEUE_REAL_SOURCES.len() - 1 {
        return false;
    }
    transitions
        .iter()
        .zip(QUEUE_REAL_SOURCES.windows(2))
        .all(|(transition, pair)| {
            let Some(coords) = transition["coordinates"].as_array() else {
                return false;
            };
            coords.len() == 2
                && coords.iter().zip(pair).all(|(coord, name)| {
                    coord["fixture"].as_str() == Some(*name)
                        && coord["annotation_source"].as_str()
                            == expected.get(*name).map(String::as_str)
                })
        })
}

fn find_retained_queue_capture(
    capture_root: &Path,
    expected_provenance: &BTreeMap<String, String>,
) -> Option<(PathBuf, String, String)> {
    let index = fs::read_to_string(capture_root.join("index.jsonl")).ok()?;
    for line in index.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(manifest_str) = entry["manifest"].as_str() else {
            continue;
        };
        let Some(output_str) = entry["output"].as_str() else {
            continue;
        };
        let manifest_path = PathBuf::from(manifest_str);
        let output_path = PathBuf::from(output_str);
        if !manifest_path.is_file() || !output_path.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let phase = &manifest["evidence"]["queue321_final_checks"]["percussion_phase"];
        let Some(verdict) = phase["licensed_corpus"].as_str() else {
            continue;
        };
        if !queue_capture_matches_notes(phase, expected_provenance) {
            continue;
        }
        let engine = phase["engine"].as_str().unwrap_or(ENGINE_ID).to_owned();
        return Some((output_path, verdict.to_owned(), engine));
    }
    None
}

fn evaluate_licensed_queue_row(
    notes_path: Option<&Path>,
    capture_root: Option<&Path>,
) -> CorpusReceiptRow {
    let inputs: Vec<String> = QUEUE_REAL_SOURCES.into_iter().map(str::to_owned).collect();
    let Some(path) = notes_path.filter(|path| path.is_file()) else {
        return not_run_row(
            "queue321-five-track-licensed",
            "external_licensed",
            inputs,
            "KITHARA_QUEUE_PHASE_NOTES absent",
        );
    };
    let parsed: BTreeMap<String, Value> = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut provenance = BTreeMap::new();
    for name in QUEUE_REAL_SOURCES {
        if let Some(entry) = parsed.get(name)
            && let Some(text) = entry["provenance"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
            && entry["attacks"]
                .as_array()
                .is_some_and(|attacks| !attacks.is_empty())
        {
            provenance.insert(name.to_owned(), text.to_owned());
        }
    }
    if provenance.is_empty() {
        return not_run_row(
            "queue321-five-track-licensed",
            "external_licensed",
            inputs,
            "no matching queue321 source annotations",
        );
    }
    let matched: Vec<String> = provenance.keys().cloned().collect();
    if provenance.len() < QUEUE_REAL_SOURCES.len() {
        return CorpusReceiptRow {
            reason: Some(format!("annotated {}/5 sources", provenance.len())),
            wav_path: None,
            cohort: "queue321-five-track-licensed".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine: ENGINE_ID.to_owned(),
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: STATUS_NOT_RUN.to_owned(),
            status: "incomplete".to_owned(),
            inputs: matched,
        };
    }
    if let Some((wav_path, numeric_verdict, engine)) =
        capture_root.and_then(|root| find_retained_queue_capture(root, &provenance))
    {
        return CorpusReceiptRow {
            reason: None,
            wav_path: Some(wav_path),
            cohort: "queue321-five-track-licensed".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine,
            listening_status: LISTENING_AWAITING_REVIEW.to_owned(),
            numeric_verdict,
            status: "captured".to_owned(),
            inputs: matched,
        };
    }
    CorpusReceiptRow {
        reason: Some("matching queue capture WAV absent in artifact root".to_owned()),
        wav_path: None,
        cohort: "queue321-five-track-licensed".to_owned(),
        corpus: "external_licensed".to_owned(),
        engine: ENGINE_ID.to_owned(),
        listening_status: STATUS_NOT_RUN.to_owned(),
        numeric_verdict: STATUS_NOT_RUN.to_owned(),
        status: "annotations_ready".to_owned(),
        inputs: matched,
    }
}

fn validate_pop_master_pcm(pop_root: &Path, host: &Value) -> Option<(Vec<f32>, u32, u16, String)> {
    if host["status"] != "captured" || host["target_bpm"] != 120.0 {
        return None;
    }
    let sample_rate = u32::try_from(host["sample_rate"].as_u64()?).ok()?;
    let channels = u16::try_from(host["channels"].as_u64()?).ok()?;
    if sample_rate != 48_000 || channels != 2 {
        return None;
    }
    let frames = host["frames"].as_u64()?;
    let outgoing = host["start_frames"][0].as_u64()?;
    let incoming = host["start_frames"][1].as_u64()?;
    let end = host["outgoing_end_frame"].as_u64()?;
    if !(outgoing < incoming && incoming < end && end <= frames) {
        return None;
    }
    let hash = host["pcm_sha256"].as_str()?;
    let valid_hash = hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !valid_hash {
        return None;
    }
    let pcm_path = pop_root.join(format!("{hash}.f32le"));
    let expected_bytes = frames.checked_mul(8)?;
    if fs::metadata(&pcm_path).ok()?.len() != expected_bytes {
        return None;
    }
    let bytes = fs::read(pcm_path).ok()?;
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    let mut samples = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let sample = f32::from_le_bytes(*chunk);
        if !sample.is_finite() {
            return None;
        }
        samples.push(sample);
    }
    Some((samples, sample_rate, channels, hash.to_owned()))
}

fn render_pop_pair_row(
    output_root: &Path,
    pop_root: &Path,
    split: &str,
    pair: &Value,
) -> Option<CorpusReceiptRow> {
    let from = pair["from"].as_str()?;
    let to = pair["to"].as_str()?;
    let mode = pair["mode"].as_str()?;
    let host = &pair["host"];
    let decoder = host["decoder_backend"].as_str().unwrap_or("unknown");
    let engine = format!("OfflineHostRender Signalsmith ({decoder})");
    let cohort = format!("validation-pop-mixing-matrix:{split}:{from}->{to}:{mode}");
    let inputs = vec![from.to_owned(), to.to_owned()];
    let verdict = pair["pcm"]["status"]
        .as_str()
        .unwrap_or("indeterminate")
        .to_owned();

    if host["status"] != "captured" {
        let host_status = host["status"].as_str().unwrap_or(STATUS_NOT_RUN);
        return Some(CorpusReceiptRow {
            reason: host["reason"].as_str().map(str::to_owned),
            wav_path: None,
            cohort,
            corpus: "external_licensed".to_owned(),
            engine,
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: if host_status == STATUS_NOT_RUN {
                STATUS_NOT_RUN.to_owned()
            } else {
                verdict
            },
            status: host_status.to_owned(),
            inputs,
        });
    }

    let Some((samples, sample_rate, channels, hash)) = validate_pop_master_pcm(pop_root, host)
    else {
        return Some(CorpusReceiptRow {
            reason: Some("invalid or missing captured Master PCM".to_owned()),
            wav_path: None,
            cohort,
            corpus: "external_licensed".to_owned(),
            engine,
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: "failed".to_owned(),
            status: "failed".to_owned(),
            inputs,
        });
    };

    let case_id = format!("pop-licensed-{split}-{from}-{to}-{mode}");
    let frame_count = u64::try_from(samples.len() / usize::from(channels)).ok()?;
    let set = AudioArtifactSet::new(output_root, &case_id, sample_rate, channels).ok()?;
    let mut recording = set.recording("mix", Some(frame_count)).ok()?;
    recording.push(&samples).ok()?;
    let wav_reader = AudioArtifactSet::finish(recording).ok()?;
    let wav_path = audio_artifact_path(&wav_reader).ok()?;
    let manifest_reader = set
        .write_manifest(&json!({
            "case_id": case_id,
            "cohort": cohort,
            "engine": engine,
            "inputs": inputs,
            "pcm_sha256": hash,
            "numeric_verdict": verdict,
            "listening_status": LISTENING_AWAITING_REVIEW,
            "wav_path": wav_path,
        }))
        .ok()?;
    let manifest_path = audio_artifact_path(&manifest_reader).ok()?;
    set.append_index(&manifest_path, Some(&wav_path), None)
        .ok()?;

    Some(CorpusReceiptRow {
        reason: None,
        wav_path: Some(wav_path),
        cohort,
        corpus: "external_licensed".to_owned(),
        engine,
        listening_status: LISTENING_AWAITING_REVIEW.to_owned(),
        numeric_verdict: verdict,
        status: "rendered".to_owned(),
        inputs,
    })
}

fn scored_pop_report_paths(pop_root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(pop_root) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".scored.json"))
        })
        .collect();
    paths.sort();
    paths
}

fn evaluate_licensed_pop_rows(
    output_root: &Path,
    pop_root: Option<&Path>,
) -> Vec<CorpusReceiptRow> {
    let default_inputs = ["dance", "backbeat", "halftime", "kickless", "syncopated"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let Some(root) = pop_root.filter(|root| root.join("corpus.json").is_file()) else {
        return vec![not_run_row(
            "validation-pop-mixing-matrix",
            "external_licensed",
            default_inputs,
            "KITHARA_POP_ROOT absent",
        )];
    };
    let manifest: Value = fs::read(root.join("corpus.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    let ids: Vec<String> = manifest["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|track| track["id"].as_str().map(str::to_owned))
        .collect();
    if ids.is_empty() {
        return vec![not_run_row(
            "validation-pop-mixing-matrix",
            "external_licensed",
            default_inputs,
            "corpus.json contains no tracks",
        )];
    }
    let present = ids
        .iter()
        .filter(|id| root.join(format!("{id}.mp3")).is_file())
        .count();
    if present < ids.len() {
        return vec![CorpusReceiptRow {
            reason: Some(format!("present {present}/{} audio files", ids.len())),
            wav_path: None,
            cohort: "validation-pop-mixing-matrix".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine: ENGINE_ID.to_owned(),
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: STATUS_NOT_RUN.to_owned(),
            status: "incomplete".to_owned(),
            inputs: ids,
        }];
    }
    let mut rows = Vec::new();
    for report_path in scored_pop_report_paths(root) {
        let Ok(bytes) = fs::read(&report_path) else {
            continue;
        };
        let Ok(report) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let split = report["split"].as_str().unwrap_or("unknown");
        if let Some(pairs) = report["pairs"].as_array() {
            for pair in pairs {
                if let Some(row) = render_pop_pair_row(output_root, root, split, pair) {
                    rows.push(row);
                }
            }
        }
    }
    if rows.is_empty() {
        return vec![CorpusReceiptRow {
            reason: Some(
                "scored Pop reports (*.scored.json) absent in KITHARA_POP_ROOT".to_owned(),
            ),
            wav_path: None,
            cohort: "validation-pop-mixing-matrix".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine: ENGINE_ID.to_owned(),
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: STATUS_NOT_RUN.to_owned(),
            status: "corpus_present_awaiting_capture".to_owned(),
            inputs: ids,
        }];
    }
    rows
}

fn produce_corpus_listening_artifacts(
    root: &Path,
    notes_path: Option<&Path>,
    pop_root: Option<&Path>,
) -> io::Result<PublishedBundle> {
    fs::create_dir_all(root)?;
    let mut kick_ref = ControlDeck::new(48_000, Percussion::Kick, 16);
    kick_ref.render(0);
    let mut kick_shifted = ControlDeck::new(48_000, Percussion::Kick, 16);
    kick_shifted.render(960);

    let kick_aligned = kick_artifact(
        root,
        "receipt-kick-aligned",
        &kick_ref,
        &kick_ref,
        "synthetic-kick-48k",
        "deterministic kick control",
    );
    let kick_negative = kick_artifact(
        root,
        "receipt-kick-shifted-20ms",
        &kick_ref,
        &kick_shifted,
        "synthetic-kick-48k-plus-20ms",
        "deterministic kick +20 ms twin",
    );
    let [pop_aligned, pop_negative] = pop_backbeat_artifacts(root, "receipt-pop-backbeat");

    let discriminates = kick_aligned
        .receipt
        .phase_report
        .discriminates_20ms(&kick_negative.receipt.phase_report)
        && pop_aligned
            .receipt
            .phase_report
            .discriminates_20ms(&pop_negative.receipt.phase_report);

    let produced = [kick_aligned, kick_negative, pop_aligned, pop_negative];
    let manifest_paths: Vec<PathBuf> = produced.iter().map(|a| a.manifest_path.clone()).collect();
    let mut wav_paths: Vec<PathBuf> = produced.iter().map(|a| a.wav_path.clone()).collect();

    let queue_row = evaluate_licensed_queue_row(notes_path, Some(root));
    let pop_rows = evaluate_licensed_pop_rows(root, pop_root);
    if let Some(path) = &queue_row.wav_path {
        wav_paths.push(path.clone());
    }
    for row in &pop_rows {
        if let Some(path) = &row.wav_path {
            wav_paths.push(path.clone());
        }
    }

    let mut rows: Vec<CorpusReceiptRow> = produced.iter().map(control_row).collect();
    rows.push(queue_row);
    rows.extend(pop_rows);
    rows.push(not_run_row(
        "ambient-beatless",
        "unmeasured_genre",
        vec!["unqualified-beatless-genre".to_owned()],
        "genre outside calibrated percussion profiles",
    ));

    let summary = CorpusListeningReceipt {
        engine: ENGINE_ID.to_owned(),
        overall_listening_status: STATUS_NOT_RUN.to_owned(),
        rows,
        all_numeric_controls_discriminate_20ms: discriminates,
    };
    let receipt_path = root.join("listening-receipt.json");
    let encoded = serde_json::to_vec_pretty(&summary).map_err(io::Error::other)?;
    fs::write(&receipt_path, encoded)?;

    Ok(PublishedBundle {
        summary,
        index_path: root.join("index.jsonl"),
        receipt_path,
        manifest_paths,
        wav_paths,
    })
}

fn queue_capture_manifest(provenance: &str, verdict: &str) -> Value {
    let transitions: Vec<Value> = QUEUE_REAL_SOURCES
        .windows(2)
        .map(|pair| {
            json!({
                "coordinates": [
                    {"fixture": pair[0], "annotation_source": provenance},
                    {"fixture": pair[1], "annotation_source": provenance},
                ]
            })
        })
        .collect();
    json!({
        "evidence": {
            "queue321_final_checks": {
                "percussion_phase": {
                    "engine": "OfflineHostRender Signalsmith rate",
                    "inputs": QUEUE_REAL_SOURCES,
                    "licensed_corpus": verdict,
                    "transitions": transitions,
                }
            }
        }
    })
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

    let incoming_shifted = format!("synthetic-kick-incoming-plus-20ms-{rate}");
    let shifted_artifact = kick_artifact(
        root_a.path(),
        "queue-kick-shifted-20ms",
        &reference,
        &shifted,
        &incoming_shifted,
        "deterministic kick +20 ms negative twin",
    );
    let mut independent_delayed = vec![[0.0_f32; 2]; reference.pcm.len()];
    independent_delayed[delay..].copy_from_slice(&reference.pcm[..reference.pcm.len() - delay]);
    let expected_shifted_mix = mix_decks(&reference.pcm, &independent_delayed);

    let shifted_bytes = fs::read(&shifted_artifact.wav_path).expect("read shifted WAV");
    assert_ne!(shifted_bytes, bytes_a);
    let shifted_decoded = decode_f32_wav(&shifted_bytes, rate, 2);
    assert_eq!(shifted_decoded.len(), expected_shifted_mix.len());
    for (actual, expected) in shifted_decoded.iter().zip(&expected_shifted_mix) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }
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

    let original_pcm = pop_backbeats();
    let expected_aligned_mix = mix_decks(&original_pcm, &original_pcm);
    let mut independent_delayed = vec![[0.0_f32; 2]; original_pcm.len()];
    independent_delayed[960..].copy_from_slice(&original_pcm[..original_pcm.len() - 960]);
    let expected_shifted_mix = mix_decks(&original_pcm, &independent_delayed);

    let aligned_bytes = fs::read(&aligned.wav_path).expect("aligned pop WAV");
    let shifted_bytes = fs::read(&shifted.wav_path).expect("shifted pop WAV");
    let aligned_samples = decode_f32_wav(&aligned_bytes, 48_000, 2);
    let shifted_samples = decode_f32_wav(&shifted_bytes, 48_000, 2);
    assert_eq!(aligned_samples.len(), expected_aligned_mix.len());
    for (actual, expected) in aligned_samples.iter().zip(&expected_aligned_mix) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }
    assert_eq!(shifted_samples.len(), expected_shifted_mix.len());
    for (actual, expected) in shifted_samples.iter().zip(&expected_shifted_mix) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }
    assert_ne!(aligned_bytes, shifted_bytes);
    assert_eq!(aligned.receipt.numeric_verdict, "passed");
    assert_eq!(shifted.receipt.numeric_verdict, "failed");

    let mut classes = Vec::new();
    for (class, bpm, wav) in pop_controls() {
        let (artifact, expected_mix) =
            measure_pop_class_artifact(root.path(), class, bpm, wav.bytes());
        let rendered = fs::read(&artifact.wav_path).expect("read pop class WAV");
        let decoded = decode_f32_wav(&rendered, 44_100, 2);
        assert_eq!(decoded.len(), expected_mix.len());
        for (actual, expected) in decoded.iter().zip(&expected_mix) {
            assert_eq!(actual.to_bits(), expected.to_bits());
        }
        assert_eq!(artifact.receipt.window_count, 49, "{class}");
        assert!(artifact.receipt.wav_created, "{class}");
        if matches!(class, "backbeat" | "halftime" | "kickless" | "syncopated") {
            assert!(!artifact.receipt.phase_report.complete, "{class}");
            assert!(artifact.receipt.indeterminate_windows > 0, "{class}");
        }
        classes.push((class, bpm));
    }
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

#[kithara::test(native)]
fn real_music_phase_persistent_producer_publishes_surviving_artifacts_to_configured_root() {
    let container = TestTempDir::new();
    let export_root = container.path().join("published-artifacts");
    let configured = artifact_root_from_env_or(&export_root);
    let target_root = if env::var_os(ARTIFACT_DIR_ENV).is_some() {
        configured
    } else {
        assert_eq!(configured, export_root);
        export_root
    };

    let (receipt_path, index_path, wav_paths, manifest_paths) = {
        let notes = env::var_os("KITHARA_QUEUE_PHASE_NOTES").map(PathBuf::from);
        let pop_root = env::var_os("KITHARA_POP_ROOT").map(PathBuf::from);
        let bundle =
            produce_corpus_listening_artifacts(&target_root, notes.as_deref(), pop_root.as_deref())
                .expect("publish persistent listening artifacts");
        assert!(bundle.summary.all_numeric_controls_discriminate_20ms);
        assert_eq!(bundle.summary.overall_listening_status, STATUS_NOT_RUN);
        (
            bundle.receipt_path,
            bundle.index_path,
            bundle.wav_paths,
            bundle.manifest_paths,
        )
    };

    assert!(receipt_path.is_file(), "receipt survives producer drop");
    assert!(index_path.is_file(), "index survives producer drop");
    for path in wav_paths.iter().chain(&manifest_paths) {
        assert!(path.is_file(), "artifact survives drop: {}", path.display());
        assert!(fs::metadata(path).expect("artifact metadata").len() > 0);
    }

    let parsed: Value =
        serde_json::from_slice(&fs::read(&receipt_path).expect("read persisted receipt"))
            .expect("valid persisted receipt");
    assert_eq!(parsed["all_numeric_controls_discriminate_20ms"], true);
    assert_eq!(parsed["engine"], ENGINE_ID);
    assert_eq!(parsed["overall_listening_status"], STATUS_NOT_RUN);
    for row in parsed["rows"].as_array().expect("persisted rows") {
        if let Some(path) = row["wav_path"].as_str() {
            assert!(Path::new(path).is_file(), "referenced WAV survives: {path}");
        }
    }
}

#[kithara::test(native)]
fn real_music_phase_licensed_queue_row_associates_retained_capture_and_verdict() {
    let temp = TestTempDir::new();
    assert_eq!(
        evaluate_licensed_queue_row(None, None).status,
        STATUS_NOT_RUN
    );

    let unrelated_notes = temp.write(
        "unrelated.json",
        br#"{"other_track":{"provenance":"external","profile":"Kick","attacks":[[0,0]]}}"#,
    );
    assert_eq!(
        evaluate_licensed_queue_row(Some(&unrelated_notes), None).status,
        STATUS_NOT_RUN
    );

    let partial_notes = temp.write(
        "partial.json",
        br#"{"library_flac_48k_zvuk_48087747":{"provenance":"manual-v2","profile":"Kick","attacks":[[24000,1]]}}"#,
    );
    let partial = evaluate_licensed_queue_row(Some(&partial_notes), None);
    assert_eq!(partial.status, "incomplete");
    assert!(partial.wav_path.is_none());

    let complete_map: BTreeMap<&str, Value> = QUEUE_REAL_SOURCES
        .into_iter()
        .map(|name| {
            (
                name,
                json!({"provenance":"manual-v2","profile":"Kick","attacks":[[24000,1]]}),
            )
        })
        .collect();
    let complete_notes = temp.write(
        "complete.json",
        &serde_json::to_vec(&complete_map).expect("serialize complete notes"),
    );

    let capture_root = temp.path().join("queue-capture");
    fs::create_dir_all(&capture_root).expect("create queue capture root");
    let stale_set =
        AudioArtifactSet::new(&capture_root, "queue321-stale", 48_000, 2).expect("stale set");
    let mut stale_rec = stale_set.recording("output", Some(2)).expect("stale rec");
    stale_rec.push(&[0.1, -0.1, 0.2, -0.2]).expect("stale pcm");
    let stale_wav = audio_artifact_path(&AudioArtifactSet::finish(stale_rec).expect("stale wav"))
        .expect("stale wav path");
    let stale_manifest = audio_artifact_path(
        &stale_set
            .write_manifest(&queue_capture_manifest("manual-v1", "passed"))
            .expect("stale manifest"),
    )
    .expect("stale manifest path");
    stale_set
        .append_index(&stale_manifest, Some(&stale_wav), None)
        .expect("stale index");
    assert_eq!(
        evaluate_licensed_queue_row(Some(&complete_notes), Some(&capture_root)).status,
        "annotations_ready"
    );

    let set = AudioArtifactSet::new(&capture_root, "queue321-real", 48_000, 2).expect("queue set");
    let mut rec = set.recording("output", Some(2)).expect("queue recording");
    rec.push(&[0.25, -0.25, 0.5, -0.5]).expect("queue samples");
    let wav_path =
        audio_artifact_path(&AudioArtifactSet::finish(rec).expect("queue wav")).expect("wav path");
    let manifest_path = audio_artifact_path(
        &set.write_manifest(&queue_capture_manifest("manual-v2", "passed"))
            .expect("queue manifest"),
    )
    .expect("manifest path");
    set.append_index(&manifest_path, Some(&wav_path), None)
        .expect("queue index");
    set.append_index(&manifest_path, None, None)
        .expect("recovery entry with null output");

    let captured = evaluate_licensed_queue_row(Some(&complete_notes), Some(&capture_root));
    assert_eq!(captured.status, "captured");
    assert_eq!(captured.numeric_verdict, "passed");
    assert_eq!(captured.listening_status, LISTENING_AWAITING_REVIEW);
    assert_eq!(captured.engine, "OfflineHostRender Signalsmith rate");
    assert_eq!(captured.wav_path.as_deref(), Some(wav_path.as_path()));
}

fn scored_pop_fixture(hash: &str) -> Value {
    json!({
        "split": "dev",
        "pairs": [
            {
                "from": "101",
                "to": "102",
                "mode": "next",
                "host": {
                    "status": "captured",
                    "sample_rate": 48_000,
                    "channels": 2,
                    "target_bpm": 120.0,
                    "decoder_backend": "symphonia",
                    "start_frames": [0, 1],
                    "outgoing_end_frame": 3,
                    "frames": 4,
                    "pcm_sha256": hash
                },
                "pcm": { "status": "passed" }
            },
            {
                "from": "102",
                "to": "103",
                "mode": "natural",
                "host": {
                    "status": "not run",
                    "reason": "missing final grid"
                },
                "pcm": { "status": "indeterminate" }
            }
        ]
    })
}

#[kithara::test(native)]
fn real_music_phase_licensed_pop_rows_render_all_scored_pairs_with_integrity_checks() {
    let temp = TestTempDir::new();
    let output_root = temp.path().join("pop-output");
    fs::create_dir_all(&output_root).expect("create pop output root");

    let absent = evaluate_licensed_pop_rows(&output_root, None);
    assert_eq!(absent.len(), 1);
    assert_eq!(absent[0].status, STATUS_NOT_RUN);

    let pop_dir = temp.path().join("pop-corpus");
    fs::create_dir_all(&pop_dir).expect("create synthetic pop dir");
    fs::write(
        pop_dir.join("corpus.json"),
        br#"{"tracks":[{"id":"101"},{"id":"102"},{"id":"103"}]}"#,
    )
    .expect("write synthetic corpus");
    fs::write(pop_dir.join("101.mp3"), b"audio").expect("write track 101");
    assert_eq!(
        evaluate_licensed_pop_rows(&output_root, Some(&pop_dir))[0].status,
        "incomplete"
    );

    fs::write(pop_dir.join("102.mp3"), b"audio").expect("write track 102");
    fs::write(pop_dir.join("103.mp3"), b"audio").expect("write track 103");
    assert_eq!(
        evaluate_licensed_pop_rows(&output_root, Some(&pop_dir))[0].status,
        "corpus_present_awaiting_capture"
    );

    let expected_samples = [0.25_f32, -0.25, 0.5, -0.5, 0.125, -0.125, 0.0, 0.0];
    let pcm_bytes: Vec<u8> = expected_samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    fs::write(pop_dir.join(format!("{hash}.f32le")), &pcm_bytes).expect("write pop f32le");
    fs::write(
        pop_dir.join("run1-dev.scored.json"),
        serde_json::to_vec(&scored_pop_fixture(hash)).expect("serialize scored report"),
    )
    .expect("write scored report");

    let rows = evaluate_licensed_pop_rows(&output_root, Some(&pop_dir));
    assert_eq!(rows.len(), 2);

    let first = &rows[0];
    assert_eq!(first.status, "rendered");
    assert_eq!(first.numeric_verdict, "passed");
    assert_eq!(first.listening_status, LISTENING_AWAITING_REVIEW);
    assert_eq!(first.engine, "OfflineHostRender Signalsmith (symphonia)");
    assert_eq!(first.inputs, ["101", "102"]);
    let wav_path = first.wav_path.as_ref().expect("rendered licensed Pop WAV");
    assert!(wav_path.is_file());
    let decoded = decode_f32_wav(
        &fs::read(wav_path).expect("read rendered Pop WAV"),
        48_000,
        2,
    );
    assert_eq!(decoded.len(), expected_samples.len());
    for (actual, expected) in decoded.iter().zip(expected_samples) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }

    let second = &rows[1];
    assert_eq!(second.status, STATUS_NOT_RUN);
    assert_eq!(second.numeric_verdict, STATUS_NOT_RUN);
    assert_eq!(second.listening_status, STATUS_NOT_RUN);
    assert_eq!(second.inputs, ["102", "103"]);
    assert!(second.wav_path.is_none());
}
