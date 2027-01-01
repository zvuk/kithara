use std::{collections::BTreeMap, env, num::NonZeroU32, path::PathBuf};

use kithara::{
    host::{Host, HostedSampler, SamplerSnapshot},
    sampler::{
        Adsr, BusId, Command, Outcome, Seq, SessionEpoch, SessionFrame, SlotId, Start, VoiceId,
    },
};
use kithara_integration_tests::audio_artifact::{AudioArtifactTap, artifact_label};
use kithara_test_utils::bufpool::{TestPools, pools};

use super::{
    sampler_host::{
        Capture, Note, frame_of, held_release, hz, make_sampler, master_sum, mix_buses,
        offline_host, release_frames, render_span, retire, stereo_clip,
    },
    sampler_host_bank::{LoadedSample, implementation_revision, load_sample, sha256},
};

type Evidence = BTreeMap<&'static str, String>;

const BUILD_REVISION: Option<&'static str> = option_env!("KITHARA_IMPLEMENTATION_REVISION");
const UNEVEN: [u64; 6] = [19, 37, 8, 53, 29, 46];
const HITS: [(i64, i64, f32); 3] = [
    (0, 12_000, 0.5),
    (2_400, 7_200, 0.25),
    (4_800, 9_600, 0.125),
];
const TAIL: i64 = 14_464;

struct RenderCursor {
    capture: Capture,
    rendered: u64,
    part: usize,
}

struct Recorded {
    summary: Evidence,
    commands: Vec<Evidence>,
    pcm: Vec<f32>,
}

fn synthetic_sample(rate: NonZeroU32) -> LoadedSample {
    let pools = pools();
    let pcm = stereo_clip(&pools, rate, 24_000);
    let bytes: Vec<u8> = pcm
        .left
        .iter()
        .chain(&pcm.right)
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    LoadedSample {
        pcm,
        sha256: sha256(&bytes).expect("synthetic digest"),
        source_channels: 2,
        source_rate: rate.get(),
    }
}

fn advance_until(
    control: &mut HostedSampler,
    host: &mut Host<TestPools>,
    rate: NonZeroU32,
    cursor: &mut RenderCursor,
    parts: &[u64],
    at: SessionFrame,
) -> SamplerSnapshot {
    loop {
        let plan = control.snapshot().expect("clock");
        if plan.interval().contains(&at) {
            return plan;
        }
        assert!(plan.interval().start <= at, "missed deadline {at:?}");
        let step = parts[cursor.part % parts.len()];
        cursor.part += 1;
        render_span(
            host,
            rate,
            cursor.rendered..cursor.rendered + step,
            &mut cursor.capture,
        );
        cursor.rendered += step;
    }
}

fn submit_start(
    control: &mut HostedSampler,
    plan: &SamplerSnapshot,
    bus: BusId,
    gain: f32,
    adsr: Adsr,
    at: SessionFrame,
) -> (VoiceId, Seq) {
    let mut batch = control.batch();
    let voice = batch
        .start(
            Start::new(SlotId(0))
                .with_bus(bus)
                .with_gain(gain)
                .with_adsr(adsr),
        )
        .expect("voice");
    let target = batch.submit_at(plan, at).expect("timed");
    (voice, target.seq())
}

fn submit_release(
    control: &mut HostedSampler,
    plan: &SamplerSnapshot,
    voice: VoiceId,
    at: SessionFrame,
) -> Seq {
    let mut batch = control.batch();
    batch.push(Command::Release(voice)).expect("release");
    batch.submit_at(plan, at).expect("release at").seq()
}

fn command_evidence(
    is_release: bool,
    note: usize,
    frame: i64,
    seq: Seq,
    gain: f32,
    release: u64,
) -> Evidence {
    let mut evidence = Evidence::new();
    let op = if is_release { "release" } else { "start" };
    evidence.insert("op", op.to_owned());
    evidence.insert("note", note.to_string());
    evidence.insert("frame", frame.to_string());
    evidence.insert("seq", seq.get().to_string());
    if !is_release {
        evidence.insert("gain", gain.to_string());
        evidence.insert("release_frames", release.to_string());
    }
    evidence
}

fn summary_evidence(
    sample: &LoadedSample,
    epoch: SessionEpoch,
    delivery: usize,
    horizon: usize,
    frames: u64,
    rate: NonZeroU32,
) -> Evidence {
    let mut evidence = Evidence::new();
    evidence.insert("schema", "lsq-sampler-host-v1".to_owned());
    evidence.insert("input_sha256", sample.sha256.clone());
    evidence.insert("input_source_rate", sample.source_rate.to_string());
    evidence.insert("input_source_channels", sample.source_channels.to_string());
    evidence.insert("input_prepared_frames", sample.pcm.left.len().to_string());
    evidence.insert("session_epoch", format!("{epoch:?}"));
    evidence.insert("output_rate", rate.get().to_string());
    evidence.insert("output_channels", "2".to_owned());
    evidence.insert("output_frames", frames.to_string());
    evidence.insert("block_frames", "64".to_owned());
    evidence.insert("delivery_frames", delivery.to_string());
    evidence.insert("horizon_frames", horizon.to_string());
    evidence.insert("graph_delay_frames", "0".to_owned());
    evidence.insert("pcm_oracle", "exact".to_owned());
    evidence.insert("partition_invariance", "exact".to_owned());
    evidence.insert("human_listening", "pending".to_owned());
    evidence
}

fn render_once(sample: &LoadedSample, rate: NonZeroU32, parts: &[u64]) -> Recorded {
    let pools = pools();
    let mut host = offline_host(pools, rate, 64);
    let mut control = host
        .insert_sampler(make_sampler(sample.pcm.clip.clone(), 1, HITS.len()))
        .expect("attach");
    let mut cursor = RenderCursor {
        capture: Capture::default(),
        rendered: 64,
        part: 0,
    };
    render_span(&mut host, rate, 0..64, &mut cursor.capture);
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.graph_delay().get(), 0);
    let base = frame_of(plan.interval().start);
    let epoch = plan.applied().session_epoch();
    let delivery = plan.delivery().get();
    let horizon = plan.horizon().get();
    let total = u64::try_from(base + TAIL).expect("total");
    let minimum = usize::try_from(TAIL).expect("tail");
    assert!(
        sample.pcm.left.len() >= minimum,
        "sample must span {minimum} frames"
    );
    let bus = control.buses()[0];
    let adsr = held_release();
    let release = release_frames(rate);
    let notes: Vec<Note> = HITS
        .iter()
        .map(|(start, release_at, gain)| Note {
            release_at: Some(base + release_at),
            gain: *gain,
            start: base + start,
            release_frames: release,
            bus: 0,
        })
        .collect();
    let mut timeline: Vec<(i64, bool, usize)> = notes
        .iter()
        .enumerate()
        .flat_map(|(index, note)| {
            [
                (note.start, false, index),
                (note.release_at.expect("release at"), true, index),
            ]
        })
        .collect();
    timeline.sort_by_key(|(frame, _, _)| *frame);
    let mut voices: Vec<Option<VoiceId>> = vec![None; notes.len()];
    let mut submitted = Vec::new();
    let mut commands = Vec::new();
    for (frame, is_release, index) in timeline {
        let at = SessionFrame::new(frame);
        let plan = advance_until(&mut control, &mut host, rate, &mut cursor, parts, at);
        let (seq, voice) = if is_release {
            let voice = voices[index].expect("voice");
            (submit_release(&mut control, &plan, voice, at), voice)
        } else {
            let (voice, seq) = submit_start(&mut control, &plan, bus, notes[index].gain, adsr, at);
            voices[index] = Some(voice);
            (seq, voice)
        };
        submitted.push((seq, at, voice, is_release));
        commands.push(command_evidence(
            is_release,
            index,
            frame,
            seq,
            notes[index].gain,
            release,
        ));
    }
    render_span(&mut host, rate, cursor.rendered..total, &mut cursor.capture);
    let mut count = 0_usize;
    for (receipt, (seq, requested, voice, is_release)) in control.receipts().zip(&submitted) {
        assert_eq!(receipt.seq(), *seq);
        let applied = match receipt.outcome() {
            Outcome::Applied { at, .. } => *at,
            other @ Outcome::Rejected(_) => panic!("unexpected receipt: {other:?}"),
        };
        assert_eq!(applied, *requested);
        if *is_release {
            assert!(
                receipt
                    .commands()
                    .iter()
                    .any(|command| matches!(command, Command::Release(id) if *id == *voice))
            );
        } else {
            assert!(receipt.started(*voice).is_some());
        }
        commands[count].insert("applied", frame_of(applied).to_string());
        count += 1;
    }
    assert_eq!(count, submitted.len());
    let frames = usize::try_from(total).expect("frames");
    let expected = master_sum(&mix_buses(&notes, &sample.pcm, frames, 1));
    assert_eq!(cursor.capture.0, expected);
    assert!(expected.iter().all(|value| value.is_finite()));
    retire(&mut host, &control);
    let summary = summary_evidence(sample, epoch, delivery, horizon, total, rate);
    Recorded {
        summary,
        commands,
        pcm: cursor.capture.0,
    }
}

fn render_program(
    sample: &LoadedSample,
    rate: NonZeroU32,
    bank_revision: &str,
    input_name: &str,
    revision: &str,
) -> Recorded {
    let single = render_once(sample, rate, &[1024]);
    let uneven = render_once(sample, rate, &UNEVEN);
    assert_eq!(single.summary, uneven.summary);
    assert_eq!(single.commands, uneven.commands);
    assert_eq!(single.pcm, uneven.pcm);
    let mut recorded = single;
    recorded
        .summary
        .insert("bank_revision", bank_revision.to_owned());
    recorded.summary.insert("input_name", input_name.to_owned());
    recorded
        .summary
        .insert("implementation_revision", revision.to_owned());
    recorded
}

fn publish(mut tap: AudioArtifactTap, recorded: &Recorded) {
    for (key, value) in &recorded.summary {
        tap.evidence_typed(key, value);
    }
    tap.evidence_typed("commands", &recorded.commands);
    tap.push(&recorded.pcm);
    tap.finish().expect("publish listening artifact");
}

#[kithara::test(native)]
fn manifest_and_pcm_oracle_agree_for_the_synthetic_bank() {
    let rate = hz(48_000);
    let sample = synthetic_sample(rate);
    let recorded = render_program(
        &sample,
        rate,
        "synthetic",
        "synthetic-stereo",
        BUILD_REVISION.unwrap_or("unknown"),
    );
    assert_eq!(recorded.commands.len(), HITS.len() * 2);
    assert_eq!(
        recorded.summary.get("human_listening").map(String::as_str),
        Some("pending")
    );
    assert_eq!(
        recorded.summary.get("input_sha256").map(String::as_str),
        Some(sample.sha256.as_str())
    );
    assert_eq!(
        recorded.summary.get("pcm_oracle").map(String::as_str),
        Some("exact")
    );
    for command in &recorded.commands {
        assert_eq!(command.get("frame"), command.get("applied"));
    }
    if let Some(tap) = AudioArtifactTap::from_env(&artifact_label(), rate.get(), 2)
        .expect("optional listening artifact")
    {
        publish(tap, &recorded);
    }
}

#[kithara::test(native)]
#[ignore = "run: just test run -p kithara-host-tests --test host --run-ignored=only -E 'test(=sampler_host_artifact::record_sampler_host_listening_fixture)'"]
fn record_sampler_host_listening_fixture() {
    let rate = hz(48_000);
    let build = BUILD_REVISION.expect("build the recorder with KITHARA_IMPLEMENTATION_REVISION");
    assert_eq!(
        build,
        implementation_revision().expect("checkout revision"),
        "recorder binary and checkout differ"
    );
    let path = PathBuf::from(
        env::var_os("KITHARA_SAMPLER_BANK_SAMPLE")
            .expect("KITHARA_SAMPLER_BANK_SAMPLE must name the bank sample"),
    );
    assert!(
        path.is_absolute(),
        "KITHARA_SAMPLER_BANK_SAMPLE must be absolute"
    );
    let sample = load_sample(&path, rate).expect("bank sample");
    let bank_revision = env::var("KITHARA_SAMPLER_BANK_REVISION").unwrap_or_default();
    let input_name = path
        .file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned());
    let recorded = render_program(&sample, rate, &bank_revision, &input_name, build);
    let tap = AudioArtifactTap::from_env(&artifact_label(), rate.get(), 2)
        .expect("artifact directory")
        .expect("KITHARA_AUDIO_ARTIFACT_DIR must be set for the artifact recorder");
    publish(tap, &recorded);
}
