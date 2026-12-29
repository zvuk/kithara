use std::{fmt::Write, num::NonZeroU32};

use kithara_platform::time::Duration;
use kithara_resampler::rubato::RubatoBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_fixtures::{assets, reference};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::parity::{gzip_len, parity};
use crate::{
    AnalysisDemand, AnalyzerBuilder, JsonFields, TrackAnalysis,
    analyzer::{Extent, Ingest},
};

#[derive(Deserialize)]
struct Corpus {
    sample_rate: u32,
    channels: u16,
    source_frames: u64,
    repetitions: u64,
    total_frames: u64,
    step_frames: u32,
    document: Metadata,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Metadata {
    token: String,
    revision: u64,
    media_origin_ns: u64,
    settled: bool,
    energy_tag: String,
}

#[derive(Deserialize)]
struct Case {
    asset: String,
    sha256: String,
    pcm_sha256: String,
}

fn hex(bytes: &[u8]) -> String {
    let mut result = String::new();
    for byte in bytes {
        write!(result, "{byte:02x}").expect("string");
    }
    result
}

fn analyze(corpus: &Corpus, case: &Case) -> TrackAnalysis {
    let asset = assets::by_name(&case.asset).expect("frozen rhythm asset");
    assert_eq!(hex(&Sha256::digest(asset.bytes())), case.sha256);
    let source = reference::source(&asset).expect("decoded source");
    assert_eq!(source.sample_rate, corpus.sample_rate);
    assert_eq!(source.channels, corpus.channels);
    let channels = usize::from(source.channels);
    assert_eq!(
        source.samples.len(),
        usize::try_from(corpus.source_frames).expect("frames") * channels
    );
    let mut hash = Sha256::new();
    for sample in &source.samples {
        hash.update(sample.to_le_bytes());
    }
    assert_eq!(hex(&hash.finalize()), case.pcm_sha256);
    let pools = pools();
    let rate = NonZeroU32::new(source.sample_rate).expect("rate");
    let mut builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
        .with_beat()
        .with_key()
        .with_energy()
        .with_loudness();
    let mut detector = builder.take_detector().expect("production beat detector");
    let mut pass = builder
        .build(
            rate,
            corpus.document.token.as_str().into(),
            0,
            AnalysisDemand::ALL,
        )
        .expect("DJ pass");
    let mut extent = Extent::default();
    let mut frame_offset = 0;
    for _ in 0..corpus.repetitions {
        for pcm in source.samples.chunks(4096 * channels) {
            let frames = u32::try_from(pcm.len() / channels).expect("chunk");
            let chunk = AudioChunk::new(
                AudioChunkInfo {
                    frames,
                    frame_offset,
                    spec: AudioSpec::new(ChannelLayout::unspecified(source.channels), rate),
                    media_origin: Some(Duration::from_nanos(corpus.document.media_origin_ns)),
                    visible_origin: Some(Duration::ZERO),
                    ..Default::default()
                },
                sample_buffer(&pools, pcm),
            );
            assert_eq!(
                pass.push(&chunk, &mut extent, Some(&mut detector))
                    .expect("PCM"),
                Ingest::Accepted
            );
            frame_offset += u64::from(frames);
        }
    }
    assert_eq!(frame_offset, corpus.total_frames);
    pass.settle();
    let snapshot = pass
        .snapshot(Some(&mut detector), true, Some(frame_offset))
        .expect("DJ snapshot");
    assert_eq!(snapshot.revision(), corpus.document.revision);
    assert_eq!(snapshot.is_settled(), corpus.document.settled);
    assert!(snapshot.is_complete());
    assert_eq!(
        snapshot.fingerprint().energy(),
        Some(corpus.document.energy_tag.as_str())
    );
    assert_eq!(
        snapshot.energy().expect("energy").step_frames().get(),
        corpus.step_frames
    );
    assert!(snapshot.loudness().is_some());
    assert!(snapshot.active_bounds().is_some());
    assert!(snapshot.waveform().is_none());
    snapshot
}

#[kithara::test(native, tracing("kithara_analysis=info"))]
#[case::ambient_dub(0)]
#[case::trip_hop(1)]
#[case::downtempo(2)]
#[case::house(3)]
#[case::techno(4)]
#[case::breakbeat(5)]
fn mobile_bundle_meets_the_fixed_pcm_budgets(#[case] index: usize) {
    let corpus: Corpus =
        serde_json::from_str(include_str!("../../../tests/fixtures/energy-corpus.json"))
            .expect("frozen six-case corpus");
    assert_eq!(corpus.cases.len(), 6);
    let case = &corpus.cases[index];
    let track = analyze(&corpus, case);
    assert!(track.grid().is_some());
    assert!(track.key().is_some());
    let grid_bytes = track.to_json(JsonFields::GRID).expect("grid").len();
    let key_bytes = track.to_json(JsonFields::KEY).expect("key").len();
    let document = parity(&track);
    let raw = document.len();
    let gzip = gzip_len(&document);
    tracing::info!(
        asset = %case.asset, sha256 = %case.sha256, pcm_sha256 = %case.pcm_sha256,
        token = track.token().as_str(), revision = track.revision(), origin = ?track.media_origin(),
        settled = track.is_settled(), tags = ?track.fingerprint(),
        grid_bytes, key_bytes, raw, gzip, "JSON v1 payload sizes"
    );
    assert!(grid_bytes <= 512, "{}: {grid_bytes}", case.asset);
    assert!(key_bytes <= 128, "{}: {key_bytes}", case.asset);
    assert!(raw <= 8192, "{}: {raw}", case.asset);
    assert!(gzip <= 3072, "{}: {gzip}", case.asset);
}
