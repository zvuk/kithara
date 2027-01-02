use std::{
    collections::{BTreeMap, VecDeque},
    env,
    fmt::Write as _,
    fs, io,
    num::NonZeroU32,
    ops::Range,
    path::{Path, PathBuf},
};

use kithara::{
    platform::time::Duration,
    signal::{AudioSpec, SourceSpan},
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
use serde::{Deserialize, Serialize};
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

fn sha256_schedule(block: &[u8]) -> [u32; 64] {
    let mut schedule = [0_u32; 64];
    for (word, chunk) in schedule[..16].iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_be_bytes(chunk.try_into().expect("4-byte SHA-256 word"));
    }
    for i in 16..64 {
        let s0 = schedule[i - 15].rotate_right(7)
            ^ schedule[i - 15].rotate_right(18)
            ^ (schedule[i - 15] >> 3);
        let s1 = schedule[i - 2].rotate_right(17)
            ^ schedule[i - 2].rotate_right(19)
            ^ (schedule[i - 2] >> 10);
        schedule[i] = schedule[i - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[i - 7])
            .wrapping_add(s1);
    }
    schedule
}

fn sha256_compress(hash: &mut [u32; 8], block: &[u8]) {
    const ROUND_KEYS: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let schedule = sha256_schedule(block);
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *hash;
    for (&round_key, &word) in ROUND_KEYS.iter().zip(&schedule) {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(round_key)
            .wrapping_add(word);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    for (slot, delta) in hash.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(delta);
    }
}

fn sha256_hex(data: &[u8]) -> String {
    const INITIAL: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = u64::try_from(data.len())
        .expect("input length fits u64")
        .checked_mul(8)
        .expect("input bit length fits u64");
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    let mut hash = INITIAL;
    for block in padded.chunks_exact(64) {
        sha256_compress(&mut hash, block);
    }
    let mut out = String::with_capacity(64);
    for word in hash {
        write!(&mut out, "{word:08x}").expect("hex formatting succeeds");
    }
    out
}

pub(crate) fn pcm_f32_sha256_hex(samples: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    sha256_hex(&bytes)
}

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
    wav_path: Option<PathBuf>,
    reason: Option<String>,
    provenance: Option<Value>,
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
        wav_path: Some(artifact.wav_path.clone()),
        reason: None,
        provenance: Some(json!({"manifest_path": artifact.manifest_path})),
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
        wav_path: None,
        reason: Some(reason.to_owned()),
        provenance: None,
        cohort: cohort.to_owned(),
        corpus: corpus.to_owned(),
        engine: ENGINE_ID.to_owned(),
        listening_status: STATUS_NOT_RUN.to_owned(),
        numeric_verdict: STATUS_NOT_RUN.to_owned(),
        status: STATUS_NOT_RUN.to_owned(),
        inputs,
    }
}

fn recomputed_p95(values: &[Value]) -> Option<u64> {
    let mut sorted = Vec::with_capacity(values.len());
    for value in values {
        sorted.push(value.as_i64()?.unsigned_abs());
    }
    sorted.sort_unstable();
    let index = (sorted.len() * 95).div_ceil(100).checked_sub(1)?;
    sorted.get(index).copied()
}

fn has_per_channel_variation(interleaved_stereo: &[f32], threshold: f32) -> bool {
    let (frames, remainder) = interleaved_stereo.as_chunks::<2>();
    if !remainder.is_empty() || frames.is_empty() {
        return false;
    }
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for &[left, right] in frames {
        if !left.is_finite() || !right.is_finite() {
            return false;
        }
        min[0] = min[0].min(left);
        max[0] = max[0].max(left);
        min[1] = min[1].min(right);
        max[1] = max[1].max(right);
    }
    (max[0] - min[0]) > threshold && (max[1] - min[1]) > threshold
}

fn has_unique_consumed_ownership(
    consumed_positions: &[i64],
    candidates: &[i64],
    radius: u64,
) -> bool {
    consumed_positions.len() == candidates.len()
        && candidates.iter().enumerate().all(|(index, &candidate)| {
            consumed_positions[index].abs_diff(candidate) <= radius
                && consumed_positions
                    .iter()
                    .filter(|&&consumed| consumed.abs_diff(candidate) <= radius)
                    .count()
                    == 1
        })
}

fn parse_qualified_side(
    side: &Value,
    window_start: i64,
    window_end: i64,
    overlap_start: i64,
    overlap_end: i64,
    rate: u32,
) -> Option<Vec<(i64, i64)>> {
    let radius = u64::from(rate) / 12;
    let notes = side["annotations"].as_array().filter(|n| n.len() >= 4)?;
    let offsets = side["offsets"]
        .as_array()
        .filter(|o| o.len() == notes.len())?;
    let candidates = side["candidates"]
        .as_array()
        .filter(|c| c.len() == notes.len())?;
    if !side["inverted"].as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    let parsed_notes: Vec<(i64, u64, i64)> = notes
        .iter()
        .map(|note| {
            let host = note["host"].as_i64()?;
            let source = note["source"].as_u64()?;
            let consumed = note["consumed"].as_i64()?;
            ((window_start..window_end).contains(&host)
                && (overlap_start..overlap_end).contains(&consumed))
            .then_some((host, source, consumed))
        })
        .collect::<Option<_>>()?;
    if !parsed_notes
        .windows(2)
        .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 < pair[1].1 && pair[0].2 < pair[1].2)
    {
        return None;
    }
    let parsed_offsets: Vec<i64> = offsets.iter().map(Value::as_i64).collect::<Option<_>>()?;
    let mut parsed_candidates: Vec<i64> = candidates
        .iter()
        .map(Value::as_i64)
        .collect::<Option<_>>()?;
    let expected_candidates: Vec<i64> = parsed_notes
        .iter()
        .zip(&parsed_offsets)
        .map(|((host, _, _), offset)| host.checked_add(*offset))
        .collect::<Option<_>>()?;
    let consumed_positions: Vec<i64> = parsed_notes.iter().map(|(_, _, c)| *c).collect();
    if !has_unique_consumed_ownership(&consumed_positions, &expected_candidates, radius) {
        return None;
    }
    let mut sorted_expected = expected_candidates;
    parsed_candidates.sort_unstable();
    sorted_expected.sort_unstable();
    if parsed_candidates != sorted_expected {
        return None;
    }
    let computed_p95 = recomputed_p95(offsets)?;
    if side["p95"].as_u64() != Some(computed_p95) || computed_p95 * 2000 > u64::from(rate) * 15 {
        return None;
    }
    Some(
        parsed_notes
            .into_iter()
            .zip(parsed_offsets)
            .map(|((host, _, _), offset)| (host, offset))
            .collect(),
    )
}

fn oracle_window_is_qualified_pass(
    window: &Value,
    overlap_start: i64,
    overlap_end: i64,
    rate: u32,
) -> bool {
    if window["verdict"] != "Passed" {
        return false;
    }
    let Some((window_start, window_end)) = window["frames"]["start"]
        .as_i64()
        .zip(window["frames"]["end"].as_i64())
    else {
        return false;
    };
    let Some(sides) = window["sides"].as_array().filter(|sides| sides.len() == 2) else {
        return false;
    };
    let Some(left) = parse_qualified_side(
        &sides[0],
        window_start,
        window_end,
        overlap_start,
        overlap_end,
        rate,
    ) else {
        return false;
    };
    let Some(right) = parse_qualified_side(
        &sides[1],
        window_start,
        window_end,
        overlap_start,
        overlap_end,
        rate,
    ) else {
        return false;
    };
    let mut expected_mutual = Vec::new();
    for (host_a, off_a) in &left {
        if let Some((_, off_b)) = right.iter().find(|(host_b, _)| host_b == host_a) {
            expected_mutual.push(off_b - off_a);
        }
    }
    let Some(mutual) = window["mutual"]
        .as_array()
        .filter(|m| m.len() >= 4 && m.len() == expected_mutual.len())
    else {
        return false;
    };
    let mutual_matches = mutual
        .iter()
        .zip(&expected_mutual)
        .all(|(actual, expected)| actual.as_i64() == Some(*expected));
    let mutual_p95_ok = recomputed_p95(mutual).is_some_and(|computed| {
        window["mutual_p95"].as_u64() == Some(computed) && computed * 1000 <= u64::from(rate) * 15
    });
    let polarity_ok = !window["min_kick_correlation"]
        .as_f64()
        .is_some_and(|corr| corr < 0.0)
        && !window["min_kick_host_correlation"]
            .as_f64()
            .is_some_and(|corr| corr < 0.0);
    mutual_matches && mutual_p95_ok && polarity_ok
}

fn wav_frame_count(path: &Path, expected_rate: u32, expected_channels: u16) -> Option<i64> {
    const HEADER: usize = 44;

    let bytes = fs::read(path).ok()?;
    let block_align = expected_channels.checked_mul(4)?;
    let byte_rate = expected_rate.checked_mul(u32::from(block_align))?;
    let expected_riff_size = u32::try_from(bytes.len().checked_sub(8)?).ok()?;
    if bytes.len() < HEADER
        || &bytes[0..4] != b"RIFF"
        || u32::from_le_bytes(bytes[4..8].try_into().ok()?) != expected_riff_size
        || &bytes[8..16] != b"WAVEfmt "
        || u32::from_le_bytes(bytes[16..20].try_into().ok()?) != 16
        || u16::from_le_bytes(bytes[20..22].try_into().ok()?) != 3
        || u16::from_le_bytes(bytes[22..24].try_into().ok()?) != expected_channels
        || u32::from_le_bytes(bytes[24..28].try_into().ok()?) != expected_rate
        || u32::from_le_bytes(bytes[28..32].try_into().ok()?) != byte_rate
        || u16::from_le_bytes(bytes[32..34].try_into().ok()?) != block_align
        || u16::from_le_bytes(bytes[34..36].try_into().ok()?) != 32
        || &bytes[36..40] != b"data"
    {
        return None;
    }
    let data_bytes = usize::try_from(u32::from_le_bytes(bytes[40..44].try_into().ok()?)).ok()?;
    let frame_bytes = usize::from(block_align);
    if bytes.len() != HEADER + data_bytes || !data_bytes.is_multiple_of(frame_bytes) {
        return None;
    }
    i64::try_from(data_bytes / frame_bytes).ok()
}

fn twin_window_discriminates_20ms(original: &Value, twin: &Value, rate: u32) -> bool {
    let delay = i64::from(rate) / 50;
    let tolerance = u64::from(rate) / 1000;
    let radius = u64::from(rate) / 12;
    if original["frames"] != twin["frames"]
        || twin["verdict"] != "Failed"
        || original["sides"][0]["profile"] != twin["sides"][0]["profile"]
        || original["sides"][1]["profile"] != twin["sides"][1]["profile"]
        || original["sides"][0]["offsets"] != twin["sides"][0]["offsets"]
        || original["sides"][0]["annotations"] != twin["sides"][0]["annotations"]
        || original["sides"][1]["annotations"] != twin["sides"][1]["annotations"]
        || original["sides"][0]["candidates"] != twin["sides"][0]["candidates"]
    {
        return false;
    }
    let Some(before) = original["sides"][1]["offsets"]
        .as_array()
        .filter(|offsets| !offsets.is_empty())
    else {
        return false;
    };
    let Some(after) = twin["sides"][1]["offsets"]
        .as_array()
        .filter(|offsets| offsets.len() == before.len())
    else {
        return false;
    };
    let Some(notes) = twin["sides"][1]["annotations"]
        .as_array()
        .filter(|n| n.len() == after.len())
    else {
        return false;
    };
    let Some(candidates) = twin["sides"][1]["candidates"]
        .as_array()
        .filter(|c| c.len() == after.len())
    else {
        return false;
    };
    let Some(mut parsed_candidates) = candidates
        .iter()
        .map(Value::as_i64)
        .collect::<Option<Vec<i64>>>()
    else {
        return false;
    };
    let Some(expected_candidates) = notes
        .iter()
        .zip(after)
        .map(|(note, off)| note["host"].as_i64()?.checked_add(off.as_i64()?))
        .collect::<Option<Vec<i64>>>()
    else {
        return false;
    };
    let Some(consumed_positions) = notes
        .iter()
        .map(|note| note["consumed"].as_i64())
        .collect::<Option<Vec<i64>>>()
    else {
        return false;
    };
    if !has_unique_consumed_ownership(&consumed_positions, &expected_candidates, radius) {
        return false;
    }
    let mut sorted_expected = expected_candidates;
    parsed_candidates.sort_unstable();
    sorted_expected.sort_unstable();
    if parsed_candidates != sorted_expected
        || recomputed_p95(after).is_none_or(|p| twin["sides"][1]["p95"].as_u64() != Some(p))
    {
        return false;
    }
    before.iter().zip(after).all(|(a, b)| {
        a.as_i64()
            .zip(b.as_i64())
            .is_some_and(|(a, b)| (b - a).abs_diff(delay) <= tolerance)
    })
}

fn queue_transition_annotations_match_declared(transition: &Value, host_beats: &[i64]) -> bool {
    let Some(coords) = transition["coordinates"]
        .as_array()
        .filter(|c| c.len() == 2)
    else {
        return false;
    };
    let Some(first_host_beat) = transition["first_host_beat"].as_i64() else {
        return false;
    };
    let Some(windows) = transition["observed"]["windows"]
        .as_array()
        .filter(|w| !w.is_empty())
    else {
        return false;
    };
    let Some(shifted_windows) = transition["shifted_20ms"]["windows"]
        .as_array()
        .filter(|w| w.len() == windows.len())
    else {
        return false;
    };
    for side in 0..2 {
        let Some(declared_profile) = coords[side]["annotation_profile"]
            .as_str()
            .filter(|p| matches!(*p, "Kick" | "Backbeat"))
        else {
            return false;
        };
        let Some(declared) = coords[side]["annotation_attacks"].as_array() else {
            return false;
        };
        let mut declared_pairs = Vec::new();
        for pair in declared {
            let Some(items) = pair.as_array().filter(|a| a.len() == 2) else {
                return false;
            };
            let (Some(source), Some(beat)) = (items[0].as_u64(), items[1].as_i64()) else {
                return false;
            };
            if let Ok(idx) = usize::try_from(beat - first_host_beat)
                && let Some(&host) = host_beats.get(idx)
            {
                declared_pairs.push((source, host));
            }
        }
        if declared_pairs.len() < 4 {
            return false;
        }
        for (window, shifted) in windows.iter().zip(shifted_windows) {
            if window["sides"][side]["profile"].as_str() != Some(declared_profile)
                || shifted["sides"][side]["profile"].as_str() != Some(declared_profile)
            {
                return false;
            }
            let Some((w_start, w_end)) = window["frames"]["start"]
                .as_i64()
                .zip(window["frames"]["end"].as_i64())
            else {
                return false;
            };
            let mut expected: Vec<(u64, i64)> = declared_pairs
                .iter()
                .copied()
                .filter(|&(_, host)| (w_start..w_end).contains(&host))
                .collect();
            let Some(notes) = window["sides"][side]["annotations"].as_array() else {
                return false;
            };
            let Some(mut actual) = notes
                .iter()
                .map(|note| note["source"].as_u64().zip(note["host"].as_i64()))
                .collect::<Option<Vec<(u64, i64)>>>()
            else {
                return false;
            };
            expected.sort_unstable();
            actual.sort_unstable();
            if actual != expected {
                return false;
            }
        }
    }
    true
}

fn window_slice_has_variation(
    interleaved_stereo: &[f32],
    start_frame: i64,
    end_frame: i64,
    threshold: f32,
) -> bool {
    let Some(start) = usize::try_from(start_frame)
        .ok()
        .and_then(|f| f.checked_mul(2))
    else {
        return false;
    };
    let Some(end) = usize::try_from(end_frame)
        .ok()
        .and_then(|f| f.checked_mul(2))
    else {
        return false;
    };
    interleaved_stereo
        .get(start..end)
        .is_some_and(|slice| has_per_channel_variation(slice, threshold))
}

fn host_beats_cover_complete_four_bars(
    host_beats: &[i64],
    overlap_start: i64,
    overlap_end: i64,
) -> bool {
    let in_overlap = host_beats
        .iter()
        .filter(|&&at| overlap_start <= at && at <= overlap_end)
        .count();
    if in_overlap < 17 {
        return false;
    }
    let Some(first) = host_beats
        .windows(17)
        .find(|b| b[0] >= overlap_start && b[16] <= overlap_end)
        .map(|b| b[0])
    else {
        return false;
    };
    let Some(last) = host_beats
        .windows(17)
        .rfind(|b| b[0] >= overlap_start && b[16] <= overlap_end)
        .map(|b| b[16])
    else {
        return false;
    };
    let leading_ok = first == overlap_start
        || host_beats
            .windows(18)
            .any(|b| b[0] <= overlap_start && b[1] == first && b[17] <= overlap_end);
    let trailing_ok = last == overlap_end
        || host_beats
            .windows(18)
            .any(|b| b[16] == last && b[17] >= overlap_end);
    leading_ok && trailing_ok
}

fn queue_windows_share_consistent_evidence(windows: &[Value]) -> bool {
    for side in 0..2 {
        let mut known: BTreeMap<i64, (&Value, &Value)> = BTreeMap::new();
        for window in windows {
            let Some(notes) = window["sides"][side]["annotations"].as_array() else {
                return false;
            };
            let Some(offsets) = window["sides"][side]["offsets"]
                .as_array()
                .filter(|o| o.len() == notes.len())
            else {
                return false;
            };
            for (note, offset) in notes.iter().zip(offsets) {
                let Some(host) = note["host"].as_i64() else {
                    return false;
                };
                if let Some(&(prev_note, prev_offset)) = known.get(&host) {
                    if prev_note != note || prev_offset != offset {
                        return false;
                    }
                } else {
                    known.insert(host, (note, offset));
                }
            }
        }
    }
    true
}

fn remeasure_queue_transition_from_wav(
    transition: &Value,
    rate: u32,
    overlap_start: i64,
    overlap_end: i64,
    host_beats: &[i64],
    wav_samples: &[f32],
    capture_root: &Path,
) -> Option<()> {
    let shas = transition["other_pcm_sha256"]
        .as_array()
        .filter(|arr| arr.len() == 2)?;
    let start_idx = usize::try_from(overlap_start).ok()?.checked_mul(2)?;
    let end_idx = usize::try_from(overlap_end).ok()?.checked_mul(2)?;
    let master_overlap = wav_samples.get(start_idx..end_idx)?;
    let (master_frames, rem) = master_overlap.as_chunks::<2>();
    if !rem.is_empty() {
        return None;
    }
    let expected_bytes = u64::try_from(master_frames.len()).ok()?.checked_mul(8)?;
    let mut stems = [Vec::new(), Vec::new()];
    let mut profiles = [Percussion::Kick; 2];
    let mut attacks = [Vec::new(), Vec::new()];
    let windows = transition["observed"]["windows"].as_array()?;
    for side in 0..2 {
        let sha = shas[side].as_str().filter(|h| is_valid_sha256_hex(h))?;
        let bytes = fs::read(capture_root.join(format!("{sha}.f32le"))).ok()?;
        if u64::try_from(bytes.len()).ok()? != expected_bytes || sha256_hex(&bytes) != sha {
            return None;
        }
        let other_frames = decode_pop_stereo_frames(&bytes)?;
        stems[side] = master_frames
            .iter()
            .zip(&other_frames)
            .map(|(m, o)| [m[0] - o[0], m[1] - o[1]])
            .collect();
        profiles[side] = match transition["coordinates"][side]["annotation_profile"].as_str()? {
            "Kick" => Percussion::Kick,
            "Backbeat" => Percussion::Backbeat,
            _ => return None,
        };
        let mut by_host: BTreeMap<i64, Attack> = BTreeMap::new();
        for window in windows {
            for note in window["sides"][side]["annotations"].as_array()? {
                let host = note["host"].as_i64()?;
                let source = note["source"].as_u64()?;
                let consumed = note["consumed"].as_i64()?;
                by_host.entry(host).or_insert(Attack {
                    source,
                    consumed: Some(consumed),
                    host,
                });
            }
        }
        attacks[side] = by_host.into_values().collect();
    }
    let decks = [
        Deck {
            profile: profiles[0],
            pcm: &stems[0],
            attacks: &attacks[0],
        },
        Deck {
            profile: profiles[1],
            pcm: &stems[1],
            attacks: &attacks[1],
        },
    ];
    let [obs, shifted] = measure_with_twin(rate, overlap_start..overlap_end, host_beats, decks);
    if serde_json::to_value(&obs).ok().as_ref() != Some(&transition["observed"])
        || serde_json::to_value(&shifted).ok().as_ref() != Some(&transition["shifted_20ms"])
    {
        return None;
    }
    Some(())
}

fn validated_queue_verdict(
    phase: &Value,
    wav_samples: &[f32],
    capture_root: Option<&Path>,
) -> &'static str {
    let Ok(wav_frames) = i64::try_from(wav_samples.len() / 2) else {
        return "indeterminate";
    };
    let declared = phase["licensed_corpus"].as_str().unwrap_or(STATUS_NOT_RUN);
    if declared != "passed" {
        return match declared {
            "failed" => "failed",
            "incomplete" => "incomplete",
            STATUS_NOT_RUN => STATUS_NOT_RUN,
            _ => "indeterminate",
        };
    }
    let rate = u32::try_from(phase["rate"].as_u64().unwrap_or(0)).unwrap_or(0);
    if !matches!(rate, 44_100 | 48_000)
        || phase["annotated_transitions"].as_u64() != Some(4)
        || phase["qualified_transitions"].as_u64() != Some(4)
    {
        return "indeterminate";
    }
    let Some(transitions) = phase["transitions"].as_array().filter(|t| t.len() == 4) else {
        return "indeterminate";
    };
    let mut prev_end = 0_i64;
    for transition in transitions {
        let observed = &transition["observed"];
        let shifted = &transition["shifted_20ms"];
        let Some(obs_windows) = observed["windows"].as_array().filter(|w| !w.is_empty()) else {
            return "indeterminate";
        };
        let Some(shift_windows) = shifted["windows"]
            .as_array()
            .filter(|w| w.len() == obs_windows.len())
        else {
            return "indeterminate";
        };
        let Some(host_beats) = transition["host_beats"]
            .as_array()
            .and_then(|arr| arr.iter().map(Value::as_i64).collect::<Option<Vec<i64>>>())
            .filter(|beats| beats.len() >= 17 && beats.windows(2).all(|pair| pair[0] < pair[1]))
        else {
            return "indeterminate";
        };
        let Some(overlap_start) = transition["overlap_frames"]["start"].as_i64() else {
            return "indeterminate";
        };
        let Some(overlap_end) = transition["overlap_frames"]["end"].as_i64() else {
            return "indeterminate";
        };
        if transition["shift_discriminated"] != true
            || observed["complete"] != true
            || shifted["complete"] != false
            || overlap_start < prev_end
            || overlap_end <= overlap_start
            || overlap_end > wav_frames
            || !host_beats_cover_complete_four_bars(&host_beats, overlap_start, overlap_end)
            || !queue_transition_annotations_match_declared(transition, &host_beats)
        {
            return "indeterminate";
        }
        let empty = Deck {
            profile: Percussion::Kick,
            pcm: &[],
            attacks: &[],
        };
        let expected = measure_phase(rate, overlap_start..overlap_end, &host_beats, &[empty; 2]);
        let windows_ok = !expected.windows.is_empty()
            && obs_windows.len() == expected.windows.len()
            && obs_windows
                .iter()
                .zip(shift_windows.iter().zip(&expected.windows))
                .all(|(orig, (twin, exp))| {
                    orig["frames"]["start"].as_i64() == Some(exp.frames.start)
                        && orig["frames"]["end"].as_i64() == Some(exp.frames.end)
                        && exp.frames.end <= wav_frames
                        && window_slice_has_variation(
                            wav_samples,
                            exp.frames.start,
                            exp.frames.end,
                            0.01,
                        )
                        && oracle_window_is_qualified_pass(orig, overlap_start, overlap_end, rate)
                        && twin_window_discriminates_20ms(orig, twin, rate)
                });
        if !windows_ok
            || !queue_windows_share_consistent_evidence(obs_windows)
            || !queue_windows_share_consistent_evidence(shift_windows)
        {
            return "indeterminate";
        }
        if let Some(root) = capture_root
            && remeasure_queue_transition_from_wav(
                transition,
                rate,
                overlap_start,
                overlap_end,
                &host_beats,
                wav_samples,
                root,
            )
            .is_none()
        {
            return "indeterminate";
        }
        prev_end = overlap_end;
    }
    "passed"
}

fn queue_capture_matches_notes(phase: &Value, expected: &BTreeMap<String, Value>) -> bool {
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
                    expected.get(*name).is_some_and(|note| {
                        coord["fixture"].as_str() == Some(*name)
                            && coord["annotation_source"] == note["provenance"]
                            && coord["annotation_profile"] == note["profile"]
                            && coord["annotation_attacks"] == note["attacks"]
                    })
                })
        })
}

fn queue_wav_matches_manifest(
    manifest: &Value,
    phase: &Value,
    output_str: &str,
    output_path: &Path,
    rate: u32,
) -> Option<Vec<f32>> {
    if manifest["output"].as_str() != Some(output_str) {
        return None;
    }
    let wav_frames = wav_frame_count(output_path, rate, 2)?;
    let wav_frames_u64 = u64::try_from(wav_frames).ok()?;
    if manifest["frames"].as_u64() != Some(wav_frames_u64)
        || manifest["evidence"]["queue321_final_checks"]["frames"].as_u64() != Some(wav_frames_u64)
    {
        return None;
    }
    let master_sha = phase["master_pcm_sha256"].as_str()?;
    let output_sha = phase["output_pcm_sha256"].as_str();
    let wav_bytes = fs::read(output_path).ok()?;
    let pcm_bytes = wav_bytes.get(44..)?;
    let actual_pcm_sha = sha256_hex(pcm_bytes);
    if actual_pcm_sha != master_sha && output_sha != Some(actual_pcm_sha.as_str()) {
        return None;
    }
    let (chunks, remainder) = pcm_bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    let mut samples = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        samples.push(f32::from_le_bytes(*chunk));
    }
    has_per_channel_variation(&samples, 0.01).then_some(samples)
}

struct RetainedQueueCapture {
    reason: Option<String>,
    wav_path: Option<PathBuf>,
    engine: String,
    numeric_verdict: String,
    provenance: Value,
}

fn find_retained_queue_capture(
    capture_root: &Path,
    expected_notes: &BTreeMap<String, Value>,
) -> Option<RetainedQueueCapture> {
    let index = fs::read_to_string(capture_root.join("index.jsonl")).ok()?;
    for line in index.lines().rev() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(manifest_str) = entry["manifest"].as_str() else {
            continue;
        };
        let manifest_path = PathBuf::from(manifest_str);
        if !manifest_path.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let checks = &manifest["evidence"]["queue321_final_checks"];
        let phase = &checks["percussion_phase"];
        if !queue_capture_matches_notes(phase, expected_notes) {
            continue;
        }
        let provenance = json!({
            "manifest_path": manifest_path,
            "master_pcm_sha256": phase["master_pcm_sha256"],
            "output_pcm_sha256": phase["output_pcm_sha256"],
        });
        let Some(engine) = phase["engine"]
            .as_str()
            .filter(|engine| !engine.trim().is_empty())
            .map(str::to_owned)
        else {
            return Some(RetainedQueueCapture {
                reason: Some("missing recorded queue engine identity".to_owned()),
                wav_path: None,
                engine: "missing-engine".to_owned(),
                numeric_verdict: "indeterminate".to_owned(),
                provenance,
            });
        };
        if phase["licensed_corpus"].as_str().is_none() {
            return Some(RetainedQueueCapture {
                reason: Some("latest matching queue manifest missing licensed_corpus".to_owned()),
                wav_path: None,
                engine,
                numeric_verdict: "indeterminate".to_owned(),
                provenance,
            });
        }
        let Some(output_str) = entry["output"].as_str() else {
            return Some(RetainedQueueCapture {
                reason: Some("latest matching queue capture has null output WAV".to_owned()),
                wav_path: None,
                engine,
                numeric_verdict: "indeterminate".to_owned(),
                provenance,
            });
        };
        let output_path = PathBuf::from(output_str);
        let rate = u32::try_from(phase["rate"].as_u64().unwrap_or(0)).unwrap_or(0);
        let Some(wav_samples) = output_path
            .is_file()
            .then(|| queue_wav_matches_manifest(&manifest, phase, output_str, &output_path, rate))
            .flatten()
        else {
            return Some(RetainedQueueCapture {
                reason: Some("latest matching queue WAV is missing or digest-invalid".to_owned()),
                wav_path: None,
                engine,
                numeric_verdict: "indeterminate".to_owned(),
                provenance,
            });
        };
        let checks_passed =
            checks["passed"] == true && checks["failures"].as_array().is_some_and(Vec::is_empty);
        let raw_verdict = validated_queue_verdict(phase, &wav_samples, Some(capture_root));
        let verdict = if raw_verdict == "passed" && !checks_passed {
            "failed"
        } else {
            raw_verdict
        };
        return Some(RetainedQueueCapture {
            reason: None,
            wav_path: Some(output_path),
            engine,
            numeric_verdict: verdict.to_owned(),
            provenance,
        });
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
    let mut matched_notes = BTreeMap::new();
    for name in QUEUE_REAL_SOURCES {
        if let Some(entry) = parsed.get(name)
            && entry["provenance"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
            && matches!(entry["profile"].as_str(), Some("Kick" | "Backbeat"))
            && entry["attacks"]
                .as_array()
                .is_some_and(|attacks| !attacks.is_empty())
        {
            matched_notes.insert(name.to_owned(), entry.clone());
        }
    }
    if matched_notes.is_empty() {
        return not_run_row(
            "queue321-five-track-licensed",
            "external_licensed",
            inputs,
            "no matching queue321 source annotations",
        );
    }
    let matched: Vec<String> = matched_notes.keys().cloned().collect();
    if matched_notes.len() < QUEUE_REAL_SOURCES.len() {
        return CorpusReceiptRow {
            wav_path: None,
            reason: Some(format!("annotated {}/5 sources", matched_notes.len())),
            provenance: None,
            cohort: "queue321-five-track-licensed".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine: ENGINE_ID.to_owned(),
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: STATUS_NOT_RUN.to_owned(),
            status: "incomplete".to_owned(),
            inputs: matched,
        };
    }
    if let Some(retained) =
        capture_root.and_then(|root| find_retained_queue_capture(root, &matched_notes))
    {
        let has_wav = retained.wav_path.is_some();
        return CorpusReceiptRow {
            wav_path: retained.wav_path,
            reason: retained.reason,
            provenance: Some(retained.provenance),
            cohort: "queue321-five-track-licensed".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine: retained.engine,
            listening_status: if has_wav {
                LISTENING_AWAITING_REVIEW.to_owned()
            } else {
                STATUS_NOT_RUN.to_owned()
            },
            numeric_verdict: retained.numeric_verdict,
            status: if has_wav {
                "captured".to_owned()
            } else {
                "indeterminate".to_owned()
            },
            inputs: matched,
        };
    }
    CorpusReceiptRow {
        wav_path: None,
        reason: Some("matching queue capture WAV absent in artifact root".to_owned()),
        provenance: None,
        cohort: "queue321-five-track-licensed".to_owned(),
        corpus: "external_licensed".to_owned(),
        engine: ENGINE_ID.to_owned(),
        listening_status: STATUS_NOT_RUN.to_owned(),
        numeric_verdict: STATUS_NOT_RUN.to_owned(),
        status: "annotations_ready".to_owned(),
        inputs: matched,
    }
}

fn is_valid_sha256_hex(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PopNotes {
    profile: Percussion,
    provenance: String,
    attacks: Vec<(u64, i64)>,
}

#[derive(Deserialize, Serialize)]
struct PopSlice {
    origin: Duration,
    words: [u64; 24],
    end: i64,
    start: i64,
    segment: u64,
}

impl PopSlice {
    fn locate(&self, media: Duration) -> Option<i64> {
        let span = SourceSpan::try_from(self.words).ok()?;
        let at = self.origin.checked_add(media)?;
        let mut high = u64::try_from(self.end.checked_sub(self.start)?).ok()?;
        if high > span.output_frames()
            || at < span.position_at(0)?
            || at >= span.position_at(high)?
        {
            return None;
        }
        let mut low = 0;
        while low < high {
            let mid = low + (high - low) / 2;
            if span.position_at(mid)? < at {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        let frame = self.start.checked_add(i64::try_from(low).ok()?)?;
        (frame < self.end).then_some(frame)
    }
}

#[derive(Deserialize, Serialize)]
struct PopTrace(VecDeque<PopSlice>);

impl PopTrace {
    fn consumed(&self, source: u64, frames: &Range<i64>) -> Option<i64> {
        let spec = AudioSpec::mono(NonZeroU32::new(48_000)?);
        let media = spec.duration_for(source).ok()?;
        let mut mapped = self
            .0
            .iter()
            .filter(|s| s.start < frames.end && s.end > frames.start)
            .filter_map(|s| s.locate(media))
            .filter(|at| frames.contains(at));
        let at = mapped.next()?;
        (mapped.next().is_none()
            && self
                .0
                .iter()
                .filter(|s| s.start <= at && at < s.end)
                .count()
                == 1)
            .then_some(at)
    }

    fn attacks(&self, notes: &PopNotes, frames: &Range<i64>) -> Option<Vec<Attack>> {
        if notes.provenance.trim().is_empty()
            || !notes
                .attacks
                .windows(2)
                .all(|p| p[0].0 < p[1].0 && p[0].1 < p[1].1)
        {
            return None;
        }
        let mut out = Vec::with_capacity(notes.attacks.len());
        for &(source, host) in &notes.attacks {
            if !frames.contains(&host) || host % 24_000 != 0 {
                return None;
            }
            out.push(Attack {
                source,
                host,
                consumed: self.consumed(source, frames),
            });
        }
        Some(out)
    }
}

fn decode_pop_stereo_frames(bytes: &[u8]) -> Option<Vec<[f32; 2]>> {
    let (frames, remainder) = bytes.as_chunks::<8>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(frames.len());
    for frame in frames {
        let left = f32::from_le_bytes(frame[0..4].try_into().ok()?);
        let right = f32::from_le_bytes(frame[4..8].try_into().ok()?);
        if !left.is_finite() || !right.is_finite() {
            return None;
        }
        out.push([left, right]);
    }
    Some(out)
}

fn pop_overlap_beats(overlap: &Range<i64>) -> Vec<i64> {
    const PERIOD: i64 = 24_000;
    (overlap.start / PERIOD..=overlap.end / PERIOD + 1)
        .map(|beat| beat * PERIOD)
        .collect()
}

fn validate_pop_phase_evidence(
    pop_root: &Path,
    host: &Value,
    pcm_report: &Value,
    master_samples: &[f32],
    incoming_frame: u64,
    end_frame: u64,
) -> Option<()> {
    let windows = pcm_report["windows"].as_array()?;
    if windows.is_empty() {
        return None;
    }
    let phase = &host["phase"];
    let incoming_i64 = i64::try_from(incoming_frame).ok()?;
    let end_i64 = i64::try_from(end_frame).ok()?;
    if phase["status"] != "isolated"
        || host["limiter_reduction_db"].as_f64() != Some(0.0)
        || !phase["muted_since"]
            .as_i64()
            .is_some_and(|at| (0..=incoming_i64).contains(&at))
    {
        return None;
    }
    let notes: [PopNotes; 2] = serde_json::from_value(pcm_report["annotations"].clone()).ok()?;
    let mapping_sha = phase["mapping_sha256"]
        .as_str()
        .filter(|h| is_valid_sha256_hex(h))?;
    let mapping_bytes = fs::read(pop_root.join(format!("{mapping_sha}.mapping.json"))).ok()?;
    if sha256_hex(&mapping_bytes) != mapping_sha {
        return None;
    }
    let traces: [PopTrace; 2] = serde_json::from_slice(&mapping_bytes).ok()?;
    let incoming_sha = phase["incoming_sha256"]
        .as_str()
        .filter(|h| is_valid_sha256_hex(h))?;
    let incoming_bytes = fs::read(pop_root.join(format!("{incoming_sha}.incoming.f32le"))).ok()?;
    let overlap_frames = end_frame.checked_sub(incoming_frame)?;
    if u64::try_from(incoming_bytes.len()).ok()? != overlap_frames.checked_mul(8)?
        || sha256_hex(&incoming_bytes) != incoming_sha
    {
        return None;
    }
    let incoming_stereo = decode_pop_stereo_frames(&incoming_bytes)?;
    let overlap_start = usize::try_from(incoming_frame).ok()?.checked_mul(2)?;
    let overlap_end = usize::try_from(end_frame).ok()?.checked_mul(2)?;
    let master_overlap = master_samples.get(overlap_start..overlap_end)?;
    let (master_frames, remainder) = master_overlap.as_chunks::<2>();
    if !remainder.is_empty() || master_frames.len() != incoming_stereo.len() {
        return None;
    }
    let outgoing_stereo: Vec<[f32; 2]> = master_frames
        .iter()
        .zip(&incoming_stereo)
        .map(|(m, i)| [m[0] - i[0], m[1] - i[1]])
        .collect();
    let overlap = incoming_i64..end_i64;
    let attacks = [
        traces[0].attacks(&notes[0], &overlap)?,
        traces[1].attacks(&notes[1], &overlap)?,
    ];
    let beats = pop_overlap_beats(&overlap);
    let decks = [
        Deck {
            profile: notes[0].profile,
            pcm: &outgoing_stereo,
            attacks: &attacks[0],
        },
        Deck {
            profile: notes[1].profile,
            pcm: &incoming_stereo,
            attacks: &attacks[1],
        },
    ];
    let remeasured = measure_phase(48_000, overlap, &beats, &decks);
    if (pcm_report["status"] == "passed" && !remeasured.complete)
        || remeasured.windows.len() != windows.len()
    {
        return None;
    }
    for (reported, actual) in windows.iter().zip(&remeasured.windows) {
        if serde_json::to_value(actual).ok().as_ref() != Some(&reported["oracle"]) {
            return None;
        }
        if !window_slice_has_variation(master_samples, actual.frames.start, actual.frames.end, 1e-4)
        {
            return None;
        }
    }
    Some(())
}

fn validate_pop_master_pcm(
    pop_root: &Path,
    host: &Value,
    pcm_report: &Value,
) -> Option<(Vec<f32>, u32, u16, String)> {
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
    let hash = host["pcm_sha256"]
        .as_str()
        .filter(|h| is_valid_sha256_hex(h))?;
    let pcm_path = pop_root.join(format!("{hash}.f32le"));
    let expected_bytes = frames.checked_mul(8)?;
    if fs::metadata(&pcm_path).ok()?.len() != expected_bytes {
        return None;
    }
    let bytes = fs::read(pcm_path).ok()?;
    if sha256_hex(&bytes) != hash {
        return None;
    }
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
    let start = usize::try_from(incoming)
        .ok()?
        .checked_mul(usize::from(channels))?;
    let stop = usize::try_from(end)
        .ok()?
        .checked_mul(usize::from(channels))?;
    let overlap_samples = samples.get(start..stop)?;
    if !has_per_channel_variation(overlap_samples, 1e-4) {
        return None;
    }
    if pcm_report["status"] == "passed"
        || pcm_report["windows"]
            .as_array()
            .is_some_and(|w| !w.is_empty())
    {
        validate_pop_phase_evidence(pop_root, host, pcm_report, &samples, incoming, end)?;
    }
    Some((samples, sample_rate, channels, hash.to_owned()))
}

fn failed_pop_row(
    cohort: String,
    engine: String,
    inputs: Vec<String>,
    reason: &str,
) -> CorpusReceiptRow {
    CorpusReceiptRow {
        wav_path: None,
        reason: Some(reason.to_owned()),
        provenance: None,
        cohort,
        corpus: "external_licensed".to_owned(),
        engine,
        listening_status: STATUS_NOT_RUN.to_owned(),
        numeric_verdict: "failed".to_owned(),
        status: "failed".to_owned(),
        inputs,
    }
}

fn publish_pop_pair_wav(
    output_root: &Path,
    case_id: &str,
    sample_rate: u32,
    channels: u16,
    samples: &[f32],
    manifest: &Value,
) -> io::Result<PathBuf> {
    let frame_count = u64::try_from(samples.len() / usize::from(channels))
        .map_err(|_| io::Error::other("frame count overflow"))?;
    let set = AudioArtifactSet::new(output_root, case_id, sample_rate, channels)?;
    let mut recording = set.recording("mix", Some(frame_count))?;
    recording.push(samples).map_err(io::Error::other)?;
    let wav_reader = AudioArtifactSet::finish(recording)?;
    let wav_path = audio_artifact_path(&wav_reader)?;
    let mut full_manifest = manifest.clone();
    full_manifest["wav_path"] = json!(wav_path);
    let manifest_reader = set.write_manifest(&full_manifest)?;
    let manifest_path = audio_artifact_path(&manifest_reader)?;
    set.append_index(&manifest_path, Some(&wav_path), None)?;
    Ok(wav_path)
}

fn non_captured_pop_row(
    cohort: String,
    engine: String,
    inputs: Vec<String>,
    host: &Value,
    verdict: String,
) -> CorpusReceiptRow {
    let host_status = host["status"].as_str().unwrap_or(STATUS_NOT_RUN);
    let numeric_verdict = if host_status == STATUS_NOT_RUN {
        STATUS_NOT_RUN.to_owned()
    } else if verdict == "passed" {
        if host_status == "failed" {
            "failed".to_owned()
        } else {
            "indeterminate".to_owned()
        }
    } else {
        verdict
    };
    CorpusReceiptRow {
        wav_path: None,
        reason: host["reason"].as_str().map(str::to_owned),
        provenance: None,
        cohort,
        corpus: "external_licensed".to_owned(),
        engine,
        listening_status: STATUS_NOT_RUN.to_owned(),
        numeric_verdict,
        status: host_status.to_owned(),
        inputs,
    }
}

fn pop_capture_sha256(pair: &Value) -> Option<String> {
    let fields = ["from", "to", "mode", "audio_sha256", "grid_sha256", "host"];
    let binding = fields.map(|field| &pair[field]);
    let bytes = serde_json::to_vec(&binding).ok()?;
    Some(sha256_hex(&bytes))
}

fn pop_window_matches_overlap(window: &Value, overlap_start: i64, overlap_end: i64) -> bool {
    const FOUR_BARS_48K: i64 = 384_000;

    let oracle = &window["oracle"];
    let frames_ok = oracle["frames"]["start"]
        .as_i64()
        .zip(oracle["frames"]["end"].as_i64())
        .is_some_and(|(start, end)| {
            start >= overlap_start && end <= overlap_end && end - start == FOUR_BARS_48K
        });
    let metrics_ok = window["status"] == "passed"
        && window["common_beat_count"]
            .as_u64()
            .is_some_and(|count| count >= 4)
        && window["left_abs_p95_ms"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=7.5).contains(&v))
        && window["right_abs_p95_ms"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=7.5).contains(&v))
        && window["mutual_abs_p95_ms"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=15.0).contains(&v));
    frames_ok
        && metrics_ok
        && oracle_window_is_qualified_pass(oracle, overlap_start, overlap_end, 48_000)
}

fn validated_pop_pcm_verdict(pcm: &Value, host: &Value) -> &'static str {
    if pcm["status"] == "failed" {
        return "failed";
    }
    if pcm["status"] != "passed" {
        return "indeterminate";
    }
    let Some((overlap_start, overlap_end)) = host["start_frames"][1]
        .as_i64()
        .zip(host["outgoing_end_frame"].as_i64())
        .filter(|(start, end)| end - start >= 384_000)
    else {
        return "indeterminate";
    };
    let Some(windows) = pcm["windows"].as_array().filter(|w| !w.is_empty()) else {
        return "indeterminate";
    };
    let beats = pop_overlap_beats(&(overlap_start..overlap_end));
    let empty = Deck {
        profile: Percussion::Backbeat,
        pcm: &[],
        attacks: &[],
    };
    let expected = measure_phase(48_000, overlap_start..overlap_end, &beats, &[empty; 2]);
    let coverage_ok = windows.len() == expected.windows.len()
        && windows.iter().zip(&expected.windows).all(|(actual, exp)| {
            actual["oracle"]["frames"]["start"].as_i64() == Some(exp.frames.start)
                && actual["oracle"]["frames"]["end"].as_i64() == Some(exp.frames.end)
                && pop_window_matches_overlap(actual, overlap_start, overlap_end)
        });
    let agg = &pcm["aggregate"];
    let count = u64::try_from(windows.len()).ok();
    let complete_agg = agg["status"] == "passed"
        && agg["window_count"].as_u64() == count
        && agg["scored_window_count"].as_u64() == count
        && agg["incomplete_reasons"] == json!([])
        && agg["left_abs_p95_ms"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=7.5).contains(&v))
        && agg["right_abs_p95_ms"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=7.5).contains(&v))
        && agg["mutual_abs_p95_ms"]
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=15.0).contains(&v));
    if coverage_ok && complete_agg {
        "passed"
    } else {
        "indeterminate"
    }
}

fn render_pop_pair_row(
    output_root: &Path,
    pop_root: &Path,
    split: &str,
    corpus_tracks: &BTreeMap<String, (String, String)>,
    pair: &Value,
) -> CorpusReceiptRow {
    let from = pair["from"].as_str().unwrap_or("unknown");
    let to = pair["to"].as_str().unwrap_or("unknown");
    let mode = pair["mode"].as_str().unwrap_or("unknown");
    let host = &pair["host"];
    let decoder = host["decoder_backend"].as_str().unwrap_or("unknown");
    let engine = format!("OfflineHostRender Signalsmith ({decoder})");
    let cohort = format!("validation-pop-mixing-matrix:{split}:{from}->{to}:{mode}");
    let inputs = vec![from.to_owned(), to.to_owned()];

    let pair_matches_corpus = corpus_tracks
        .get(from)
        .zip(corpus_tracks.get(to))
        .is_some_and(|((split_a, sha_a), (split_b, sha_b))| {
            split_a == split && split_b == split && pair["audio_sha256"] == json!([sha_a, sha_b])
        });
    if !pair_matches_corpus {
        return failed_pop_row(
            cohort,
            engine,
            inputs,
            "pair does not match corpus split or audio_sha256",
        );
    }
    if pop_capture_sha256(pair).as_deref() != pair["capture_sha256"].as_str() {
        return failed_pop_row(cohort, engine, inputs, "pair capture_sha256 mismatch");
    }

    let verdict = validated_pop_pcm_verdict(&pair["pcm"], host).to_owned();

    if host["status"] != "captured" {
        return non_captured_pop_row(cohort, engine, inputs, host, verdict);
    }
    if host["decoder_backend"]
        .as_str()
        .is_none_or(|backend| backend.trim().is_empty() || backend == "unknown")
    {
        return failed_pop_row(
            cohort,
            engine,
            inputs,
            "missing or unknown decoder_backend in captured host",
        );
    }

    let Some((samples, sample_rate, channels, hash)) =
        validate_pop_master_pcm(pop_root, host, &pair["pcm"])
    else {
        return failed_pop_row(
            cohort,
            engine,
            inputs,
            "invalid, missing, or digest-mismatched Master PCM",
        );
    };

    let provenance = json!({
        "audio_sha256": pair["audio_sha256"],
        "grid_sha256": pair["grid_sha256"],
        "capture_sha256": pair["capture_sha256"],
        "pcm_sha256": hash,
    });
    let case_id = format!("pop-licensed-{split}-{from}-{to}-{mode}");
    let manifest = json!({
        "case_id": case_id,
        "cohort": cohort,
        "engine": engine,
        "inputs": inputs,
        "provenance": provenance,
        "pcm_sha256": hash,
        "numeric_verdict": verdict,
        "listening_status": LISTENING_AWAITING_REVIEW,
    });
    let Ok(wav_path) = publish_pop_pair_wav(
        output_root,
        &case_id,
        sample_rate,
        channels,
        &samples,
        &manifest,
    ) else {
        return failed_pop_row(
            cohort,
            engine,
            inputs,
            "failed to publish Pop listening WAV",
        );
    };
    CorpusReceiptRow {
        wav_path: Some(wav_path),
        reason: None,
        provenance: Some(provenance),
        cohort,
        corpus: "external_licensed".to_owned(),
        engine,
        listening_status: LISTENING_AWAITING_REVIEW.to_owned(),
        numeric_verdict: verdict,
        status: "rendered".to_owned(),
        inputs,
    }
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

type CorpusTracks = BTreeMap<String, (String, String)>;

fn load_pop_corpus_tracks(root: &Path) -> Option<(String, Vec<String>, CorpusTracks)> {
    let corpus_bytes = fs::read(root.join("corpus.json")).ok()?;
    let corpus_sha256 = sha256_hex(&corpus_bytes);
    let manifest: Value = serde_json::from_slice(&corpus_bytes).unwrap_or(Value::Null);
    let mut corpus_tracks = BTreeMap::new();
    let mut ids = Vec::new();
    for track in manifest["tracks"].as_array().into_iter().flatten() {
        if let (Some(id), Some(split), Some(sha256)) = (
            track["id"].as_str(),
            track["split"].as_str(),
            track["sha256"].as_str(),
        ) {
            ids.push(id.to_owned());
            corpus_tracks.insert(id.to_owned(), (split.to_owned(), sha256.to_owned()));
        }
    }
    Some((corpus_sha256, ids, corpus_tracks))
}

fn verify_pop_track_audio_files(
    root: &Path,
    ids: &[String],
    corpus_tracks: &CorpusTracks,
) -> Option<CorpusReceiptRow> {
    let mut missing = 0_usize;
    let mut mismatched = 0_usize;
    for id in ids {
        let path = root.join(format!("{id}.mp3"));
        match fs::read(&path) {
            Ok(bytes) => {
                if corpus_tracks
                    .get(id)
                    .is_none_or(|(_, expected)| sha256_hex(&bytes) != *expected)
                {
                    mismatched += 1;
                }
            }
            Err(_) => missing += 1,
        }
    }
    if missing > 0 {
        return Some(CorpusReceiptRow {
            wav_path: None,
            reason: Some(format!(
                "present {}/{} audio files",
                ids.len() - missing,
                ids.len()
            )),
            provenance: None,
            cohort: "validation-pop-mixing-matrix".to_owned(),
            corpus: "external_licensed".to_owned(),
            engine: ENGINE_ID.to_owned(),
            listening_status: STATUS_NOT_RUN.to_owned(),
            numeric_verdict: STATUS_NOT_RUN.to_owned(),
            status: "incomplete".to_owned(),
            inputs: ids.to_vec(),
        });
    }
    if mismatched > 0 {
        return Some(failed_pop_row(
            "validation-pop-mixing-matrix".to_owned(),
            ENGINE_ID.to_owned(),
            ids.to_vec(),
            "track audio SHA-256 does not match corpus.json",
        ));
    }
    None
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
    let Some((corpus_sha256, ids, corpus_tracks)) = load_pop_corpus_tracks(root) else {
        return vec![not_run_row(
            "validation-pop-mixing-matrix",
            "external_licensed",
            default_inputs,
            "KITHARA_POP_ROOT absent",
        )];
    };
    if ids.is_empty() {
        return vec![not_run_row(
            "validation-pop-mixing-matrix",
            "external_licensed",
            default_inputs,
            "corpus.json contains no tracks",
        )];
    }
    if let Some(error_row) = verify_pop_track_audio_files(root, &ids, &corpus_tracks) {
        return vec![error_row];
    }
    let mut rows = Vec::new();
    for report_path in scored_pop_report_paths(root) {
        let Ok(bytes) = fs::read(&report_path) else {
            continue;
        };
        let Ok(report) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(split) = report["split"]
            .as_str()
            .filter(|split| matches!(*split, "dev" | "heldout"))
        else {
            continue;
        };
        if report["corpus_sha256"].as_str() != Some(corpus_sha256.as_str()) {
            continue;
        }
        if let Some(pairs) = report["pairs"].as_array() {
            for pair in pairs {
                rows.push(render_pop_pair_row(
                    output_root,
                    root,
                    split,
                    &corpus_tracks,
                    pair,
                ));
            }
        }
    }
    if rows.is_empty() {
        return vec![CorpusReceiptRow {
            wav_path: None,
            reason: Some(
                "scored Pop reports (*.scored.json) absent in KITHARA_POP_ROOT".to_owned(),
            ),
            provenance: None,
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

fn queue_track_attacks(
    track_index: usize,
    offset_frame: u64,
    bars_per_transition: u64,
) -> Vec<[u64; 2]> {
    let beats_per_transition = bars_per_transition * 4;
    let mut attacks = Vec::new();
    let start_t = track_index.saturating_sub(1);
    let end_t = track_index.min(3);
    for transition in start_t..=end_t {
        let first_beat =
            u64::try_from(transition).expect("transition fits u64") * beats_per_transition;
        for local_beat in (1_u64..beats_per_transition).step_by(2) {
            attacks.push([offset_frame + local_beat * 24_000, first_beat + local_beat]);
        }
    }
    attacks
}

fn queue_capture_manifest(
    provenance: &str,
    attack_offset: u64,
    verdict: &str,
    include_phase_reports: bool,
) -> Value {
    queue_capture_manifest_with_bars(provenance, attack_offset, verdict, include_phase_reports, 4)
}

fn queue_capture_manifest_with_bars(
    provenance: &str,
    attack_offset: u64,
    verdict: &str,
    include_phase_reports: bool,
    bars_per_transition: usize,
) -> Value {
    let beats_per_transition = bars_per_transition * 4;
    let frames_per_transition =
        i64::try_from(beats_per_transition).expect("beats fit i64") * 24_000;
    let bars_u64 = u64::try_from(bars_per_transition).expect("bars fit u64");
    let mut base = ControlDeck::new(48_000, Percussion::Kick, beats_per_transition);
    base.render(0);
    let half_pcm: Vec<[f32; 2]> = base
        .pcm
        .iter()
        .map(|&[left, right]| [left * 0.5, right * 0.5])
        .collect();
    let transitions: Vec<Value> = QUEUE_REAL_SOURCES
        .windows(2)
        .enumerate()
        .map(|(index, pair)| {
            let start = i64::try_from(index).expect("index fits i64") * frames_per_transition;
            let end = start + frames_per_transition;
            let first_beat =
                i64::try_from(index * beats_per_transition).expect("first beat fits i64");
            let beats: Vec<i64> = (0..=i64::try_from(beats_per_transition).expect("beats fit i64"))
                .map(|b| start + b * 24_000)
                .collect();
            let attacks: Vec<Attack> = beats[1..beats_per_transition]
                .iter()
                .step_by(2)
                .map(|&host| Attack {
                    source: attack_offset + u64::try_from(host - start).expect("source offset"),
                    consumed: Some(host),
                    host,
                })
                .collect();
            let deck = Deck {
                profile: Percussion::Kick,
                pcm: &half_pcm,
                attacks: &attacks,
            };
            let [observed, shifted] = measure_with_twin(48_000, start..end, &beats, [deck; 2]);
            let mut row = json!({
                "overlap_frames": {"start": start, "end": end},
                "first_host_beat": first_beat,
                "host_beats": beats,
                "coordinates": [
                    {
                        "fixture": pair[0],
                        "annotation_source": provenance,
                        "annotation_profile": "Kick",
                        "annotation_attacks": queue_track_attacks(index, attack_offset, bars_u64),
                    },
                    {
                        "fixture": pair[1],
                        "annotation_source": provenance,
                        "annotation_profile": "Kick",
                        "annotation_attacks": queue_track_attacks(index + 1, attack_offset, bars_u64),
                    },
                ]
            });
            if include_phase_reports {
                row["observed"] = json!(observed);
                row["shifted_20ms"] = json!(shifted);
                row["shift_discriminated"] = json!(observed.discriminates_20ms(&shifted));
            }
            row
        })
        .collect();
    json!({
        "evidence": {
            "queue321_final_checks": {
                "passed": true,
                "failures": [],
                "percussion_phase": {
                    "engine": "OfflineHostRender Signalsmith rate",
                    "rate": 48_000,
                    "inputs": QUEUE_REAL_SOURCES,
                    "annotated_transitions": 4,
                    "qualified_transitions": 4,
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

fn append_queue_capture(
    capture_root: &Path,
    case: &str,
    samples: &[f32],
    manifest: &Value,
) -> (PathBuf, PathBuf) {
    let set = AudioArtifactSet::new(capture_root, case, 48_000, 2).expect("queue set");
    let frames = u64::try_from(samples.len() / 2).expect("frames fit u64");
    let mut rec = set.recording("output", Some(frames)).expect("queue rec");
    rec.push(samples).expect("queue samples");
    let wav_path =
        audio_artifact_path(&AudioArtifactSet::finish(rec).expect("queue wav")).expect("wav path");
    let pcm_sha = pcm_f32_sha256_hex(samples);
    let mut bound = manifest.clone();
    bound["output"] = json!(wav_path);
    bound["frames"] = json!(frames);
    bound["evidence"]["queue321_final_checks"]["frames"] = json!(frames);
    bound["evidence"]["queue321_final_checks"]["percussion_phase"]["master_pcm_sha256"] =
        json!(pcm_sha);
    bound["evidence"]["queue321_final_checks"]["percussion_phase"]["output_pcm_sha256"] =
        json!(pcm_sha);
    if let Some(transitions) =
        bound["evidence"]["queue321_final_checks"]["percussion_phase"]["transitions"].as_array_mut()
    {
        for transition in transitions {
            if let (Some(start), Some(end)) = (
                transition["overlap_frames"]["start"].as_i64(),
                transition["overlap_frames"]["end"].as_i64(),
            ) && let (Ok(s), Ok(e)) = (usize::try_from(start), usize::try_from(end))
                && e * 2 <= samples.len()
            {
                let half: Vec<f32> = samples[s * 2..e * 2].iter().map(|v| v * 0.5).collect();
                let bytes: Vec<u8> = half.iter().flat_map(|v| v.to_le_bytes()).collect();
                let sha = sha256_hex(&bytes);
                fs::write(capture_root.join(format!("{sha}.f32le")), &bytes)
                    .expect("write queue other stem");
                transition["other_pcm_sha256"] = json!([sha, sha]);
            }
        }
    }
    let manifest_path = audio_artifact_path(&set.write_manifest(&bound).expect("queue manifest"))
        .expect("manifest path");
    set.append_index(&manifest_path, Some(&wav_path), None)
        .expect("queue index");
    (wav_path, manifest_path)
}

fn four_transition_kick_pcm() -> Vec<f32> {
    let mut kick_deck = ControlDeck::new(48_000, Percussion::Kick, 16);
    kick_deck.render(0);
    let one_transition_pcm = mix_decks(&kick_deck.pcm, &kick_deck.pcm);
    let mut full_queue_pcm = Vec::with_capacity(one_transition_pcm.len() * 4);
    for _ in 0..4 {
        full_queue_pcm.extend_from_slice(&one_transition_pcm);
    }
    full_queue_pcm
}

fn complete_queue_notes_map() -> BTreeMap<&'static str, Value> {
    QUEUE_REAL_SOURCES
        .into_iter()
        .enumerate()
        .map(|(idx, name)| {
            (
                name,
                json!({
                    "provenance": "manual-v2",
                    "profile": "Kick",
                    "attacks": queue_track_attacks(idx, 0, 4),
                }),
            )
        })
        .collect()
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

    let complete_notes = temp.write(
        "complete.json",
        &serde_json::to_vec(&complete_queue_notes_map()).expect("serialize complete notes"),
    );

    let capture_root = temp.path().join("queue-capture");
    fs::create_dir_all(&capture_root).expect("create queue capture root");
    let _ = append_queue_capture(
        &capture_root,
        "queue321-stale",
        &[0.1, -0.1, 0.2, -0.2],
        &queue_capture_manifest("manual-v2", 24_000, "passed", true),
    );
    assert_eq!(
        evaluate_licensed_queue_row(Some(&complete_notes), Some(&capture_root)).status,
        "annotations_ready"
    );

    let _ = append_queue_capture(
        &capture_root,
        "queue321-unmeasured",
        &[0.25, -0.25, 0.5, -0.5],
        &queue_capture_manifest("manual-v2", 0, "passed", false),
    );
    let unmeasured = evaluate_licensed_queue_row(Some(&complete_notes), Some(&capture_root));
    assert_eq!(unmeasured.numeric_verdict, "indeterminate");

    let _ = append_queue_capture(
        &capture_root,
        "queue321-short-wav",
        &[0.25, -0.25, 0.5, -0.5],
        &queue_capture_manifest("manual-v2", 0, "passed", true),
    );
    let short_wav = evaluate_licensed_queue_row(Some(&complete_notes), Some(&capture_root));
    assert_eq!(short_wav.numeric_verdict, "indeterminate");

    let full_queue_pcm = four_transition_kick_pcm();
    let (wav_path, manifest_path) = append_queue_capture(
        &capture_root,
        "queue321-real",
        &full_queue_pcm,
        &queue_capture_manifest("manual-v2", 0, "passed", true),
    );
    let recovery =
        AudioArtifactSet::new(&capture_root, "queue321-recovery", 48_000, 2).expect("recovery set");
    let unrelated_manifest = audio_artifact_path(
        &recovery
            .write_manifest(&json!({"case": "unrelated-recovery"}))
            .expect("recovery manifest"),
    )
    .expect("recovery manifest path");
    recovery
        .append_index(&unrelated_manifest, None, None)
        .expect("recovery entry with null output");

    let captured = evaluate_licensed_queue_row(Some(&complete_notes), Some(&capture_root));
    assert_eq!(captured.status, "captured");
    assert_eq!(captured.numeric_verdict, "passed");
    assert_eq!(captured.listening_status, LISTENING_AWAITING_REVIEW);
    assert_eq!(captured.engine, "OfflineHostRender Signalsmith rate");
    assert_eq!(captured.wav_path.as_deref(), Some(wav_path.as_path()));
    let queue_prov = captured.provenance.as_ref().expect("queue provenance");
    assert_eq!(queue_prov["manifest_path"], json!(manifest_path));
    assert!(queue_prov["master_pcm_sha256"].as_str().is_some());

    assert_newer_defective_queue_captures_hide_stale_pass(
        &capture_root,
        &complete_notes,
        &full_queue_pcm,
    );
}

fn assert_newer_defective_queue_captures_hide_stale_pass(
    capture_root: &Path,
    complete_notes: &Path,
    full_queue_pcm: &[f32],
) {
    let null_out_set =
        AudioArtifactSet::new(capture_root, "queue321-null-output", 48_000, 2).expect("null set");
    let null_manifest = audio_artifact_path(
        &null_out_set
            .write_manifest(&queue_capture_manifest("manual-v2", 0, "passed", true))
            .expect("null output manifest"),
    )
    .expect("null manifest path");
    null_out_set
        .append_index(&null_manifest, None, None)
        .expect("null output index");
    let null_row = evaluate_licensed_queue_row(Some(complete_notes), Some(capture_root));
    assert_eq!(null_row.status, "indeterminate");
    assert_eq!(null_row.numeric_verdict, "indeterminate");
    assert_eq!(null_row.listening_status, STATUS_NOT_RUN);
    assert!(null_row.wav_path.is_none());
    assert_eq!(
        null_row.provenance.as_ref().expect("null prov")["manifest_path"],
        json!(null_manifest)
    );
    assert!(
        null_row
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("null output WAV"))
    );

    let mut missing_field = queue_capture_manifest("manual-v2", 0, "passed", true);
    missing_field["evidence"]["queue321_final_checks"]["percussion_phase"]["licensed_corpus"] =
        Value::Null;
    let (_, missing_manifest) = append_queue_capture(
        capture_root,
        "queue321-missing-licensed",
        full_queue_pcm,
        &missing_field,
    );
    let missing_row = evaluate_licensed_queue_row(Some(complete_notes), Some(capture_root));
    assert_eq!(missing_row.status, "indeterminate");
    assert_eq!(missing_row.numeric_verdict, "indeterminate");
    assert_eq!(missing_row.listening_status, STATUS_NOT_RUN);
    assert!(missing_row.wav_path.is_none());
    assert_eq!(
        missing_row.provenance.as_ref().expect("missing prov")["manifest_path"],
        json!(missing_manifest)
    );
    assert!(
        missing_row
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("missing licensed_corpus"))
    );

    let (newer_wav, newer_manifest) = append_queue_capture(
        capture_root,
        "queue321-newer-corrupt",
        full_queue_pcm,
        &queue_capture_manifest("manual-v2", 0, "passed", true),
    );
    let mut substituted = fs::read(&newer_wav).expect("read newer queue wav");
    substituted[44] ^= 0x01;
    fs::write(&newer_wav, &substituted).expect("corrupt newer queue wav");
    let corrupt_newer = evaluate_licensed_queue_row(Some(complete_notes), Some(capture_root));
    assert_eq!(corrupt_newer.status, "indeterminate");
    assert_eq!(corrupt_newer.numeric_verdict, "indeterminate");
    assert_eq!(corrupt_newer.listening_status, STATUS_NOT_RUN);
    assert!(corrupt_newer.wav_path.is_none());
    assert_eq!(
        corrupt_newer.provenance.as_ref().expect("corrupt prov")["manifest_path"],
        json!(newer_manifest)
    );
    assert!(
        corrupt_newer
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("missing or digest-invalid"))
    );

    let (header_wav, header_manifest) = append_queue_capture(
        capture_root,
        "queue321-header-corrupt",
        full_queue_pcm,
        &queue_capture_manifest("manual-v2", 0, "passed", true),
    );
    let orig_header = fs::read(&header_wav).expect("read header wav");
    for offset in [4_usize, 28, 32] {
        let mut bad_header = orig_header.clone();
        bad_header[offset] ^= 0x01;
        fs::write(&header_wav, &bad_header).expect("corrupt wav header field");
        let bad_row = evaluate_licensed_queue_row(Some(complete_notes), Some(capture_root));
        assert_eq!(bad_row.status, "indeterminate");
        assert_eq!(bad_row.numeric_verdict, "indeterminate");
        assert_eq!(bad_row.listening_status, STATUS_NOT_RUN);
        assert!(bad_row.wav_path.is_none());
        assert_eq!(
            bad_row.provenance.as_ref().expect("header prov")["manifest_path"],
            json!(header_manifest)
        );
        assert!(
            bad_row
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("missing or digest-invalid"))
        );
    }

    let mut delayed_pcm = vec![0.0_f32; full_queue_pcm.len()];
    delayed_pcm[960 * 2..].copy_from_slice(&full_queue_pcm[..full_queue_pcm.len() - 960 * 2]);
    let _ = append_queue_capture(
        capture_root,
        "queue321-delayed-960",
        &delayed_pcm,
        &queue_capture_manifest("manual-v2", 0, "passed", true),
    );
    assert_eq!(
        evaluate_licensed_queue_row(Some(complete_notes), Some(capture_root)).numeric_verdict,
        "indeterminate"
    );

    let mut failed_checks = queue_capture_manifest("manual-v2", 0, "passed", true);
    failed_checks["evidence"]["queue321_final_checks"]["passed"] = json!(false);
    failed_checks["evidence"]["queue321_final_checks"]["failures"] = json!(["native check failed"]);
    let _ = append_queue_capture(
        capture_root,
        "queue321-failed",
        full_queue_pcm,
        &failed_checks,
    );
    assert_eq!(
        evaluate_licensed_queue_row(Some(complete_notes), Some(capture_root)).numeric_verdict,
        "failed"
    );
}

#[kithara::test(native)]
fn real_music_phase_queue_validator_rejects_boundary_window_deletion_and_mismatched_beats() {
    let manifest = queue_capture_manifest_with_bars("manual-v2", 0, "passed", true, 8);
    let phase = &manifest["evidence"]["queue321_final_checks"]["percussion_phase"];
    let mut kick = ControlDeck::new(48_000, Percussion::Kick, 32);
    kick.render(0);
    let one_t = mix_decks(&kick.pcm, &kick.pcm);
    let mut wav_samples = Vec::with_capacity(one_t.len() * 4);
    for _ in 0..4 {
        wav_samples.extend_from_slice(&one_t);
    }
    assert_eq!(validated_queue_verdict(phase, &wav_samples, None), "passed");
    assert!(
        phase["transitions"][0]["observed"]["windows"]
            .as_array()
            .expect("eight-bar windows")
            .len()
            >= 2
    );

    let mut drop_first = phase.clone();
    drop_first["transitions"][0]["observed"]["windows"]
        .as_array_mut()
        .expect("obs")
        .remove(0);
    drop_first["transitions"][0]["shifted_20ms"]["windows"]
        .as_array_mut()
        .expect("shift")
        .remove(0);
    assert_eq!(
        validated_queue_verdict(&drop_first, &wav_samples, None),
        "indeterminate"
    );

    let mut drop_last = phase.clone();
    drop_last["transitions"][0]["observed"]["windows"]
        .as_array_mut()
        .expect("obs")
        .pop();
    drop_last["transitions"][0]["shifted_20ms"]["windows"]
        .as_array_mut()
        .expect("shift")
        .pop();
    assert_eq!(
        validated_queue_verdict(&drop_last, &wav_samples, None),
        "indeterminate"
    );

    let mut wrong_beats = phase.clone();
    wrong_beats["transitions"][1]["coordinates"][0]["annotation_attacks"] =
        json!(queue_track_attacks(0, 0, 8));
    assert_eq!(
        validated_queue_verdict(&wrong_beats, &wav_samples, None),
        "indeterminate"
    );

    assert_queue_evidence_tampering_rejected(phase, wav_samples);
}

fn assert_queue_evidence_tampering_rejected(phase: &Value, wav_samples: Vec<f32>) {
    let mut missing_consumed = phase.clone();
    missing_consumed["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"][0]["consumed"] =
        Value::Null;
    assert_eq!(
        validated_queue_verdict(&missing_consumed, &wav_samples, None),
        "indeterminate"
    );

    let mut bad_p95 = phase.clone();
    bad_p95["transitions"][0]["observed"]["windows"][0]["sides"][0]["offsets"][0] = json!(5_000);
    assert_eq!(
        validated_queue_verdict(&bad_p95, &wav_samples, None),
        "indeterminate"
    );

    let mut null_candidates = phase.clone();
    for slot in
        null_candidates["transitions"][0]["observed"]["windows"][0]["sides"][0]["candidates"]
            .as_array_mut()
            .expect("candidates")
    {
        *slot = Value::Null;
    }
    assert_eq!(
        validated_queue_verdict(&null_candidates, &wav_samples, None),
        "indeterminate"
    );

    let mut bad_mutual = phase.clone();
    bad_mutual["transitions"][0]["observed"]["windows"][0]["mutual"][0] = json!(10);
    assert_eq!(
        validated_queue_verdict(&bad_mutual, &wav_samples, None),
        "indeterminate"
    );

    let mut out_of_overlap = phase.clone();
    out_of_overlap["transitions"][1]["observed"]["windows"][0]["sides"][0]["annotations"][0]["consumed"] =
        json!(0);
    assert_eq!(
        validated_queue_verdict(&out_of_overlap, &wav_samples, None),
        "indeterminate"
    );

    let mut displaced_consumed = phase.clone();
    let displaced_val = phase["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"]
        [0]["consumed"]
        .as_i64()
        .expect("consumed coordinate") + 10_000;
    displaced_consumed["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"][0]
        ["consumed"] = json!(displaced_val);
    displaced_consumed["transitions"][0]["shifted_20ms"]["windows"][0]["sides"][0]["annotations"]
        [0]["consumed"] = json!(displaced_val);
    assert_eq!(
        validated_queue_verdict(&displaced_consumed, &wav_samples, None),
        "indeterminate"
    );

    let mut ambiguous_owner = phase.clone();
    let near_val = phase["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"][0]
        ["consumed"]
        .as_i64()
        .expect("consumed coordinate")
        + 1_000;
    ambiguous_owner["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"][1]["consumed"] =
        json!(near_val);
    ambiguous_owner["transitions"][0]["shifted_20ms"]["windows"][0]["sides"][0]["annotations"][1]
        ["consumed"] = json!(near_val);
    assert_eq!(
        validated_queue_verdict(&ambiguous_owner, &wav_samples, None),
        "indeterminate"
    );

    let mut bad_twin_candidates = phase.clone();
    for slot in bad_twin_candidates["transitions"][0]["shifted_20ms"]["windows"][0]["sides"][1]
        ["candidates"]
        .as_array_mut()
        .expect("twin candidates")
    {
        *slot = Value::Null;
    }
    assert_eq!(
        validated_queue_verdict(&bad_twin_candidates, &wav_samples, None),
        "indeterminate"
    );

    assert_queue_profile_omission_and_silence_rejected(phase, wav_samples);
}

fn assert_queue_profile_omission_and_silence_rejected(phase: &Value, wav_samples: Vec<f32>) {
    let mut omitted_attack = phase.clone();
    for key in ["observed", "shifted_20ms"] {
        let win = &mut omitted_attack["transitions"][0][key]["windows"][0];
        for side in 0..2 {
            win["sides"][side]["annotations"]
                .as_array_mut()
                .expect("notes")
                .pop();
            win["sides"][side]["offsets"]
                .as_array_mut()
                .expect("offsets")
                .pop();
            win["sides"][side]["candidates"]
                .as_array_mut()
                .expect("cands")
                .pop();
        }
        win["mutual"].as_array_mut().expect("mutual").pop();
    }
    assert_eq!(
        validated_queue_verdict(&omitted_attack, &wav_samples, None),
        "indeterminate"
    );

    let mut swapped_profile = phase.clone();
    swapped_profile["transitions"][0]["observed"]["windows"][0]["sides"][0]["profile"] =
        json!("Backbeat");
    swapped_profile["transitions"][0]["shifted_20ms"]["windows"][0]["sides"][0]["profile"] =
        json!("Backbeat");
    assert_eq!(
        validated_queue_verdict(&swapped_profile, &wav_samples, None),
        "indeterminate"
    );

    let mut dup_beat = phase.clone();
    dup_beat["transitions"][0]["host_beats"][2] =
        dup_beat["transitions"][0]["host_beats"][1].clone();
    assert_eq!(
        validated_queue_verdict(&dup_beat, &wav_samples, None),
        "indeterminate"
    );

    let mut contradictory = phase.clone();
    let shared_idx =
        contradictory["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"]
            .as_array()
            .expect("win0 annotations")
            .len()
            - 1;
    let shifted_consumed =
        contradictory["transitions"][0]["observed"]["windows"][0]["sides"][0]["annotations"]
            [shared_idx]["consumed"]
            .as_i64()
            .expect("shared consumed")
            + 1;
    for key in ["observed", "shifted_20ms"] {
        contradictory["transitions"][0][key]["windows"][0]["sides"][0]["annotations"][shared_idx]
            ["consumed"] = json!(shifted_consumed);
    }
    assert_eq!(
        validated_queue_verdict(&contradictory, &wav_samples, None),
        "indeterminate"
    );

    let four_bar = queue_capture_manifest("manual-v2", 0, "passed", true);
    let four_bar_pcm = four_transition_kick_pcm();
    let mut short_context =
        four_bar["evidence"]["queue321_final_checks"]["percussion_phase"].clone();
    assert_eq!(
        validated_queue_verdict(&short_context, &four_bar_pcm, None),
        "passed"
    );
    let end_beat = short_context["transitions"][0]["host_beats"][16]
        .as_i64()
        .expect("beat 16")
        + 1;
    short_context["transitions"][0]["host_beats"][16] = json!(end_beat);
    assert_eq!(
        validated_queue_verdict(&short_context, &four_bar_pcm, None),
        "indeterminate"
    );

    let mut right_silent = wav_samples.clone();
    for pair in right_silent.chunks_exact_mut(2) {
        pair[1] = 0.0;
    }
    assert_eq!(
        validated_queue_verdict(phase, &right_silent, None),
        "indeterminate"
    );

    let mut partial_silence = wav_samples;
    for sample in &mut partial_silence[384_000 * 2..768_000 * 2] {
        *sample = 0.0;
    }
    assert_eq!(
        validated_queue_verdict(phase, &partial_silence, None),
        "indeterminate"
    );
}

fn scored_pop_fixture(
    corpus_sha256: &str,
    hash: &str,
    mapping_sha256: &str,
    incoming_sha256: &str,
    track_hashes: [&str; 3],
    oracle_window: &Value,
) -> Value {
    let attacks: Vec<(u64, i64)> = (1_u64..16)
        .step_by(2)
        .map(|beat| {
            let source = beat * 24_000;
            let host = i64::try_from(beat + 1).expect("beat fits i64") * 24_000;
            (source, host)
        })
        .collect();
    let side_note = json!({
        "provenance": "manual-pop-v1",
        "profile": "Backbeat",
        "attacks": attacks,
    });
    let mut first = json!({
        "from": "101",
        "to": "102",
        "mode": "next",
        "audio_sha256": [track_hashes[0], track_hashes[1]],
        "grid_sha256": [sha256_hex(b"grid-101"), sha256_hex(b"grid-102")],
        "host": {
            "status": "captured",
            "sample_rate": 48_000,
            "channels": 2,
            "target_bpm": 120.0,
            "decoder_backend": "symphonia",
            "limiter_reduction_db": 0.0,
            "start_frames": [0, 24_000],
            "outgoing_end_frame": 408_000,
            "frames": 408_000,
            "pcm_sha256": hash,
            "phase": {
                "status": "isolated",
                "muted_since": 0,
                "mapping_sha256": mapping_sha256,
                "incoming_sha256": incoming_sha256
            }
        },
        "pcm": {
            "status": "passed",
            "annotations": [side_note.clone(), side_note],
            "windows": [{
                "status": "passed",
                "common_beat_count": 8,
                "left_abs_p95_ms": 0.0,
                "right_abs_p95_ms": 0.0,
                "mutual_abs_p95_ms": 0.0,
                "oracle": oracle_window
            }],
            "aggregate": {
                "status": "passed",
                "window_count": 1,
                "scored_window_count": 1,
                "incomplete_reasons": [],
                "left_abs_p95_ms": 0.0,
                "right_abs_p95_ms": 0.0,
                "mutual_abs_p95_ms": 0.0
            }
        }
    });
    first["capture_sha256"] = json!(pop_capture_sha256(&first).expect("first capture binding"));
    let mut second = json!({
        "from": "102",
        "to": "103",
        "mode": "natural",
        "audio_sha256": [track_hashes[1], track_hashes[2]],
        "grid_sha256": [sha256_hex(b"grid-102"), Value::Null],
        "host": {
            "status": "not run",
            "reason": "missing final grid"
        },
        "pcm": { "status": "indeterminate" }
    });
    second["capture_sha256"] = json!(pop_capture_sha256(&second).expect("second capture binding"));
    json!({
        "corpus_sha256": corpus_sha256,
        "split": "dev",
        "pairs": [first, second]
    })
}

#[kithara::test(native)]
fn real_music_phase_sha256_matches_fips_180_4_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

fn setup_synthetic_pop_corpus(temp: &TestTempDir) -> (PathBuf, String, [String; 3]) {
    let pop_dir = temp.path().join("pop-corpus");
    fs::create_dir_all(&pop_dir).expect("create synthetic pop dir");
    let track_hashes = [
        sha256_hex(b"audio-101"),
        sha256_hex(b"audio-102"),
        sha256_hex(b"audio-103"),
    ];
    let corpus_bytes = serde_json::to_vec(&json!({
        "tracks": [
            {"id": "101", "split": "dev", "sha256": track_hashes[0]},
            {"id": "102", "split": "dev", "sha256": track_hashes[1]},
            {"id": "103", "split": "dev", "sha256": track_hashes[2]}
        ]
    }))
    .expect("serialize synthetic corpus");
    let corpus_sha = sha256_hex(&corpus_bytes);
    fs::write(pop_dir.join("corpus.json"), &corpus_bytes).expect("write synthetic corpus");
    fs::write(pop_dir.join("101.mp3"), b"audio-101").expect("write track 101");
    (pop_dir, corpus_sha, track_hashes)
}

fn assert_tampered_pop_inputs_fail(
    output_root: &Path,
    pop_dir: &Path,
    pcm_path: &Path,
    pcm_bytes: &[u8],
    report_path: &Path,
) {
    let original_report = fs::read(report_path).expect("read original scored report");

    let mut unmeasured: Value =
        serde_json::from_slice(&original_report).expect("parse original report");
    unmeasured["pairs"][0]["pcm"] = json!({ "status": "passed" });
    fs::write(
        report_path,
        serde_json::to_vec(&unmeasured).expect("serialize unmeasured report"),
    )
    .expect("write unmeasured report");
    let unmeasured_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(unmeasured_rows[0].numeric_verdict, "indeterminate");

    let mut unbound: Value =
        serde_json::from_slice(&original_report).expect("parse original report");
    unbound["pairs"][0]["grid_sha256"][0] = json!(sha256_hex(b"substituted-grid"));
    fs::write(
        report_path,
        serde_json::to_vec(&unbound).expect("serialize unbound report"),
    )
    .expect("write unbound report");
    let unbound_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(unbound_rows[0].status, "failed");
    assert_eq!(unbound_rows[0].numeric_verdict, "failed");
    assert!(unbound_rows[0].wav_path.is_none());

    fs::write(report_path, &original_report).expect("restore original scored report");

    let mut tampered = pcm_bytes.to_vec();
    tampered[0] ^= 0x01;
    fs::write(pcm_path, &tampered).expect("write same-size tampered PCM");
    let tampered_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(tampered_rows[0].status, "failed");
    assert_eq!(tampered_rows[0].numeric_verdict, "failed");
    assert!(tampered_rows[0].wav_path.is_none());

    fs::write(pcm_path, pcm_bytes).expect("restore valid PCM");
    let silent_bytes = vec![0_u8; pcm_bytes.len()];
    assert_digest_consistent_pop_pcm_rejected(
        output_root,
        pop_dir,
        report_path,
        &original_report,
        &silent_bytes,
    );

    let mut stereo_dc_bytes = Vec::with_capacity(pcm_bytes.len());
    for _ in 0..(pcm_bytes.len() / 8) {
        stereo_dc_bytes.extend_from_slice(&0.1_f32.to_le_bytes());
        stereo_dc_bytes.extend_from_slice(&(-0.1_f32).to_le_bytes());
    }
    assert_digest_consistent_pop_pcm_rejected(
        output_root,
        pop_dir,
        report_path,
        &original_report,
        &stereo_dc_bytes,
    );

    let mut right_silent = pcm_bytes.to_vec();
    for frame in right_silent.chunks_exact_mut(8) {
        frame[4..8].fill(0);
    }
    assert_digest_consistent_pop_pcm_rejected(
        output_root,
        pop_dir,
        report_path,
        &original_report,
        &right_silent,
    );

    assert_pop_host_and_phase_tampering_fail(output_root, pop_dir, report_path, &original_report);
}

fn assert_pop_host_and_phase_tampering_fail(
    output_root: &Path,
    pop_dir: &Path,
    report_path: &Path,
    original_report: &[u8],
) {
    let mut empty_trace: Value =
        serde_json::from_slice(original_report).expect("parse original report");
    let empty_mapping_bytes = b"[[],[]]";
    let empty_mapping_sha = sha256_hex(empty_mapping_bytes);
    fs::write(
        pop_dir.join(format!("{empty_mapping_sha}.mapping.json")),
        empty_mapping_bytes,
    )
    .expect("write empty mapping.json");
    empty_trace["pairs"][0]["host"]["phase"]["mapping_sha256"] = json!(empty_mapping_sha);
    let empty_capture =
        pop_capture_sha256(&empty_trace["pairs"][0]).expect("recompute empty trace capture digest");
    empty_trace["pairs"][0]["capture_sha256"] = json!(empty_capture);
    fs::write(
        report_path,
        serde_json::to_vec(&empty_trace).expect("serialize empty trace report"),
    )
    .expect("write empty trace report");
    let empty_trace_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(empty_trace_rows[0].status, "failed");
    assert_eq!(empty_trace_rows[0].numeric_verdict, "failed");
    assert!(empty_trace_rows[0].wav_path.is_none());

    let mut no_phase: Value =
        serde_json::from_slice(original_report).expect("parse original report");
    no_phase["pairs"][0]["host"]["phase"] = Value::Null;
    let no_phase_capture =
        pop_capture_sha256(&no_phase["pairs"][0]).expect("recompute no-phase capture digest");
    no_phase["pairs"][0]["capture_sha256"] = json!(no_phase_capture);
    fs::write(
        report_path,
        serde_json::to_vec(&no_phase).expect("serialize no-phase report"),
    )
    .expect("write no-phase report");
    let no_phase_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(no_phase_rows[0].status, "failed");
    assert_eq!(no_phase_rows[0].numeric_verdict, "failed");
    assert!(no_phase_rows[0].wav_path.is_none());

    let mut unknown_decoder: Value =
        serde_json::from_slice(original_report).expect("parse original report");
    unknown_decoder["pairs"][0]["host"]["decoder_backend"] = json!("unknown");
    let unknown_capture =
        pop_capture_sha256(&unknown_decoder["pairs"][0]).expect("recompute decoder digest");
    unknown_decoder["pairs"][0]["capture_sha256"] = json!(unknown_capture);
    fs::write(
        report_path,
        serde_json::to_vec(&unknown_decoder).expect("serialize unknown decoder report"),
    )
    .expect("write unknown decoder report");
    let unknown_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(unknown_rows[0].status, "failed");
    assert_eq!(unknown_rows[0].numeric_verdict, "failed");
    assert!(unknown_rows[0].wav_path.is_none());

    let mut failed_host: Value =
        serde_json::from_slice(original_report).expect("parse original report");
    failed_host["pairs"][0]["host"]["status"] = json!("failed");
    let failed_capture =
        pop_capture_sha256(&failed_host["pairs"][0]).expect("recompute failed host capture digest");
    failed_host["pairs"][0]["capture_sha256"] = json!(failed_capture);
    fs::write(
        report_path,
        serde_json::to_vec(&failed_host).expect("serialize failed host report"),
    )
    .expect("write failed host report");
    let failed_host_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(failed_host_rows[0].status, "failed");
    assert_eq!(failed_host_rows[0].numeric_verdict, "failed");
    assert!(failed_host_rows[0].wav_path.is_none());

    fs::write(report_path, original_report).expect("restore original report");
    fs::write(pop_dir.join("101.mp3"), b"replaced-audio-101").expect("replace track audio");
    let replaced_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(replaced_rows[0].status, "failed");
    assert_eq!(replaced_rows[0].numeric_verdict, "failed");
    assert!(replaced_rows[0].wav_path.is_none());
}

fn partial_silence_pop_pair(
    track_hashes: &[String; 3],
    pcm_hash: &str,
    windows: &[Value],
) -> Value {
    let mut pair = json!({
        "from": "101",
        "to": "102",
        "mode": "next",
        "audio_sha256": [track_hashes[0], track_hashes[1]],
        "grid_sha256": [sha256_hex(b"g1"), sha256_hex(b"g2")],
        "host": {
            "status": "captured",
            "decoder_backend": "symphonia",
            "sample_rate": 48_000,
            "channels": 2,
            "target_bpm": 120.0,
            "frames": 792_000,
            "start_frames": [0, 24_000],
            "outgoing_end_frame": 792_000,
            "pcm_sha256": pcm_hash
        },
        "pcm": {
            "status": "passed",
            "windows": windows,
            "aggregate": {
                "complete_window_count": windows.len(),
                "evaluated_window_count": windows.len(),
                "passed_window_count": windows.len(),
                "failed_window_count": 0,
                "indeterminate_window_count": 0,
                "left_abs_p95_ms": 0.0,
                "right_abs_p95_ms": 0.0,
                "mutual_abs_p95_ms": 0.0
            }
        }
    });
    pair["capture_sha256"] = json!(pop_capture_sha256(&pair).expect("capture sha"));
    pair
}

#[kithara::test(native)]
fn real_music_phase_pop_rejects_digest_consistent_partial_window_silence() {
    let temp = TestTempDir::new();
    let output_root = temp.path().join("pop-partial-out");
    fs::create_dir_all(&output_root).expect("create pop partial output root");
    let (pop_dir, corpus_sha, track_hashes) = setup_synthetic_pop_corpus(&temp);
    fs::write(pop_dir.join("102.mp3"), b"audio-102").expect("write track 102");
    fs::write(pop_dir.join("103.mp3"), b"audio-103").expect("write track 103");

    let backbeats = pop_backbeats();
    let mut eight_bars = Vec::with_capacity(backbeats.len() * 2);
    eight_bars.extend_from_slice(&backbeats);
    eight_bars.extend_from_slice(&backbeats);
    let beats: Vec<i64> = (1..=33).map(|beat| i64::from(beat) * 24_000).collect();
    let attacks: Vec<Attack> = beats[1..32]
        .iter()
        .step_by(2)
        .map(|&host| Attack {
            source: u64::try_from(host - 24_000).expect("source frame"),
            consumed: Some(host),
            host,
        })
        .collect();
    let deck = Deck {
        profile: Percussion::Backbeat,
        pcm: &eight_bars,
        attacks: &attacks,
    };
    let measured = measure_phase(48_000, 24_000..792_000, &beats, &[deck; 2]);
    assert!(measured.complete && measured.windows.len() >= 2);

    let mut samples = vec![0.0_f32; 24_000 * 2];
    for frame in &backbeats {
        samples.extend_from_slice(frame);
    }
    samples.resize(792_000 * 2, 0.0_f32);
    let pcm_bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let pcm_hash = sha256_hex(&pcm_bytes);
    fs::write(pop_dir.join(format!("{pcm_hash}.f32le")), &pcm_bytes).expect("write partial PCM");

    let windows: Vec<Value> = measured
        .windows
        .iter()
        .map(|w| {
            json!({
                "status": "passed",
                "common_beat_count": w.mutual.len(),
                "left_abs_p95_ms": 0.0,
                "right_abs_p95_ms": 0.0,
                "mutual_abs_p95_ms": 0.0,
                "oracle": w,
            })
        })
        .collect();
    let report = json!({
        "corpus_sha256": corpus_sha,
        "split": "dev",
        "pairs": [partial_silence_pop_pair(&track_hashes, &pcm_hash, &windows)]
    });
    fs::write(
        pop_dir.join("partial-dev.scored.json"),
        serde_json::to_vec(&report).expect("serialize partial report"),
    )
    .expect("write partial report");

    let rows = evaluate_licensed_pop_rows(&output_root, Some(&pop_dir));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "failed");
    assert_eq!(rows[0].numeric_verdict, "failed");
    assert!(rows[0].wav_path.is_none());
}

fn assert_digest_consistent_pop_pcm_rejected(
    output_root: &Path,
    pop_dir: &Path,
    report_path: &Path,
    original_report: &[u8],
    replacement_pcm: &[u8],
) {
    let replacement_hash = sha256_hex(replacement_pcm);
    fs::write(
        pop_dir.join(format!("{replacement_hash}.f32le")),
        replacement_pcm,
    )
    .expect("write digest-consistent replacement PCM");
    let mut report: Value = serde_json::from_slice(original_report).expect("parse original report");
    report["pairs"][0]["host"]["pcm_sha256"] = json!(replacement_hash);
    let capture =
        pop_capture_sha256(&report["pairs"][0]).expect("recompute replacement capture digest");
    report["pairs"][0]["capture_sha256"] = json!(capture);
    fs::write(
        report_path,
        serde_json::to_vec(&report).expect("serialize replacement report"),
    )
    .expect("write replacement report");
    let rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(rows[0].status, "failed");
    assert_eq!(rows[0].numeric_verdict, "failed");
    assert!(rows[0].wav_path.is_none());
}

fn measured_pop_backbeat_pcm() -> (Vec<f32>, Value) {
    let backbeats = pop_backbeats();
    let half_backbeats: Vec<[f32; 2]> = backbeats
        .iter()
        .map(|&[left, right]| [left * 0.5, right * 0.5])
        .collect();
    let beats: Vec<i64> = (1..=17).map(|beat| i64::from(beat) * 24_000).collect();
    let attacks: Vec<Attack> = beats[1..16]
        .iter()
        .step_by(2)
        .map(|&host| Attack {
            source: u64::try_from(host - 24_000).expect("source frame is nonnegative"),
            consumed: Some(host),
            host,
        })
        .collect();
    let deck = Deck {
        profile: Percussion::Backbeat,
        pcm: &half_backbeats,
        attacks: &attacks,
    };
    let measured = measure_phase(48_000, 24_000..408_000, &beats, &[deck; 2]);
    assert!(measured.complete);
    let mut expected_samples = vec![0.0_f32; 24_000 * 2];
    expected_samples.reserve(384_000 * 2);
    for frame in &backbeats {
        expected_samples.extend_from_slice(frame);
    }
    (expected_samples, json!(measured.windows[0]))
}

fn write_pop_phase_evidence_files(
    pop_dir: &Path,
    expected_samples: &[f32],
) -> (PathBuf, Vec<u8>, String, String, String) {
    let pcm_bytes: Vec<u8> = expected_samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let hash = sha256_hex(&pcm_bytes);
    let pcm_path = pop_dir.join(format!("{hash}.f32le"));
    fs::write(&pcm_path, &pcm_bytes).expect("write pop f32le");

    let rate = NonZeroU32::new(48_000).expect("48 kHz sample rate");
    let span = SourceSpan::new(0, 384_000, rate, 384_000).expect("identity span");
    let slice = PopSlice {
        origin: Duration::ZERO,
        words: span.into(),
        end: 408_000,
        start: 24_000,
        segment: 1,
    };
    let trace = PopTrace(VecDeque::from([slice]));
    let mapping_bytes = serde_json::to_vec(&[&trace, &trace]).expect("serialize valid traces");
    let mapping_sha = sha256_hex(&mapping_bytes);
    fs::write(
        pop_dir.join(format!("{mapping_sha}.mapping.json")),
        &mapping_bytes,
    )
    .expect("write pop mapping.json");
    let incoming_bytes: Vec<u8> = expected_samples[24_000 * 2..]
        .iter()
        .flat_map(|sample| (sample * 0.5).to_le_bytes())
        .collect();
    let incoming_sha = sha256_hex(&incoming_bytes);
    fs::write(
        pop_dir.join(format!("{incoming_sha}.incoming.f32le")),
        &incoming_bytes,
    )
    .expect("write pop incoming.f32le");
    (pcm_path, pcm_bytes, hash, mapping_sha, incoming_sha)
}

#[kithara::test(native)]
fn real_music_phase_licensed_pop_rows_render_all_scored_pairs_with_integrity_checks() {
    let temp = TestTempDir::new();
    let output_root = temp.path().join("pop-output");
    fs::create_dir_all(&output_root).expect("create pop output root");

    let absent = evaluate_licensed_pop_rows(&output_root, None);
    assert_eq!(absent.len(), 1);
    assert_eq!(absent[0].status, STATUS_NOT_RUN);

    let (pop_dir, corpus_sha, track_hashes) = setup_synthetic_pop_corpus(&temp);
    assert_eq!(
        evaluate_licensed_pop_rows(&output_root, Some(&pop_dir))[0].status,
        "incomplete"
    );

    fs::write(pop_dir.join("102.mp3"), b"audio-102").expect("write track 102");
    fs::write(pop_dir.join("103.mp3"), b"audio-103").expect("write track 103");
    assert_eq!(
        evaluate_licensed_pop_rows(&output_root, Some(&pop_dir))[0].status,
        "corpus_present_awaiting_capture"
    );

    let (expected_samples, oracle_window) = measured_pop_backbeat_pcm();
    let (pcm_path, pcm_bytes, hash, mapping_sha, incoming_sha) =
        write_pop_phase_evidence_files(&pop_dir, &expected_samples);

    let track_refs = [
        track_hashes[0].as_str(),
        track_hashes[1].as_str(),
        track_hashes[2].as_str(),
    ];
    let stale_report = pop_dir.join("stale-dev.scored.json");
    fs::write(
        &stale_report,
        serde_json::to_vec(&scored_pop_fixture(
            "0000000000000000000000000000000000000000000000000000000000000000",
            &hash,
            &mapping_sha,
            &incoming_sha,
            track_refs,
            &oracle_window,
        ))
        .expect("serialize stale report"),
    )
    .expect("write stale report");
    assert_eq!(
        evaluate_licensed_pop_rows(&output_root, Some(&pop_dir))[0].status,
        "corpus_present_awaiting_capture"
    );
    fs::remove_file(&stale_report).expect("remove stale report");

    let report_path = pop_dir.join("run1-dev.scored.json");
    fs::write(
        &report_path,
        serde_json::to_vec(&scored_pop_fixture(
            &corpus_sha,
            &hash,
            &mapping_sha,
            &incoming_sha,
            track_refs,
            &oracle_window,
        ))
        .expect("serialize scored report"),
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
    let pop_prov = first.provenance.as_ref().expect("pop provenance");
    assert_eq!(pop_prov["pcm_sha256"], json!(hash));
    assert!(pop_prov["capture_sha256"].as_str().is_some());
    let wav_path = first.wav_path.as_ref().expect("rendered licensed Pop WAV");
    assert!(wav_path.is_file());
    let decoded = decode_f32_wav(
        &fs::read(wav_path).expect("read rendered Pop WAV"),
        48_000,
        2,
    );
    assert_eq!(decoded.len(), expected_samples.len());
    for (actual, expected) in decoded.iter().zip(&expected_samples) {
        assert_eq!(actual.to_bits(), expected.to_bits());
    }

    let second = &rows[1];
    assert_eq!(second.status, STATUS_NOT_RUN);
    assert_eq!(second.numeric_verdict, STATUS_NOT_RUN);
    assert_eq!(second.listening_status, STATUS_NOT_RUN);
    assert_eq!(second.inputs, ["102", "103"]);
    assert!(second.wav_path.is_none());

    assert_tampered_pop_inputs_fail(&output_root, &pop_dir, &pcm_path, &pcm_bytes, &report_path);
}

#[kithara::test(native)]
fn real_music_phase_pop_accepts_partial_beat_trailing_overlap() {
    let temp = TestTempDir::new();
    let output_root = temp.path().join("pop-partial-beat-out");
    fs::create_dir_all(&output_root).expect("create partial-beat output root");
    let (pop_dir, corpus_sha, track_hashes) = setup_synthetic_pop_corpus(&temp);
    fs::write(pop_dir.join("102.mp3"), b"audio-102").expect("write track 102");
    fs::write(pop_dir.join("103.mp3"), b"audio-103").expect("write track 103");

    let backbeats = pop_backbeats();
    let mut overlap_master = Vec::with_capacity(396_000);
    overlap_master.extend_from_slice(&backbeats);
    overlap_master.extend_from_slice(&backbeats[..12_000]);
    let overlap_half: Vec<[f32; 2]> = overlap_master
        .iter()
        .map(|&[left, right]| [left * 0.5, right * 0.5])
        .collect();
    let overlap = 24_000..420_000_i64;
    let beats = pop_overlap_beats(&overlap);
    let attacks: Vec<Attack> = (1_u64..16)
        .step_by(2)
        .map(|beat| {
            let source = beat * 24_000;
            let host = i64::try_from(beat + 1).expect("beat fits i64") * 24_000;
            Attack {
                source,
                consumed: Some(host),
                host,
            }
        })
        .collect();
    let deck = Deck {
        profile: Percussion::Backbeat,
        pcm: &overlap_half,
        attacks: &attacks,
    };
    let measured = measure_phase(48_000, overlap, &beats, &[deck; 2]);
    assert!(measured.complete && measured.windows.len() == 2);

    let (pcm_hash, mapping_sha, incoming_sha) =
        write_partial_beat_pop_files(&pop_dir, &overlap_master, &overlap_half);

    let report = partial_beat_pop_report(
        &corpus_sha,
        &track_hashes,
        &pcm_hash,
        &mapping_sha,
        &incoming_sha,
        &measured,
    );
    fs::write(
        pop_dir.join("partial-beat-dev.scored.json"),
        serde_json::to_vec(&report).expect("serialize report"),
    )
    .expect("write partial-beat report");

    let rows = evaluate_licensed_pop_rows(&output_root, Some(&pop_dir));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "rendered");
    assert_eq!(rows[0].numeric_verdict, "passed");
    assert!(rows[0].wav_path.as_ref().is_some_and(|p| p.is_file()));

    assert_sparse_pop_preserves_indeterminate(
        &output_root,
        &pop_dir,
        &report,
        &overlap_half,
        &beats,
        &attacks[..2],
    );
}

fn write_partial_beat_pop_files(
    pop_dir: &Path,
    overlap_master: &[[f32; 2]],
    overlap_half: &[[f32; 2]],
) -> (String, String, String) {
    let mut samples = vec![0.0_f32; 24_000 * 2];
    for frame in overlap_master {
        samples.extend_from_slice(frame);
    }
    let pcm_bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let pcm_hash = sha256_hex(&pcm_bytes);
    fs::write(pop_dir.join(format!("{pcm_hash}.f32le")), &pcm_bytes).expect("write master");
    let incoming_bytes: Vec<u8> = overlap_half
        .iter()
        .flat_map(|&[l, r]| [l.to_le_bytes(), r.to_le_bytes()].concat())
        .collect();
    let incoming_sha = sha256_hex(&incoming_bytes);
    fs::write(
        pop_dir.join(format!("{incoming_sha}.incoming.f32le")),
        &incoming_bytes,
    )
    .expect("write incoming");

    let rate = NonZeroU32::new(48_000).expect("48 kHz");
    let span = SourceSpan::new(0, 396_000, rate, 396_000).expect("identity span");
    let trace = PopTrace(VecDeque::from([PopSlice {
        origin: Duration::ZERO,
        words: span.into(),
        end: 420_000,
        start: 24_000,
        segment: 1,
    }]));
    let mapping_bytes = serde_json::to_vec(&[&trace, &trace]).expect("mapping json");
    let mapping_sha = sha256_hex(&mapping_bytes);
    fs::write(
        pop_dir.join(format!("{mapping_sha}.mapping.json")),
        &mapping_bytes,
    )
    .expect("write mapping");
    (pcm_hash, mapping_sha, incoming_sha)
}

fn assert_sparse_pop_preserves_indeterminate(
    output_root: &Path,
    pop_dir: &Path,
    base_report: &Value,
    overlap_half: &[[f32; 2]],
    beats: &[i64],
    sparse_attacks: &[Attack],
) {
    let sparse_deck = Deck {
        profile: Percussion::Backbeat,
        pcm: overlap_half,
        attacks: sparse_attacks,
    };
    let sparse_measured = measure_phase(48_000, 24_000..420_000, beats, &[sparse_deck; 2]);
    assert!(!sparse_measured.complete);
    let mut sparse_report = base_report.clone();
    let sparse_declared: Vec<(u64, i64)> =
        sparse_attacks.iter().map(|a| (a.source, a.host)).collect();
    let sparse_note = json!({
        "provenance": "manual-pop-v1",
        "profile": "Backbeat",
        "attacks": sparse_declared,
    });
    let sparse_windows: Vec<Value> = sparse_measured
        .windows
        .iter()
        .map(|w| {
            json!({
                "status": "indeterminate",
                "common_beat_count": w.mutual.len(),
                "left_abs_p95_ms": Value::Null,
                "right_abs_p95_ms": Value::Null,
                "mutual_abs_p95_ms": Value::Null,
                "oracle": w,
            })
        })
        .collect();
    sparse_report["pairs"][0]["pcm"]["status"] = json!("indeterminate");
    sparse_report["pairs"][0]["pcm"]["annotations"] = json!([sparse_note.clone(), sparse_note]);
    sparse_report["pairs"][0]["pcm"]["windows"] = json!(sparse_windows);
    fs::write(
        pop_dir.join("partial-beat-dev.scored.json"),
        serde_json::to_vec(&sparse_report).expect("serialize sparse report"),
    )
    .expect("write sparse report");
    let sparse_rows = evaluate_licensed_pop_rows(output_root, Some(pop_dir));
    assert_eq!(sparse_rows[0].status, "rendered");
    assert_eq!(sparse_rows[0].numeric_verdict, "indeterminate");
}

fn partial_beat_pop_report(
    corpus_sha: &str,
    track_hashes: &[String; 3],
    pcm_hash: &str,
    mapping_sha: &str,
    incoming_sha: &str,
    measured: &PhaseReport,
) -> Value {
    let declared_attacks: Vec<(u64, i64)> = (1_u64..16)
        .step_by(2)
        .map(|b| (b * 24_000, i64::try_from(b + 1).expect("beat") * 24_000))
        .collect();
    let note = json!({
        "provenance": "manual-pop-v1",
        "profile": "Backbeat",
        "attacks": declared_attacks,
    });
    let windows: Vec<Value> = measured
        .windows
        .iter()
        .map(|w| {
            json!({
                "status": "passed",
                "common_beat_count": w.mutual.len(),
                "left_abs_p95_ms": 0.0,
                "right_abs_p95_ms": 0.0,
                "mutual_abs_p95_ms": 0.0,
                "oracle": w,
            })
        })
        .collect();
    let mut pair = json!({
        "from": "101",
        "to": "102",
        "mode": "next",
        "audio_sha256": [track_hashes[0], track_hashes[1]],
        "grid_sha256": [sha256_hex(b"g1"), sha256_hex(b"g2")],
        "host": {
            "status": "captured",
            "decoder_backend": "symphonia",
            "sample_rate": 48_000,
            "channels": 2,
            "target_bpm": 120.0,
            "limiter_reduction_db": 0.0,
            "frames": 420_000,
            "start_frames": [0, 24_000],
            "outgoing_end_frame": 420_000,
            "pcm_sha256": pcm_hash,
            "phase": {
                "status": "isolated",
                "muted_since": 0,
                "mapping_sha256": mapping_sha,
                "incoming_sha256": incoming_sha
            }
        },
        "pcm": {
            "status": "passed",
            "annotations": [note.clone(), note],
            "windows": windows,
            "aggregate": {
                "status": "passed",
                "window_count": measured.windows.len(),
                "scored_window_count": measured.windows.len(),
                "incomplete_reasons": [],
                "left_abs_p95_ms": 0.0,
                "right_abs_p95_ms": 0.0,
                "mutual_abs_p95_ms": 0.0
            }
        }
    });
    pair["capture_sha256"] = json!(pop_capture_sha256(&pair).expect("capture sha"));
    json!({
        "corpus_sha256": corpus_sha,
        "split": "dev",
        "pairs": [pair]
    })
}
