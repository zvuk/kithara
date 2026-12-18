use std::{
    num::{NonZeroU32, NonZeroU64},
    ops::Range,
};

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout, Speakers};
use kithara_test_fixtures::signal::Wave;
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools, sample_buffer},
    kithara,
};
use num_traits::ToPrimitive;

use crate::{
    AnalysisDemand, AnalyzerBuilder, BlobError, LoudnessSummary, TrackAnalysis,
    analyzer::{Extent, TrackAnalyzers},
};

const RATE: u32 = 48_000;
const CHUNK: usize = 4_096;

fn rate() -> NonZeroU32 {
    NonZeroU32::new(RATE).expect("rate")
}

fn seconds(count: usize) -> usize {
    count * usize::try_from(RATE).expect("rate fits usize")
}

/// Interleaved 1 kHz sine frames at `peak_dbfs` on the `lanes` set, silent elsewhere.
fn tone(lanes: &[bool], peak_dbfs: f64, frames: usize) -> Vec<f32> {
    let peak = (10.0_f64.powf(peak_dbfs / 20.0) * 32_768.0)
        .round()
        .to_i16()
        .expect("level fits 16 bits");
    let wave = Wave::Sine { peak, hz: 1_000.0 };
    (0..frames)
        .flat_map(|frame| {
            let sample = f32::from(wave.sample(frame, RATE)) / 32_768.0;
            lanes.iter().map(move |on| if *on { sample } else { 0.0 })
        })
        .collect()
}

fn stereo_tone(peak_dbfs: f64, frames: usize) -> Vec<f32> {
    tone(&[true, true], peak_dbfs, frames)
}

fn layout_chunk(pools: &Pools, layout: ChannelLayout, samples: &[f32], at: u64) -> AudioChunk {
    let frames = samples.len() / usize::from(layout.channels());
    AudioChunk::new(
        AudioChunkInfo {
            spec: AudioSpec::new(layout, rate()),
            frame_offset: at,
            frames: u32::try_from(frames).expect("chunk frames fit"),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        },
        sample_buffer(pools, samples),
    )
}

fn builder(pools: &Pools) -> AnalyzerBuilder<NoResamplerBackend, TestPools> {
    AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_loudness()
}

fn open(pools: &Pools) -> TrackAnalyzers<NoResamplerBackend, TestPools> {
    builder(pools)
        .build(rate(), "loudness".into(), 0, AnalysisDemand::ALL)
        .expect("pass")
}

/// Push source frames `span` of interleaved `pcm`.
fn push(
    pass: &mut TrackAnalyzers<NoResamplerBackend, TestPools>,
    pools: &Pools,
    layout: ChannelLayout,
    pcm: &[f32],
    span: Range<usize>,
) {
    let channels = usize::from(layout.channels());
    let at = span.start.to_u64().expect("frame");
    pass.push(
        &layout_chunk(
            pools,
            layout,
            &pcm[span.start * channels..span.end * channels],
            at,
        ),
        &mut Extent::default(),
        None,
    )
    .expect("PCM");
}

/// Push `pcm` as the frame `spans`, in their order.
fn measure_spans(
    layout: ChannelLayout,
    pcm: &[f32],
    spans: impl IntoIterator<Item = Range<usize>>,
) -> TrackAnalysis {
    let pools = pools();
    let mut pass = open(&pools);
    for span in spans {
        push(&mut pass, &pools, layout, pcm, span);
    }
    let frames = pcm.len() / usize::from(layout.channels());
    pass.snapshot(None, false, frames.to_u64())
        .expect("snapshot")
}

/// Push `pcm` in `CHUNK`-frame pieces in the given piece order.
fn measure(
    layout: ChannelLayout,
    pcm: &[f32],
    order: impl Fn(Vec<usize>) -> Vec<usize>,
) -> TrackAnalysis {
    let frames = pcm.len() / usize::from(layout.channels());
    let starts = order((0..frames).step_by(CHUNK).collect());
    measure_spans(
        layout,
        pcm,
        starts
            .into_iter()
            .map(|start| start..(start + CHUNK).min(frames)),
    )
}

/// Spans of 1 to 14 frames covering `range` in source order.
fn short_spans(range: Range<usize>) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut start = range.start;
    for len in (1..=14).cycle() {
        if start >= range.end {
            break;
        }
        let end = (start + len).min(range.end);
        spans.push(start..end);
        start = end;
    }
    spans
}

fn summary(analysis: &TrackAnalysis) -> LoudnessSummary {
    analysis.loudness().expect("gated loudness")
}

fn assert_near(actual: f32, expected: f64, tolerance: f64, what: &str) {
    let actual = f64::from(actual);
    assert!(
        (actual - expected).abs() <= tolerance,
        "{what}: {actual} is not within {tolerance} of {expected}"
    );
}

#[kithara::test]
fn loudness_reference_sine_matches_bs1770_in_any_chunk_order() {
    // 1 kHz at -20 dBFS RMS peaks at -16.99 dBFS; on two front channels
    // its K-weighted loudness equals that peak level.
    let peak_dbfs = -20.0 + 10.0 * 2.0_f64.log10();
    let pcm = stereo_tone(peak_dbfs, seconds(5));
    let sequential = measure(ChannelLayout::STEREO, &pcm, |starts| starts);
    let loudness = summary(&sequential);
    assert_near(loudness.integrated_lufs(), peak_dbfs, 0.1, "integrated");
    assert_near(loudness.true_peak_dbtp(), peak_dbfs, 0.1, "true peak");
    assert_eq!(
        sequential.fingerprint().loudness(),
        Some("loudness:bs1770-4:tp4:v2")
    );

    let mut bytes = Vec::new();
    sequential.write_to(&mut bytes).expect("binary v1");
    let read = TrackAnalysis::try_from(bytes.as_slice()).expect("engine-free reader");
    assert_eq!(read.loudness(), Some(loudness));

    let reversed = summary(&measure(ChannelLayout::STEREO, &pcm, |mut starts| {
        starts.reverse();
        starts
    }));
    assert_near(
        reversed.integrated_lufs(),
        f64::from(loudness.integrated_lufs()),
        0.01,
        "reversed chunks",
    );
    assert_near(
        reversed.true_peak_dbtp(),
        f64::from(loudness.true_peak_dbtp()),
        0.01,
        "reversed true peak",
    );
}

#[kithara::test]
fn loudness_gates_absolute_and_relative_blocks_like_ebu_3341() {
    // EBU Tech 3341 case 4 with shorter sections: -72/-36/-23/-36/-72 dBFS.
    // The six blocks straddling the -23 dBFS edges pass the relative gate
    // and pull a 20 s middle 0.06 LU low; the 60 s original sits at 0.02.
    let pcm: Vec<f32> = [(-72.0, 1), (-36.0, 3), (-23.0, 20), (-36.0, 3), (-72.0, 1)]
        .into_iter()
        .flat_map(|(level, duration)| stereo_tone(level, seconds(duration)))
        .collect();
    let loudness = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts));
    assert_near(loudness.integrated_lufs(), -23.0, 0.1, "integrated");
}

#[kithara::test]
fn loudness_range_follows_ebu_3342_short_term_gating() {
    // EBU Tech 3342 case 1 spans 10 LU: -20 then -30 dBFS, here 8 s each,
    // still more than a tenth of the 3 s blocks entirely at either level.
    let pcm: Vec<f32> = [-20.0, -30.0]
        .into_iter()
        .flat_map(|level| stereo_tone(level, seconds(8)))
        .collect();
    let range = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts))
        .lra_lu()
        .expect("short-term blocks");
    assert_near(range, 10.0, 1.0, "loudness range");
}

#[kithara::test]
fn loudness_true_peak_finds_intersample_overs() {
    // A quarter-rate sine sampled 45 degrees off its crest: samples sit at
    // -9.03 dBFS while the reconstructed waveform peaks at -6.02 dBFS.
    let pcm: Vec<f32> = (0..seconds(2))
        .flat_map(|frame| {
            let phase = std::f64::consts::FRAC_PI_2 * frame.to_f64().expect("frame")
                + std::f64::consts::FRAC_PI_4;
            let sample = (0.5 * phase.sin()).to_f32().expect("sample");
            [sample, sample]
        })
        .collect();
    let loudness = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts));
    assert_near(
        loudness.true_peak_dbtp(),
        20.0 * 0.5_f64.log10(),
        0.1,
        "true peak",
    );
}

#[kithara::test]
fn loudness_omits_silence_and_blocks_under_the_absolute_gate() {
    for pcm in [vec![0.0; 2 * seconds(2)], stereo_tone(-72.0, seconds(2))] {
        let analysis = measure(ChannelLayout::STEREO, &pcm, |starts| starts);
        assert_eq!(analysis.loudness(), None);
        let mut bytes = Vec::new();
        analysis.write_to(&mut bytes).expect("binary v1");
        let read = TrackAnalysis::try_from(bytes.as_slice()).expect("reader");
        assert_eq!(read.loudness(), None);
        assert!(read.fingerprint().loudness().is_some());
    }
}

#[kithara::test]
fn loudness_weights_channels_by_decoded_layout() {
    let surround = ChannelLayout::from_speakers([
        Speakers::FRONT_LEFT,
        Speakers::FRONT_RIGHT,
        Speakers::FRONT_CENTER,
        Speakers::LFE,
        Speakers::BACK_LEFT,
        Speakers::BACK_RIGHT,
    ])
    .expect("5.1 layout");
    let lane = |index: usize| {
        let mut lanes = [false; 6];
        lanes[index] = true;
        tone(&lanes, -20.0, seconds(2))
    };
    let level = |layout, index| {
        measure(layout, &lane(index), |starts| starts)
            .loudness()
            .map(LoudnessSummary::integrated_lufs)
    };
    let front = f64::from(level(surround, 0).expect("front left"));
    // A lone front channel reads 3.01 dB under the peak; surrounds weigh +1.5 dB.
    assert_near(
        level(surround, 0).expect("front"),
        -20.0 - 3.01,
        0.1,
        "front left",
    );
    assert_near(
        level(surround, 4).expect("back left"),
        front + 10.0 * 1.41_f64.log10(),
        0.01,
        "back left",
    );
    assert_eq!(level(surround, 3), None, "LFE is excluded");
    assert_near(
        level(ChannelLayout::unspecified(6), 3).expect("unspecified lane"),
        front,
        0.01,
        "unspecified lanes weigh as front channels",
    );
}

#[kithara::test]
fn loudness_resume_continues_an_interrupted_pass() {
    let pcm = stereo_tone(-18.0, seconds(4));
    let frames = pcm.len() / 2;
    let extent = frames.to_u64();
    let uninterrupted = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts));
    let pools = pools();
    let builder = builder(&pools);
    let mut first = builder
        .build(rate(), "loudness".into(), 0, AnalysisDemand::ALL)
        .expect("pass");
    let half = seconds(2);
    first
        .push(
            &layout_chunk(&pools, ChannelLayout::STEREO, &pcm[..2 * half], 0),
            &mut Extent::default(),
            None,
        )
        .expect("PCM");
    let progress = first
        .progress(None, false, NonZeroU64::MIN, extent)
        .expect("checkpoint");

    let mut tampered = progress.decode_resume().expect("decode").expect("resume");
    tampered
        .loudness
        .as_mut()
        .expect("loudness state")
        .segments
        .pop();
    let mut target = builder
        .build(rate(), "loudness".into(), 0, AnalysisDemand::ALL)
        .expect("restore target");
    assert!(matches!(
        target.restore(progress.analysis(), tampered, NonZeroU64::MIN),
        Err(BlobError::Corrupt)
    ));

    let mut resumed = builder
        .restore(&progress, NonZeroU64::MIN)
        .expect("restore");
    resumed
        .push(
            &layout_chunk(
                &pools,
                ChannelLayout::STEREO,
                &pcm[2 * half..],
                half.to_u64().expect("frame"),
            ),
            &mut Extent::default(),
            None,
        )
        .expect("PCM");
    let resumed = summary(&resumed.snapshot(None, false, extent).expect("snapshot"));
    assert_near(
        resumed.integrated_lufs(),
        f64::from(uninterrupted.integrated_lufs()),
        0.01,
        "resumed integrated",
    );
    assert_near(
        resumed.true_peak_dbtp(),
        f64::from(uninterrupted.true_peak_dbtp()),
        0.01,
        "resumed true peak",
    );
}

/// `frames` each at -30, -20 and -36 dBFS, so the gates see real changes.
fn steps(frames: usize) -> Vec<f32> {
    [-30.0, -20.0, -36.0]
        .into_iter()
        .flat_map(|level| stereo_tone(level, frames))
        .collect()
}

fn assert_same(actual: &TrackAnalysis, expected: LoudnessSummary, what: &str) {
    let actual = summary(actual);
    assert_near(
        actual.integrated_lufs(),
        f64::from(expected.integrated_lufs()),
        0.01,
        what,
    );
    assert_near(
        actual.true_peak_dbtp(),
        f64::from(expected.true_peak_dbtp()),
        0.01,
        what,
    );
    assert_eq!(
        actual.lra_lu().is_some(),
        expected.lra_lu().is_some(),
        "{what}"
    );
    if let Some((range, expected)) = actual.lra_lu().zip(expected.lra_lu()) {
        assert_near(range, f64::from(expected), 0.01, what);
    }
}

#[kithara::test]
fn loudness_matches_sequential_arrival_for_reversed_and_shuffled_chunks() {
    let pcm = steps(seconds(2));
    let sequential = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts));
    let reversed = measure(ChannelLayout::STEREO, &pcm, |mut starts| {
        starts.reverse();
        starts
    });
    assert_same(&reversed, sequential, "reversed");
    let shuffled = measure(ChannelLayout::STEREO, &pcm, |starts| {
        (0..3)
            .rev()
            .flat_map(|phase| starts.iter().skip(phase).step_by(3).copied())
            .collect()
    });
    assert_same(&shuffled, sequential, "every third chunk first");
}

#[kithara::test(timeout(Long))]
fn loudness_takes_chunks_of_one_to_fourteen_frames() {
    let level = seconds(1) / 2;
    let pcm = steps(level);
    let frames = pcm.len() / 2;
    let sequential = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts));
    assert_same(
        &measure_spans(ChannelLayout::STEREO, &pcm, short_spans(0..frames)),
        sequential,
        "short chunks in order",
    );
    let (first, second) = (level, 2 * level);
    let islands = short_spans(0..first)
        .into_iter()
        .chain(short_spans(second..frames))
        .chain(short_spans(first..second));
    assert_same(
        &measure_spans(ChannelLayout::STEREO, &pcm, islands),
        sequential,
        "short chunks around a gap",
    );
    let tail_first = short_spans(0..level).into_iter().rev().chain(
        (level..frames)
            .step_by(CHUNK)
            .map(|start| start..(start + CHUNK).min(frames)),
    );
    assert_same(
        &measure_spans(ChannelLayout::STEREO, &pcm, tail_first),
        sequential,
        "short chunks in reverse",
    );
}

#[kithara::test]
fn loudness_resume_keeps_the_source_an_island_still_needs() {
    let pcm = steps(seconds(2));
    let frames = pcm.len() / 2;
    let extent = frames.to_u64();
    let sequential = summary(&measure(ChannelLayout::STEREO, &pcm, |starts| starts));
    let pools = pools();
    let builder = builder(&pools);
    let mut first = open(&pools);
    for span in [seconds(3)..seconds(4), 0..seconds(1)] {
        push(&mut first, &pools, ChannelLayout::STEREO, &pcm, span);
    }
    let progress = first
        .progress(None, false, NonZeroU64::MIN, extent)
        .expect("checkpoint");
    let mut resumed = builder
        .restore(&progress, NonZeroU64::MIN)
        .expect("restore");
    for span in short_spans(seconds(1)..seconds(3))
        .into_iter()
        .chain([seconds(4)..seconds(5), seconds(5)..frames])
    {
        push(&mut resumed, &pools, ChannelLayout::STEREO, &pcm, span);
    }
    assert_same(
        &resumed.snapshot(None, false, extent).expect("snapshot"),
        sequential,
        "resumed around an island",
    );
}

#[kithara::test]
fn loudness_only_pass_measures_active_bounds() {
    let head = seconds(3);
    let tail = seconds(4);
    let mut pcm = vec![0.0; 2 * head];
    pcm.extend(stereo_tone(-20.0, seconds(2)));
    pcm.resize(pcm.len() + 2 * tail, 0.0);
    let analysis = measure(ChannelLayout::STEREO, &pcm, |mut starts| {
        starts.reverse();
        starts
    });
    assert_eq!(
        analysis.fingerprint().bounds(),
        Some("active:rms48:segment:v1")
    );
    let bounds = analysis.active_bounds().expect("audible middle");
    assert_eq!(bounds.first_sound_frame(), head.to_u64().expect("frame"));
    assert_eq!(
        bounds.last_sound_frame() + 1,
        (head + seconds(2)).to_u64().expect("frame")
    );
    assert_eq!(bounds.threshold_dbfs(), -48.0);
    let mut bytes = Vec::new();
    analysis.write_to(&mut bytes).expect("bounds section");
    let read = TrackAnalysis::try_from(bytes.as_slice()).expect("reader");
    assert_eq!(read.active_bounds(), Some(bounds));
}

#[cfg(feature = "analysis-energy")]
#[kithara::test]
fn energy_keeps_the_active_bounds_of_a_loudness_pass() {
    let pools = pools();
    let both = builder(&pools).with_energy();
    assert_eq!(
        both.fingerprint().bounds(),
        Some("active:rms48:lr4-window:v1")
    );
    assert_eq!(
        both.fingerprint_for(AnalysisDemand::LOUDNESS).bounds(),
        Some("active:rms48:segment:v1")
    );
}

/// Magnitude squared of `b / a` at angular frequency `w`, with `a[0] == 1`.
#[cfg(feature = "analysis-energy")]
fn biquad_power(b: [f64; 3], a: [f64; 3], w: f64) -> f64 {
    let section = |c: [f64; 3]| {
        (c[0] + c[1] * w.cos() + c[2] * (2.0 * w).cos()).powi(2)
            + (c[1] * w.sin() + c[2] * (2.0 * w).sin()).powi(2)
    };
    section(b) / section(a)
}

/// The BS.1770-4 K-weighting power gain at `hz` for 48 kHz, from the
/// standard's published shelving and high-pass coefficients.
#[cfg(feature = "analysis-energy")]
fn k_weighting_power(hz: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * hz / f64::from(RATE);
    biquad_power(
        [1.53512485958697, -2.69169618940638, 1.19839281085285],
        [1.0, -1.69065929318241, 0.73248077421585],
        w,
    ) * biquad_power(
        [1.0, -2.0, 1.0],
        [1.0, -1.99004745483398, 0.99007225036621],
        w,
    )
}

#[cfg(feature = "analysis-energy")]
#[kithara::test]
fn equal_raw_rms_differs_in_weighted_loudness_but_not_in_raw_energy() {
    let pools = pools();
    let both = builder(&pools).with_energy();
    let frames = seconds(4);
    let peak = 8_192_i16;
    let measure = |hz: f64| {
        let wave = Wave::Sine { hz, peak };
        let pcm: Vec<f32> = (0..frames)
            .map(|frame| f32::from(wave.sample(frame, RATE)) / 32_768.0)
            .collect();
        let mut pass = both
            .build(rate(), "balance".into(), 0, AnalysisDemand::ALL)
            .expect("pass");
        push(&mut pass, &pools, ChannelLayout::MONO, &pcm, 0..frames);
        pass.snapshot(None, false, frames.to_u64())
            .expect("snapshot")
    };
    let [low, high] = [100.0, 8_000.0].map(|hz| (hz, measure(hz)));
    let raw = |analysis: &TrackAnalysis| {
        analysis
            .energy()
            .expect("raw energy")
            .mean_db_in_range(0.0..4.0)
            .expect("measured tone")[0]
    };
    assert!(
        (raw(&low.1) - raw(&high.1)).abs() < 0.3,
        "equal raw RMS reads equal in raw energy"
    );
    let mean_square = (f64::from(peak) / 32_768.0).powi(2) / 2.0;
    for (hz, analysis) in [&low, &high] {
        let expected = -0.691 + 10.0 * (mean_square * k_weighting_power(*hz)).log10();
        assert_near(
            summary(analysis).integrated_lufs(),
            expected,
            0.1,
            "K-weighted loudness",
        );
    }
    let difference = summary(&high.1).integrated_lufs() - summary(&low.1).integrated_lufs();
    assert!(difference > 3.0, "the weighted difference is {difference}");
}
