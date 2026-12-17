use std::{
    f64::consts::PI,
    fmt::Write,
    num::{NonZeroU32, NonZeroU64},
};

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout, FrameCoverage};
use kithara_test_fixtures::{
    analysis_fixtures::{analysis_pcm, analysis_silence, waveform_peak_tones},
    assets, reference,
};
use kithara_test_utils::{
    bufpool::{pools, pools_with_budget, sample_buffer},
    kithara,
};
use num_traits::ToPrimitive;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::fixtures::{chunk, info, spec};
use crate::{
    AnalysisDemand, AnalysisFingerprint, AnalysisParams, AnalyzerBuilder, BandLayout, BlobError,
    EnergyMap, RangeSet, TrackAnalysis,
    analyzer::{Extent, Ingest},
};

#[kithara::test]
fn energy_resume_rejects_uncovered_native_windows(analysis_pcm: &'static [f32]) {
    let pools = pools();
    let rate = NonZeroU32::new(44_100).expect("rate");
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    let mut pass = builder
        .build(rate, "resume-coverage".into(), 0, AnalysisDemand::ALL)
        .expect("pass");
    pass.push(
        &chunk(&pools, &analysis_pcm[..8192], 0),
        &mut Extent::default(),
        None,
    )
    .expect("PCM");
    let progress = pass
        .progress(None, false, NonZeroU64::MIN, Some(10240))
        .expect("checkpoint");
    builder
        .restore(&progress, NonZeroU64::MIN)
        .expect("healthy restore");
    let expect_corrupt = |resume| {
        let mut restored = builder
            .build(rate, "resume-coverage".into(), 0, AnalysisDemand::ALL)
            .expect("restore target");
        assert!(matches!(
            restored.restore(progress.analysis(), resume, NonZeroU64::MIN),
            Err(BlobError::Corrupt)
        ));
    };
    for (at, frames) in [(0, 1024), (3072, 1024), (6144, 3072), (12288, 3072)] {
        let mut resume = progress.decode_resume().expect("decode").expect("resume");
        let windows = &mut resume.energy.as_mut().expect("energy state").windows;
        assert_eq!(windows.len(), 1);
        assert_eq!((windows[0].0, windows[0].1), (0, 3072));
        windows[0].0 = at;
        windows[0].1 = frames;
        expect_corrupt(resume);
    }
    let mut resume = progress.decode_resume().expect("decode").expect("resume");
    let energy = resume.energy.as_mut().expect("energy state");
    energy.windows.clear();
    expect_corrupt(resume);
    let mut resume = progress.decode_resume().expect("decode").expect("resume");
    let energy = resume.energy.as_mut().expect("energy state");
    assert_eq!(energy.layout, Some(ChannelLayout::STEREO));
    energy.layout = Some(ChannelLayout::MONO);
    expect_corrupt(resume);
    let mut encoded = Vec::new();
    progress
        .resume()
        .expect("state")
        .write_to(&mut encoded)
        .expect("KAR");
    let body = crate::blob::frame::read_frame(&encoded, *b"KAR\0").expect("frame");
    let mut reader = crate::blob::Reader::new(&body);
    assert_eq!(reader.read_u64().expect("chunk size"), 1);
    let mut waveform = reader.read_section().expect("waveform section").to_vec();
    let mut reader = crate::blob::Reader::new(&waveform);
    assert_eq!(reader.read_u64().expect("reduced count"), 1);
    assert_eq!(reader.read_u64().expect("reduced index"), 0);
    assert!(!reader.read_bool().expect("power-only marker"));
    assert_eq!(reader.read_u64().expect("partial count"), 1);
    let index = waveform.len() - reader.remaining();
    assert_eq!(reader.read_u64().expect("partial index"), 2);
    assert_eq!(reader.read_samples().expect("PCM").len(), 8192);
    assert_eq!(reader.read_u64().expect("written count"), 1);
    let start = waveform.len() - reader.remaining();
    assert_eq!(reader.read_u64().expect("written start"), 2048);
    assert_eq!(reader.read_u64().expect("written frames"), 2048);
    for (offset, value) in [(index, 8_u64), (start, 8192)] {
        waveform[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    let mut resume = progress.decode_resume().expect("decode").expect("resume");
    resume.waveform = Some(
        kithara_waveform::WaveformResume::decode(&mut crate::blob::Reader::new(&waveform))
            .expect("locally valid shifted partial"),
    );
    expect_corrupt(resume);
}

#[kithara::test]
fn energy_order_gaps_combined_waveform_and_resume_match(analysis_pcm: &'static [f32]) {
    let pools = pools();
    let rate = NonZeroU32::new(44_100).expect("rate");
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_energy_windows(NonZeroU32::new(4).expect("step"));
    let frames = 44_100;
    let mut sequential = builder
        .build(rate, "energy".into(), 0, AnalysisDemand::ALL)
        .expect("pass");
    sequential
        .push(
            &chunk(&pools, &analysis_pcm[..frames * 2], 0),
            &mut Extent::default(),
            None,
        )
        .expect("PCM");
    let expected = sequential
        .snapshot(None, false, Some(frames as u64))
        .expect("snapshot");
    let combined = builder.clone().with_waveform(NonZeroU32::MIN);
    let mut shuffled = combined
        .build(rate, "energy".into(), 0, AnalysisDemand::ALL)
        .expect("combined pass");
    for (start, end) in [(0, 4096), (8192, frames)] {
        shuffled
            .push(
                &chunk(&pools, &analysis_pcm[start * 2..end * 2], start as u64),
                &mut Extent::default(),
                None,
            )
            .expect("PCM");
    }
    let early = shuffled
        .snapshot(None, false, Some(frames as u64))
        .expect("snapshot");
    assert!(!early.energy().expect("energy").coverage().contains(&4096));
    let progress = shuffled
        .progress(None, false, NonZeroU64::MIN, Some(frames as u64))
        .expect("checkpoint");
    let mut encoded = Vec::new();
    progress.write_to(&mut encoded).expect("checkpoint bytes");
    let progress = crate::AnalysisProgress::try_from((encoded.as_slice(), &combined.fingerprint()))
        .expect("tagged checkpoint read");
    assert_eq!(progress.analysis().energy(), early.energy());
    let mut resumed = combined
        .restore(&progress, NonZeroU64::MIN)
        .expect("restore");
    resumed
        .push(
            &chunk(&pools, &analysis_pcm[4096 * 2..8192 * 2], 4096),
            &mut Extent::default(),
            None,
        )
        .expect("fill gap");
    let final_snapshot = resumed
        .snapshot(None, false, Some(frames as u64))
        .expect("snapshot");
    assert_eq!(final_snapshot.energy(), expected.energy());
    assert!(final_snapshot.waveform().is_some());
}

#[kithara::test]
fn a_combined_pass_fits_storage_for_one_filter_bank(analysis_pcm: &'static [f32]) {
    let pools = pools_with_budget(256 * 1024);
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_waveform(NonZeroU32::MIN)
        .with_energy_windows(NonZeroU32::MIN);
    let mut pass = builder
        .build(
            NonZeroU32::new(44_100).expect("rate"),
            "shared".into(),
            0,
            AnalysisDemand::ALL,
        )
        .expect("one filter bank");
    pass.push(
        &chunk(&pools, &analysis_pcm[..8192], 0),
        &mut Extent::default(),
        None,
    )
    .expect("one filter scratch plus input and partial window");
    let snapshot = pass
        .snapshot(None, false, Some(4096))
        .expect("single shared tail reduction");
    assert!(snapshot.waveform().is_some());
    assert!(snapshot.energy().is_some());
}

#[kithara::test]
fn energy_sine_bands_match_in_mono_stereo_and_antiphase(waveform_peak_tones: [Vec<f32>; 5]) {
    type EnergyEvidence = (Vec<[u8; EnergyMap::CHANNELS]>, RangeSet<u64>);

    let pools = pools();
    let rate = NonZeroU32::new(44_100).expect("rate");
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    for (band, index) in [0, 2, 3, 4].into_iter().enumerate() {
        let mono = &waveform_peak_tones[index];
        let sources: [(ChannelLayout, Vec<f32>); 3] = [
            (ChannelLayout::MONO, mono.clone()),
            (
                ChannelLayout::STEREO,
                mono.iter().flat_map(|sample| [*sample, *sample]).collect(),
            ),
            (
                ChannelLayout::STEREO,
                mono.iter().flat_map(|sample| [*sample, -*sample]).collect(),
            ),
        ];
        let mut expected: Option<EnergyEvidence> = None;
        for (layout, pcm) in sources {
            let mut pass = builder
                .build(rate, "bands".into(), 0, AnalysisDemand::ALL)
                .expect("pass");
            let chunk = AudioChunk::new(
                AudioChunkInfo {
                    frames: u32::try_from(mono.len()).expect("frames"),
                    spec: AudioSpec::new(layout, rate),
                    ..Default::default()
                },
                sample_buffer(&pools, &pcm),
            );
            pass.push(&chunk, &mut Extent::default(), None)
                .expect("PCM");
            let snapshot = pass
                .snapshot(None, false, Some(mono.len().to_u64().expect("frames")))
                .expect("snapshot");
            let map = snapshot.energy().expect("energy");
            assert_eq!(map.channel_layout(), Some(layout));
            if let Some((samples, coverage)) = &expected {
                assert_eq!(map.samples(), samples.as_slice());
                assert_eq!(map.coverage(), coverage);
            } else {
                expected = Some((map.samples().to_vec(), map.coverage().clone()));
            }
            let levels = map.mean_db_in_range(0.0..2.0).expect("measured tone");
            let dominant = levels[1..]
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .expect("four bands")
                .0;
            assert_eq!(dominant, band);
        }
    }
}

#[kithara::test]
fn energy_active_bounds_trim_leading_and_trailing_silence(
    analysis_pcm: &'static [f32],
    analysis_silence: Vec<f32>,
) {
    let rate = NonZeroU32::new(44_100).expect("rate");
    let head = 3 * 44_100;
    let tail = 4 * 44_100;
    let mut pcm: Vec<f32> = analysis_silence[..head]
        .iter()
        .flat_map(|sample| [*sample; 2])
        .collect();
    pcm.extend_from_slice(&analysis_pcm[..2 * 44_100 * 2]);
    pcm.extend(
        analysis_silence[..tail]
            .iter()
            .flat_map(|sample| [*sample; 2]),
    );
    let pools = pools();
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    let mut pass = builder
        .build(rate, "bounds".into(), 0, AnalysisDemand::ALL)
        .expect("pass");
    pass.push(&chunk(&pools, &pcm, 0), &mut Extent::default(), None)
        .expect("PCM");
    pass.settle();
    let snapshot = pass
        .snapshot(None, true, Some(9 * 44_100))
        .expect("snapshot");
    let bounds = snapshot.active_bounds().expect("audible middle");
    let first = bounds.first_sound_frame().to_f64().expect("frame") / f64::from(rate.get());
    let last = (bounds.last_sound_frame() + 1).to_f64().expect("frame") / f64::from(rate.get());
    assert!((first - 3.0).abs() < 0.07, "{first}");
    assert!((last - 5.0).abs() < 0.07, "{last}");
    assert_eq!(bounds.threshold_dbfs(), -48.0);
    let mut bytes = Vec::new();
    snapshot.write_to(&mut bytes).expect("bounds section");
    let read = TrackAnalysis::try_from(bytes.as_slice()).expect("reader");
    assert_eq!(read.active_bounds(), Some(bounds));
}

#[kithara::test]
fn energy_demand_fixes_the_source_layout_before_admission(analysis_pcm: &'static [f32]) {
    let pools = pools();
    let frames = 8192;
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_waveform(NonZeroU32::MIN)
        .with_energy();
    let mono = AudioChunk::new(
        AudioChunkInfo {
            frames: u32::try_from(frames).expect("frames"),
            spec: AudioSpec::new(ChannelLayout::MONO, spec().sample_rate),
            ..info(frames.to_u64().expect("frames"))
        },
        sample_buffer(&pools, &analysis_pcm[..frames]),
    );
    let stereo = chunk(&pools, &analysis_pcm[..frames * 2], 0);
    let extent = Some(2 * frames.to_u64().expect("frames"));

    let mut waveform = builder
        .build(
            spec().sample_rate,
            "layout".into(),
            0,
            AnalysisDemand::WAVEFORM,
        )
        .expect("waveform-only pass");
    for offered in [&stereo, &mono] {
        assert_eq!(
            waveform
                .push(offered, &mut Extent::default(), None)
                .expect("ingest"),
            Ingest::Accepted
        );
    }

    let mut energy = builder
        .build(spec().sample_rate, "layout".into(), 0, AnalysisDemand::ALL)
        .expect("energy pass");
    assert_eq!(
        energy
            .push(&stereo, &mut Extent::default(), None)
            .expect("ingest"),
        Ingest::Accepted
    );
    assert_eq!(
        energy
            .push(&mono, &mut Extent::default(), None)
            .expect("ingest"),
        Ingest::ForeignLayout
    );
    let snapshot = energy.snapshot(None, false, extent).expect("snapshot");
    assert_eq!(
        snapshot.coverage().iter().collect::<Vec<_>>(),
        vec![&(0..frames.to_u64().expect("frames"))]
    );
    let map = snapshot.energy().expect("energy");
    assert_eq!(map.channel_layout(), Some(ChannelLayout::STEREO));
    assert!(!map.coverage().is_empty());
    assert!(
        map.coverage()
            .iter()
            .all(|span| snapshot.coverage().covers(span))
    );
    let progress = energy
        .progress(None, false, NonZeroU64::MIN, extent)
        .expect("checkpoint");
    let mut resumed = builder
        .restore(&progress, NonZeroU64::MIN)
        .expect("restore");
    assert_eq!(
        resumed
            .push(&mono, &mut Extent::default(), None)
            .expect("ingest"),
        Ingest::ForeignLayout
    );
}

#[kithara::test]
fn a_refused_layout_changes_neither_clock_nor_layout(analysis_pcm: &'static [f32]) {
    let pools = pools();
    let rate = spec().sample_rate;
    let frames = 4096;
    let stereo = &analysis_pcm[..frames * 2];
    let offer = |layout, at: usize, origin: Option<Duration>| AudioChunkInfo {
        frames: u32::try_from(frames).expect("frames"),
        frame_offset: at.to_u64().expect("offset"),
        spec: AudioSpec::new(layout, rate),
        media_origin: origin,
        visible_origin: origin,
        ..Default::default()
    };
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    let mut pass = builder
        .build(rate, "provenance".into(), 0, AnalysisDemand::ENERGY)
        .expect("energy pass");
    let mut extent = Extent::default();

    let silent = AudioChunk::new(
        AudioChunkInfo {
            frames: 0,
            ..offer(ChannelLayout::unspecified(0), 0, None)
        },
        sample_buffer(&pools, &[]),
    );
    assert_eq!(
        pass.push(&silent, &mut extent, None).expect("ingest"),
        Ingest::ForeignLayout
    );
    let first = AudioChunk::new(
        offer(ChannelLayout::STEREO, 0, None),
        sample_buffer(&pools, stereo),
    );
    assert_eq!(
        pass.push(&first, &mut extent, None).expect("ingest"),
        Ingest::Accepted
    );

    let (mut tx, mut rx) = crate::producer::ring::open(&pools, frames * 4, 4).expect("ring");
    let mut out = pools.get::<f32>();
    let same_count = offer(
        ChannelLayout::unspecified(2),
        frames,
        Some(Duration::from_secs(1)),
    );
    assert!(tx.push(&same_count, stereo));
    let span = rx.pop(&mut out).expect("offered range");
    assert_eq!(
        pass.push_ingest(&out[..], span, &mut extent, None)
            .expect("ingest"),
        Ingest::ForeignLayout
    );
    let native = offer(ChannelLayout::STEREO, frames, Some(Duration::from_secs(2)));
    assert!(tx.push(&native, stereo));
    let span = rx.pop(&mut out).expect("offered range");
    assert_eq!(
        pass.push_ingest(&out[..], span, &mut extent, None)
            .expect("ingest"),
        Ingest::Accepted,
        "a refused range must not have fixed the unknown source clock"
    );

    let extent = Some(2 * frames.to_u64().expect("frames"));
    let snapshot = pass.snapshot(None, false, extent).expect("snapshot");
    assert_eq!(
        snapshot.coverage().iter().collect::<Vec<_>>(),
        vec![&(0..2 * frames.to_u64().expect("frames"))]
    );
    assert_eq!(snapshot.media_origin(), Some(Duration::from_secs(2)));
    let map = snapshot.energy().expect("energy");
    assert_eq!(map.channel_layout(), Some(ChannelLayout::STEREO));
    assert!(!map.coverage().is_empty());
    let progress = pass
        .progress(None, false, NonZeroU64::MIN, extent)
        .expect("checkpoint");
    builder
        .restore(&progress, NonZeroU64::MIN)
        .expect("restore");
}

#[kithara::test]
fn energy_leaves_a_multichannel_source_unmeasured(analysis_pcm: &'static [f32]) {
    let pools = pools();
    let frames = 8192;
    let six: Vec<f32> = analysis_pcm[..frames * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .flat_map(|frame| [frame[0], frame[1], frame[0], frame[1], frame[0], frame[1]])
        .collect();
    let layout = ChannelLayout::unspecified(6);
    let chunk = AudioChunk::new(
        AudioChunkInfo {
            frames: u32::try_from(frames).expect("frames"),
            spec: AudioSpec::new(layout, spec().sample_rate),
            ..info(0)
        },
        sample_buffer(&pools, &six),
    );
    let mut pass = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_waveform(NonZeroU32::MIN)
        .with_energy()
        .build(spec().sample_rate, "six".into(), 0, AnalysisDemand::ALL)
        .expect("pass");
    assert_eq!(
        pass.push(&chunk, &mut Extent::default(), None)
            .expect("ingest"),
        Ingest::Accepted
    );
    let snapshot = pass
        .snapshot(None, false, Some(frames.to_u64().expect("frames")))
        .expect("snapshot");
    assert!(snapshot.waveform().is_some());
    let map = snapshot.energy().expect("energy requested");
    assert_eq!(map.channel_layout(), Some(layout));
    assert!(map.coverage().is_empty());
    assert_eq!(map.mean_db_in_range(0.0..1.0), None);
    assert_eq!(snapshot.active_bounds(), None);
}

#[kithara::test]
fn equal_raw_rms_keeps_distinct_band_labels(waveform_peak_tones: [Vec<f32>; 5]) {
    let pools = pools();
    let rate = NonZeroU32::new(44_100).expect("rate");
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    let rms = |pcm: &[f32]| {
        (pcm.iter()
            .map(|sample| f64::from(*sample).powi(2))
            .sum::<f64>()
            / pcm.len().to_f64().expect("length"))
        .sqrt()
    };
    let [low, _, _, _, high] = waveform_peak_tones;
    let gain = rms(low.as_slice()) / rms(high.as_slice());
    let high: Vec<f32> = high
        .iter()
        .map(|sample| (f64::from(*sample) * gain).to_f32().expect("sample"))
        .collect();
    let levels = [low, high].map(|pcm| {
        let mut pass = builder
            .build(rate, "balance".into(), 0, AnalysisDemand::ENERGY)
            .expect("energy-only pass");
        let chunk = AudioChunk::new(
            AudioChunkInfo {
                frames: u32::try_from(pcm.len()).expect("frames"),
                spec: AudioSpec::new(ChannelLayout::MONO, rate),
                ..Default::default()
            },
            sample_buffer(&pools, &pcm),
        );
        pass.push(&chunk, &mut Extent::default(), None)
            .expect("PCM");
        let snapshot = pass
            .snapshot(None, false, Some(pcm.len().to_u64().expect("frames")))
            .expect("snapshot");
        assert_eq!(snapshot.fingerprint().energy(), Some("energy:lr4:w4:v3"));
        assert_eq!(snapshot.fingerprint().loudness(), None);
        assert_eq!(snapshot.loudness(), None);
        snapshot
            .energy()
            .expect("energy")
            .mean_db_in_range(0.0..pcm.len().to_f64().expect("frames") / f64::from(rate.get()))
            .expect("measured tone")
    });
    let [low, high] = levels;
    assert!((low[0] - high[0]).abs() < 0.5, "{low:?} {high:?}");
    assert!(low[1] - high[1] > 12.0, "{low:?} {high:?}");
    assert!(high[4] - low[4] > 12.0, "{low:?} {high:?}");
}

const LAYOUT_RATE: u32 = 48_000;

/// Each band's LR4 crossover edges in frequency order: its high-pass edge, if
/// any, and its low-pass edge, if any, for bands split at `edges`.
fn band_filters(edges: &[f64]) -> Vec<Vec<(f64, bool)>> {
    (0..=edges.len())
        .map(|band| {
            let high = band.checked_sub(1).map(|edge| (edges[edge], true));
            let low = edges.get(band).map(|edge| (*edge, false));
            high.into_iter().chain(low).collect()
        })
        .collect()
}

/// Squared magnitude of a Linkwitz-Riley 4th-order section at `hz`: two
/// cascaded Butterworth biquads under the bilinear transform's frequency warp.
fn lr4_power(hz: f64, edge: f64, high: bool) -> f64 {
    let rate = f64::from(LAYOUT_RATE);
    let x = (PI * hz / rate).tan() / (PI * edge / rate).tan();
    let x4 = x.powi(4);
    let section = if high { x4 * x4 } else { 1.0 };
    section / (1.0 + x4).powi(2)
}

/// Measure one mono tone per band under `params` and compare each band's
/// interior level with the analytic response of that band's filters.
fn assert_layout_matches_reference(params: AnalysisParams, edges: &[f64], tones: &[f64]) {
    const LAYOUT_AMPLITUDE: f64 = 0.25;

    let pools = pools();
    let rate = NonZeroU32::new(LAYOUT_RATE).expect("rate");
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_energy()
        .with_analysis_params(params);
    let filters = band_filters(edges);
    assert_eq!(tones.len(), filters.len());
    let frames = 2 * LAYOUT_RATE.to_usize().expect("rate");
    let mean_square = LAYOUT_AMPLITUDE * LAYOUT_AMPLITUDE / 2.0;
    for (band, (hz, filters)) in tones.iter().zip(&filters).enumerate() {
        let pcm: Vec<f32> = (0..frames)
            .map(|frame| {
                let phase = 2.0 * PI * hz * frame.to_f64().expect("frame") / f64::from(LAYOUT_RATE);
                (LAYOUT_AMPLITUDE * phase.sin()).to_f32().expect("sample")
            })
            .collect();
        let mut pass = builder
            .build(rate, "layout".into(), 0, AnalysisDemand::ENERGY)
            .expect("energy-only pass");
        let chunk = AudioChunk::new(
            AudioChunkInfo {
                frames: u32::try_from(frames).expect("frames"),
                spec: AudioSpec::new(ChannelLayout::MONO, rate),
                ..Default::default()
            },
            sample_buffer(&pools, &pcm),
        );
        pass.push(&chunk, &mut Extent::default(), None)
            .expect("PCM");
        let snapshot = pass
            .snapshot(None, false, frames.to_u64())
            .expect("snapshot");
        let map = snapshot.energy().expect("energy");
        assert_eq!(map.bands(), edges.len() + 1);
        let levels = map.mean_db_in_range(0.6..1.4).expect("interior bins");
        assert_eq!(levels.len(), map.channels());
        let reference = |power: f64| 10.0 * (mean_square * power).log10();
        let band_power: f64 = filters
            .iter()
            .map(|(edge, high)| lr4_power(*hz, *edge, *high))
            .product();
        assert!(
            (f64::from(levels[0]) - reference(1.0)).abs() <= 0.2,
            "broadband {levels:?}"
        );
        assert!(
            (f64::from(levels[band + 1]) - reference(band_power)).abs() <= 0.2,
            "band {band} at {hz} Hz: {levels:?} vs {}",
            reference(band_power)
        );
        assert!(map.is_context_limited(0));
        assert!(!map.is_context_limited(1));
    }
}

#[kithara::test]
fn four_band_layouts_match_the_analytic_reference_in_the_interior() {
    let defaults = AnalysisParams::default();
    assert_layout_matches_reference(
        defaults,
        &defaults.band_edges_hz(),
        &[50.0, 400.0, 2_700.0, 12_000.0],
    );
    let edges = [100.0, 800.0, 5_000.0];
    assert_layout_matches_reference(
        AnalysisParams::builder().band_edges_hz(edges).build(),
        &edges,
        &[40.0, 280.0, 2_000.0, 12_000.0],
    );
}

#[kithara::test]
fn five_band_layouts_match_the_analytic_reference_in_the_interior() {
    let defaults = AnalysisParams::default();
    let [low, mid, high] = defaults.band_edges_hz();
    let split = 12_000.0;
    assert_layout_matches_reference(
        AnalysisParams::builder()
            .layout(BandLayout::Five { split_hz: split })
            .build(),
        &[low, mid, high, split],
        &[50.0, 400.0, 2_700.0, 9_000.0, 18_000.0],
    );
}

#[kithara::test]
fn a_checkpoint_restores_only_under_its_own_band_layout(analysis_pcm: &'static [f32]) {
    let pools = pools();
    let rate = NonZeroU32::new(44_100).expect("rate");
    let four = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    let five = four.clone().with_analysis_params(
        AnalysisParams::builder()
            .layout(BandLayout::Five { split_hz: 12_000.0 })
            .build(),
    );
    assert_ne!(four.fingerprint().energy(), five.fingerprint().energy());
    let mut pass = five
        .build(rate, "layout".into(), 0, AnalysisDemand::ALL)
        .expect("pass");
    pass.push(
        &chunk(&pools, &analysis_pcm[..8192], 0),
        &mut Extent::default(),
        None,
    )
    .expect("PCM");
    let progress = pass
        .progress(None, false, NonZeroU64::MIN, Some(10240))
        .expect("checkpoint");
    five.restore(&progress, NonZeroU64::MIN)
        .expect("the layout that wrote the checkpoint");
    assert!(matches!(
        four.restore(&progress, NonZeroU64::MIN),
        Err(BlobError::Fingerprint)
    ));
    let energy = progress.analysis().energy().expect("energy");
    assert_eq!((energy.bands(), energy.channels()), (5, 6));
}

#[derive(Deserialize)]
struct Corpus {
    sample_rate: u32,
    channels: u16,
    source_frames: u64,
    repetitions: u64,
    total_frames: u64,
    windows_per_step: u32,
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
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("string formatting");
    }
    out
}

#[kithara::test(native, tracing("kithara_analysis=info"))]
#[case::ambient_dub(0)]
#[case::trip_hop(1)]
#[case::downtempo(2)]
#[case::house(3)]
#[case::techno(4)]
#[case::breakbeat(5)]
fn fixed_pcm_corpus_meets_the_complete_document_budget(#[case] index: usize) {
    let corpus: Corpus =
        serde_json::from_str(include_str!("../../tests/fixtures/energy-corpus.json"))
            .expect("frozen corpus manifest");
    let case = &corpus.cases[index];
    let asset = assets::by_name(&case.asset).expect("existing rhythm source");
    assert_eq!(hex(Sha256::digest(asset.bytes()).as_ref()), case.sha256);
    let source = reference::source(&asset).expect("prepared decoded source PCM");
    assert_eq!(
        (source.sample_rate, source.channels),
        (corpus.sample_rate, corpus.channels)
    );
    assert_eq!(
        source.samples.len(),
        corpus.source_frames.to_usize().expect("frames") * usize::from(corpus.channels)
    );
    let mut hash = Sha256::new();
    for sample in &source.samples {
        hash.update(sample.to_le_bytes());
    }
    assert_eq!(hex(hash.finalize().as_ref()), case.pcm_sha256);
    assert_eq!(
        corpus.source_frames * corpus.repetitions,
        corpus.total_frames
    );
    let pools = pools();
    let rate = NonZeroU32::new(corpus.sample_rate).expect("rate");
    assert_eq!(corpus.windows_per_step, 4);
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy();
    let mut pass = builder
        .build(
            rate,
            corpus.document.token.clone().into(),
            0,
            AnalysisDemand::ALL,
        )
        .expect("energy-only pass");
    let mut extent = Extent::default();
    for repeat in 0..corpus.repetitions {
        for (block, pcm) in source
            .samples
            .chunks(4096 * usize::from(corpus.channels))
            .enumerate()
        {
            let frame_offset =
                repeat * corpus.source_frames + block.to_u64().expect("block") * 4096;
            let chunk = AudioChunk::new(
                AudioChunkInfo {
                    frames: u32::try_from(pcm.len() / usize::from(corpus.channels)).expect("chunk"),
                    frame_offset,
                    spec: AudioSpec::new(ChannelLayout::unspecified(corpus.channels), rate),
                    media_origin: Some(Duration::from_nanos(corpus.document.media_origin_ns)),
                    visible_origin: Some(Duration::ZERO),
                    ..Default::default()
                },
                sample_buffer(&pools, pcm),
            );
            pass.push(&chunk, &mut extent, None)
                .expect("unaltered repeated PCM");
        }
    }
    pass.settle();
    let snapshot = pass
        .snapshot(None, true, Some(corpus.total_frames))
        .expect("measured map");
    let map = snapshot.energy().expect("energy requested");
    assert_eq!(map.step_frames().get(), corpus.step_frames);
    assert_eq!(map.samples().len(), 938);
    assert_eq!(
        map.coverage().iter().collect::<Vec<_>>(),
        vec![&(0..corpus.total_frames)]
    );
    assert_eq!(
        snapshot.fingerprint().energy(),
        Some(corpus.document.energy_tag.as_str())
    );
    let track = TrackAnalysis::builder()
        .token(corpus.document.token.into())
        .source_sample_rate(rate)
        .extent(corpus.total_frames)
        .media_origin(Duration::from_nanos(corpus.document.media_origin_ns))
        .revision(corpus.document.revision)
        .settled(corpus.document.settled)
        .coverage(map.coverage().clone())
        .fingerprint(
            AnalysisFingerprint::builder()
                .energy(corpus.document.energy_tag.clone())
                .build(),
        )
        .energy(map.clone())
        .build();
    let mut bytes = Vec::new();
    track
        .write_to(&mut bytes)
        .expect("production binary v1 writer");
    tracing::info!(
        asset = case.asset.as_str(),
        sha256 = case.sha256.as_str(),
        bytes = bytes.len(),
        "energy corpus qualification"
    );
    assert!(bytes.len() <= 3072, "{}: {} bytes", case.asset, bytes.len());
    let restored = TrackAnalysis::try_from(bytes.as_slice()).expect("engine-free binary reader");
    assert_eq!(restored.energy(), Some(map));
    assert_eq!(restored.coverage(), track.coverage());
}
