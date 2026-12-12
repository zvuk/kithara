#![cfg(not(target_arch = "wasm32"))]

use std::io::Cursor;

use kithara_broadcast::{BroadcastConfig, LiveWindow, PlaylistSnapshot, Segmenter};
use kithara_decode::{
    DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory, GaplessInfo,
    GaplessTrimmer, delay::EncoderDelays,
};
use kithara_encode::{StreamBackend, StreamEncoder};
use kithara_platform::time::Duration;
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo, ReaderControl};
use kithara_test_fixtures::{integration_fixtures::packaging_tone, signal::goertzel_magnitude};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_worker::{Worker, WorkerConfig};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const TONE_HZ: f64 = 440.0;
const FRAMES: usize = 2 * SAMPLE_RATE as usize;
const TARGET: Duration = Duration::from_millis(500);
const TONE_MARGIN: f64 = 50.0;

fn broadcast(samples: &[f32]) -> PlaylistSnapshot {
    const BIT_RATE: u64 = 128_000;
    const PUSH_FRAMES: usize = 1_500;

    let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
        .sample_rate(SAMPLE_RATE)
        .channels(CHANNELS)
        .bit_rate(BIT_RATE)
        .segment_target(TARGET)
        .build();
    let mut encoder = StreamEncoder::builder()
        .backend(StreamBackend::Fdk)
        .sample_rate(SAMPLE_RATE)
        .channels(CHANNELS)
        .bit_rate(BIT_RATE)
        .timescale(SAMPLE_RATE)
        .build()
        .expect("open the streaming AAC-LC encoder");
    let mut segmenter = Segmenter::new(&config).expect("open the segmenter");
    let mut window = LiveWindow::new(&config).expect("open the window");

    let mut units = Vec::new();
    for chunk in samples.chunks(PUSH_FRAMES * usize::from(CHANNELS)) {
        units.extend(encoder.push(chunk).expect("push interleaved f32"));
    }
    units.extend(encoder.finish().expect("finish the stream"));

    for unit in &units {
        if let Some(segment) = segmenter.push(unit).expect("package the access unit") {
            window.push(segment);
        }
    }
    if let Some(segment) = segmenter.flush() {
        window.push(segment);
    }
    window.finish();

    window.snapshot()
}

fn decode_left_channel(
    bytes: Vec<u8>,
    backend: DecoderBackend,
    starts_at_encoder_head: bool,
) -> Vec<f32> {
    let mut decoder = DecoderFactory::create_from_media_info(
        Cursor::new(bytes),
        &MediaInfo::builder()
            .codec(AudioCodec::AacLc)
            .container(ContainerFormat::Adts)
            .build(),
        DecoderConfig::<kithara_resampler::NoResamplerBackend, TestPools>::builder()
            .pools(pools())
            .backend(backend)
            .build(),
    )
    .expect("create the ADTS AAC-LC decoder");

    let gapless = if starts_at_encoder_head {
        let delays = EncoderDelays::default();
        delays
            .resolve(&mut *decoder, 0, None, &ReaderControl::new(None), |_, _| {
                unreachable!("ADTS input has no alternate variants")
            })
            .expect("resolve the encoder head");
        while !decoder.has_prepared_result() {
            decoder.prepare_next_chunk();
        }
        delays
            .settle_prepared(&mut *decoder, 0)
            .expect("settle the decoded profile");
        let gapless = decoder.track_info().gapless.expect("resolved head trim");
        assert!(gapless.leading_frames > 0, "AAC encoder head is trimmed");
        gapless
    } else {
        GaplessInfo::new(0, 0)
    };
    let mut trimmer = GaplessTrimmer::from(gapless);
    let mut left = Vec::new();
    while let DecoderChunkOutcome::Chunk(chunk) = decoder.next_chunk().expect("decode chunk") {
        for chunk in trimmer.push(*chunk).expect("valid gapless PCM") {
            let channels = usize::from(chunk.spec().channels());
            left.extend(chunk.samples.iter().step_by(channels));
        }
    }
    for chunk in trimmer.flush().expect("valid gapless PCM") {
        let channels = usize::from(chunk.spec().channels());
        left.extend(chunk.samples.iter().step_by(channels));
    }
    left
}

fn assert_carries_the_tone(pcm: &[f32], label: &str) {
    let tone = goertzel_magnitude(pcm, TONE_HZ, SAMPLE_RATE);
    let off_tone = goertzel_magnitude(pcm, TONE_HZ * 3.0, SAMPLE_RATE);

    assert!(
        tone > off_tone * TONE_MARGIN,
        "{label}: expected a {TONE_HZ} Hz tone over {} frames: |tone| = {tone:.1}, \
         |off tone| = {off_tone:.1}",
        pcm.len()
    );
}

#[kithara::test]
#[case::platform_default(DecoderBackend::default())]
#[case::symphonia(DecoderBackend::Symphonia)]
fn the_packaged_segments_decode_back_to_the_source_tone(
    packaging_tone: Vec<f32>,
    #[case] backend: DecoderBackend,
) {
    const PRIMING_SKIP_FRAMES: usize = 4_800;

    let snapshot = broadcast(&packaging_tone);

    assert!(
        snapshot.segments.len() >= 3,
        "expected several segments, packaged {}",
        snapshot.segments.len()
    );
    assert!(snapshot.is_finished);
    assert!(snapshot.playlist.contains("#EXT-X-ENDLIST"));

    let mut stream = Vec::new();
    for segment in snapshot.segments.iter() {
        stream.extend_from_slice(&segment.bytes);
    }

    let decoded = decode_left_channel(stream, backend, true);
    let priming_slack = 2 * StreamEncoder::FRAME_SAMPLES;
    assert!(
        decoded.len() >= FRAMES - priming_slack && decoded.len() <= FRAMES + priming_slack,
        "decoded {} frames, expected {FRAMES} within {priming_slack} frames of priming",
        decoded.len()
    );

    assert_carries_the_tone(&decoded[PRIMING_SKIP_FRAMES..], "concatenated stream");
}

#[kithara::test]
#[case::platform_default(DecoderBackend::default())]
#[case::symphonia(DecoderBackend::Symphonia)]
fn a_late_joiner_decodes_one_segment_on_its_own(
    packaging_tone: Vec<f32>,
    #[case] backend: DecoderBackend,
) {
    const SEGMENT_PRIMING_SKIP_FRAMES: usize = 2_048;

    let snapshot = broadcast(&packaging_tone);

    let joined = snapshot
        .segments
        .iter()
        .rev()
        .nth(1)
        .expect("a full segment before the tail");
    let decoded = decode_left_channel(joined.bytes.to_vec(), backend, false);

    let declared = usize::try_from(joined.duration_ts).expect("duration fits usize");
    let priming_slack = 2 * StreamEncoder::FRAME_SAMPLES;
    assert!(
        decoded.len().abs_diff(declared) <= priming_slack,
        "segment {} declares {declared} frames of audio and decoded to {}, past the \
         {priming_slack} frames a standalone segment loses to decoder priming",
        joined.seq,
        decoded.len()
    );
    assert_carries_the_tone(
        &decoded[SEGMENT_PRIMING_SKIP_FRAMES..],
        &format!("segment {}", joined.seq),
    );
}
