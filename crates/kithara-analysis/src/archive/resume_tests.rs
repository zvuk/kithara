use std::num::{NonZeroU32, NonZeroU64};

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_fixtures::analysis_beat_fixtures::archive_tone;
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools, sample_buffer},
    kithara,
};

use super::{AnalysisFile, AnalysisFileSpec, AnalysisFileUpdate};
use crate::{
    AnalysisProgress, AnalyzerBuilder, BeatAnalysisConfig,
    analyzer::{AnalysisDemand, Detector, Extent, Ingest, TrackAnalyzers},
    beat::GridParams,
    consts,
    tests::fixtures::beat_detector,
};

fn configured(pools: Pools) -> (AnalyzerBuilder<NoResamplerBackend, TestPools>, Detector) {
    let config = BeatAnalysisConfig::builder()
        .resampler_backend(NoResamplerBackend)
        .target_rate(rate().get())
        .build();
    let mut builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools)
        .with_waveform(NonZeroU32::MIN)
        .with_beat_config(config)
        .with_beat_detector(beat_detector(), GridParams::default());
    let detector = builder
        .take_detector()
        .expect("the fixture detector builds")
        .expect("fixture detector is configured");
    (builder, detector)
}

fn rate() -> NonZeroU32 {
    const SAMPLE_RATE: u32 = 64;

    NonZeroU32::new(SAMPLE_RATE).expect("fixture sample rate is non-zero")
}

fn chunk_frames() -> NonZeroU64 {
    NonZeroU64::new(consts::RESUME_TESTS_CHUNK_FRAMES).expect("fixture chunk is non-zero")
}

fn decoded(pools: &Pools, at: u64, pcm: &[f32]) -> AudioChunk {
    const CHANNELS: u16 = 2;

    let start = usize::try_from(at).expect("fixture frame fits usize") * usize::from(CHANNELS);
    let count = usize::try_from(consts::RESUME_TESTS_CHUNK_FRAMES)
        .expect("fixture length fits usize")
        * usize::from(CHANNELS);
    let samples = &pcm[start..start + count];
    AudioChunk::new(
        AudioChunkInfo {
            spec: AudioSpec {
                layout: ChannelLayout::STEREO,
                sample_rate: rate(),
            },
            frames: u32::try_from(consts::RESUME_TESTS_CHUNK_FRAMES).unwrap_or(0),
            frame_offset: at,
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        },
        sample_buffer(pools, samples),
    )
}

fn fold(
    pools: &Pools,
    analyzers: &mut TrackAnalyzers<NoResamplerBackend, TestPools>,
    detector: &mut Detector,
    at: u64,
    pcm: &[f32],
) {
    assert_eq!(
        analyzers
            .push(
                &decoded(pools, at, pcm),
                &mut Extent::default(),
                Some(detector)
            )
            .expect("key estimation succeeds"),
        Ingest::Accepted,
        "a missing fixed chunk is folded once"
    );
}

fn persist(progress: &AnalysisProgress) -> Vec<u8> {
    let spec = AnalysisFileSpec::new(
        progress.analysis().source_sample_rate(),
        progress.analysis().extent().expect("planned extent"),
        chunk_frames(),
        progress.analysis().fingerprint().clone(),
    )
    .expect("fixture spec is valid");
    let update = AnalysisFile::create(&spec, progress).expect("checkpoint is persisted");
    apply(&update)
}

fn apply(update: &AnalysisFileUpdate) -> Vec<u8> {
    let mut bytes = update
        .initial_bytes()
        .expect("create has a fixed prefix")
        .to_vec();
    let payload = update.payload();
    let start = usize::try_from(payload.offset()).expect("fixture offset fits");
    let end = start + payload.bytes().len();
    bytes.resize(end, 0);
    bytes[start..end].copy_from_slice(payload.bytes());
    for patch in update.patches() {
        let start = usize::try_from(patch.offset()).expect("fixture offset fits");
        let end = start + patch.bytes().len();
        bytes[start..end].copy_from_slice(patch.bytes());
    }
    bytes.truncate(usize::try_from(update.final_len()).expect("fixture length fits"));
    bytes
}

fn finish(
    analyzers: &mut TrackAnalyzers<NoResamplerBackend, TestPools>,
    detector: &mut Detector,
) -> crate::TrackAnalysis {
    analyzers
        .snapshot(Some(detector), true, Some(consts::RESUME_TESTS_EXTENT))
        .expect("key estimation succeeds")
}

#[kithara::test(native)]
fn archived_partial_resumes_without_decoding_completed_chunks(archive_tone: Vec<f32>) {
    let pools = pools();
    let seed = [0, 2 * consts::RESUME_TESTS_CHUNK_FRAMES];
    let (builder, mut detector) = configured(pools.clone());
    let mut partial = builder
        .build(rate(), "resume-track".into(), 0, AnalysisDemand::ALL)
        .expect("analysis buffers fit the test region");
    for at in seed {
        fold(&pools, &mut partial, &mut detector, at, &archive_tone);
    }
    let progress = partial
        .progress(
            Some(&mut detector),
            false,
            chunk_frames(),
            Some(consts::RESUME_TESTS_EXTENT),
        )
        .expect("key estimation succeeds");
    let partial_revision = progress.analysis().revision();

    let bytes = persist(&progress);
    let file = AnalysisFile::parse(&bytes, progress.analysis().fingerprint())
        .expect("checkpoint and completion index validate together");
    assert_eq!(
        file.latest()
            .analysis()
            .coverage()
            .iter()
            .map(|range| range.start)
            .collect::<Vec<_>>(),
        seed
    );

    let progress = file.into();
    let (builder, mut detector) = configured(pools.clone());
    let mut resumed = builder
        .restore(&progress, chunk_frames())
        .expect("active analyzer config restores the opaque state");
    let requested: Vec<u64> = resumed
        .coverage()
        .gaps(&(0..consts::RESUME_TESTS_EXTENT))
        .map(|range| range.start)
        .collect();
    assert_eq!(
        requested,
        [
            consts::RESUME_TESTS_CHUNK_FRAMES,
            3 * consts::RESUME_TESTS_CHUNK_FRAMES
        ]
    );
    assert!(
        requested.iter().all(|at| !seed.contains(at)),
        "completed fixed chunks are never requested again"
    );
    for at in &requested {
        fold(&pools, &mut resumed, &mut detector, *at, &archive_tone);
    }
    let resumed = finish(&mut resumed, &mut detector);

    let (builder, mut detector) = configured(pools.clone());
    let mut uninterrupted = builder
        .build(rate(), "resume-track".into(), 0, AnalysisDemand::ALL)
        .expect("analysis buffers fit the test region");
    for at in seed.into_iter().chain(requested) {
        fold(&pools, &mut uninterrupted, &mut detector, at, &archive_tone);
    }
    let uninterrupted = finish(&mut uninterrupted, &mut detector);

    assert!(resumed.revision() > partial_revision);
    assert_eq!(
        resumed.waveform().expect("resumed waveform"),
        uninterrupted.waveform().expect("uninterrupted waveform")
    );
    let resumed_snapshot = resumed.beat().expect("resumed beat");
    let uninterrupted_snapshot = uninterrupted.beat().expect("uninterrupted beat");
    let resumed_beat = resumed_snapshot.artifact();
    let uninterrupted_beat = uninterrupted_snapshot.artifact();
    assert_eq!(resumed_beat.beats(), uninterrupted_beat.beats());
    assert_eq!(
        resumed_beat.beat_confidence(),
        uninterrupted_beat.beat_confidence()
    );
    assert_eq!(resumed_beat.downbeats(), uninterrupted_beat.downbeats());
    assert_eq!(
        resumed_beat.downbeat_confidence(),
        uninterrupted_beat.downbeat_confidence()
    );
    assert_eq!(resumed.grid(), uninterrupted.grid());
    assert_eq!(
        resumed_snapshot.evidence(),
        uninterrupted_snapshot.evidence()
    );
    assert_eq!(
        resumed_snapshot.observations(),
        uninterrupted_snapshot.observations()
    );
}

fn obs_of(t: &crate::TrackAnalysis) -> &crate::PercussionObservations {
    t.beat()
        .and_then(crate::BeatSnapshot::observations)
        .expect("obs")
}

#[kithara::test(native)]
fn percussion_resume_matches_uninterrupted_at_48khz() {
    use num_traits::ToPrimitive;
    let c = 48_000_u64;
    let sr = NonZeroU32::new(48_000).expect("rate");
    let cf = NonZeroU64::new(c).expect("chunk");
    let extent = 4 * c;
    let mut pcm = vec![0.0_f32; usize::try_from(extent).expect("extent") * 2];
    for beat in 0..7_usize {
        for i in 0..4_800_usize {
            let idx = (24_000 + beat * 24_000 + i) * 2;
            let t = i.to_f64().unwrap_or(0.0) / 48_000.0;
            let s = (0.7 * (std::f64::consts::TAU * 75.0 * t).sin() * (-t * 25.0).exp()
                + 0.35 * (std::f64::consts::TAU * 2_200.0 * t).sin() * (-t * 280.0).exp())
            .to_f32()
            .unwrap_or(0.0);
            (pcm[idx], pcm[idx + 1]) = (pcm[idx] + s, pcm[idx + 1] + s);
        }
    }
    let pools = pools();
    let spec = AudioSpec {
        layout: ChannelLayout::STEREO,
        sample_rate: sr,
    };
    let open = |file: Option<AnalysisFile>, offsets: &[u64]| {
        let mut b =
            AnalyzerBuilder::<kithara_resampler::rubato::RubatoBackend, _>::new(pools.clone())
                .with_waveform(NonZeroU32::MIN)
                .with_beat_detector(beat_detector(), GridParams::default());
        let mut det = b.take_detector().expect("the fixture detector builds");
        let mut pass = file.map_or_else(
            || {
                b.build(sr, "perc-resume".into(), 0, AnalysisDemand::ALL)
                    .expect("build")
            },
            |f| b.restore(&f.into(), cf).expect("restore"),
        );
        for &at in offsets {
            let (from, len) = (
                usize::try_from(at).expect("at") * 2,
                usize::try_from(c).expect("len") * 2,
            );
            let info = AudioChunkInfo {
                spec,
                frames: 48_000,
                frame_offset: at,
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            };
            let ch = AudioChunk::new(info, sample_buffer(&pools, &pcm[from..from + len]));
            pass.push(&ch, &mut Extent::default(), det.as_mut())
                .expect("push");
        }
        (pass, det)
    };
    let (mut partial, mut det) = open(None, &[0, 2 * c]);
    let prog = partial
        .progress(det.as_mut(), false, cf, Some(extent))
        .expect("progress");
    let fp = prog.analysis().fingerprint().clone();
    let fspec = AnalysisFileSpec::new(sr, extent, cf, fp.clone()).expect("spec");
    let bytes = apply(&AnalysisFile::create(&fspec, &prog).expect("ck"));
    let file = AnalysisFile::parse(&bytes, &fp).expect("parse");
    let (mut resumed, mut rdet) = open(Some(file), &[c, 3 * c]);
    let (mut full, mut fdet) = open(None, &[0, c, 2 * c, 3 * c]);
    let got = resumed
        .snapshot(rdet.as_mut(), true, Some(extent))
        .expect("snap");
    let want = full
        .snapshot(fdet.as_mut(), true, Some(extent))
        .expect("snap");
    let (obs, wobs) = (obs_of(&got), obs_of(&want));
    assert!(obs.is_available() && !obs.is_empty() && obs == wobs && got.grid() == want.grid());
}

#[kithara::test(native)]
fn unsupported_rate_resume_preserves_observed_extent_across_earlier_gaps() {
    let (pools, c, extent) = (
        pools(),
        consts::RESUME_TESTS_CHUNK_FRAMES,
        consts::RESUME_TESTS_EXTENT,
    );
    let pcm = vec![0.0_f32; usize::try_from(extent).expect("extent") * 2];
    let (builder, mut det) = configured(pools.clone());
    let mut partial = builder
        .build(rate(), "unsupported-ext".into(), 0, AnalysisDemand::ALL)
        .expect("build");
    for at in [0, 3 * c] {
        fold(&pools, &mut partial, &mut det, at, &pcm);
    }
    let prog = partial
        .progress(Some(&mut det), false, chunk_frames(), Some(extent))
        .expect("progress");
    let file = AnalysisFile::parse(&persist(&prog), prog.analysis().fingerprint()).expect("parse");
    let (builder, mut det) = configured(pools.clone());
    let mut resumed = builder
        .restore(&file.into(), chunk_frames())
        .expect("restore");
    for at in [c, 2 * c] {
        fold(&pools, &mut resumed, &mut det, at, &pcm);
    }
    let got = finish(&mut resumed, &mut det);
    let obs = obs_of(&got);
    assert!(!obs.is_available() && obs.observed_frames() == extent);
}

#[kithara::test(native, timeout(Long))]
#[case::contiguous(48_000, 1, 1, 1, false)]
#[case::sparse(7_680, 2, 999, 12, false)]
#[case::overlapping(1_920, 2, 2_500, 15, false)]
#[case::stereo_sparse(7_680, 2, 999, 22, true)]
#[case::stereo_overlapping(1_920, 2, 2_500, 30, true)]
fn spectrogram_archive_resumes_at_eighty_seconds(
    #[case] frames: u32,
    #[case] stride: u64,
    #[case] partials: u64,
    #[case] limit_mib: usize,
    #[case] stereo: bool,
) {
    use kithara_waveform::AnalysisParams;

    let region = pools();
    let sr = NonZeroU32::new(48_000).unwrap();
    let chunk = NonZeroU64::new(u64::from(frames)).unwrap();
    let extent = 160 * u64::from(sr.get());
    let half = extent / chunk / 2;
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(region.clone())
        .with_waveform(NonZeroU32::MIN)
        .with_analysis_params(AnalysisParams::builder().spectrogram(true).build());
    let mut pass = builder
        .build(sr, "spectrogram".into(), 0, AnalysisDemand::ALL)
        .unwrap();
    let mut pcm = vec![0.0; usize::try_from(frames).unwrap()];
    for sample in pcm.iter_mut().step_by(97) {
        *sample = 0.75;
    }
    let layout = if stereo {
        pcm = [0.75, 0.25].repeat(pcm.len());
        ChannelLayout::STEREO
    } else {
        ChannelLayout::MONO
    };
    let push = |pass: &mut TrackAnalyzers<NoResamplerBackend, TestPools>, index: u64| {
        let info = AudioChunkInfo {
            spec: AudioSpec {
                layout,
                sample_rate: sr,
            },
            frames,
            frame_offset: index * chunk.get(),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        };
        let audio = AudioChunk::new(info, sample_buffer(&region, &pcm));
        assert_eq!(
            pass.push(&audio, &mut Extent::default(), None).unwrap(),
            Ingest::Accepted
        );
    };
    let fp = builder.fingerprint();
    let spec = AnalysisFileSpec::new(sr, extent, chunk, fp.clone()).unwrap();
    let checkpoint = |pass: &mut TrackAnalyzers<NoResamplerBackend, TestPools>| {
        pass.progress(None, false, chunk, Some(extent)).unwrap()
    };
    push(&mut pass, 0);
    let mut bytes = apply(&AnalysisFile::create(&spec, &checkpoint(&mut pass)).unwrap());
    let file = AnalysisFile::parse(&bytes, &fp).unwrap();
    for index in 1..half {
        push(&mut pass, index * stride);
    }
    let progress = checkpoint(&mut pass);
    let create = AnalysisFile::create(&spec, &progress);
    let update = file.update(&progress);
    assert!(
        create.is_ok() && update.is_ok(),
        "create {:?}, update {:?}",
        create.as_ref().err(),
        update.as_ref().err()
    );
    super::tests::apply(&mut bytes, &update.unwrap());
    assert!(bytes == apply(&create.unwrap()));
    let file = AnalysisFile::parse(&bytes, &fp).unwrap();
    let saved = checkpoint_body(file.latest());
    assert!(saved.len() < limit_mib * 1024 * 1024, "{}", saved.len());
    let mut reader = crate::blob::Reader::new(&saved);
    assert_eq!(reader.read_u64().unwrap(), chunk.get());
    let mut waveform = crate::blob::Reader::new(reader.read_section().unwrap());
    for _ in 0..waveform.read_u64().unwrap() {
        waveform.read_u64().unwrap();
        assert!(waveform.read_bool().unwrap());
        waveform.read_slice(48 * 8).unwrap();
    }
    assert_eq!(waveform.read_u64().unwrap(), partials);
    let mut resumed = builder.restore(file.latest(), chunk).unwrap();
    for index in 0..half {
        let next = if stride == 1 {
            half + index
        } else {
            index * stride + 1
        };
        push(&mut pass, next);
        push(&mut resumed, next);
    }
    let expected = checkpoint(&mut pass);
    let actual = checkpoint(&mut resumed);
    assert_eq!(actual.analysis().waveform(), expected.analysis().waveform());
    assert!(checkpoint_body(&actual) == checkpoint_body(&expected));
}

fn checkpoint_body(progress: &AnalysisProgress) -> Vec<u8> {
    let mut frame = Vec::new();
    progress
        .resume()
        .expect("unsettled")
        .write_to(&mut frame)
        .expect("checkpoint");
    if frame.starts_with(b"KAS\0") {
        let mut reader = crate::blob::Reader::new(&frame);
        reader.read_header(*b"KAS\0", 0).expect("container");
        let total = reader.read_len().expect("record length");
        let first =
            crate::blob::frame::read_frame(reader.read_section().expect("first page"), *b"KAR\0")
                .expect("frame");
        assert_eq!(first.len(), 8 * 1024 * 1024);
        let mut decoded = first.len();
        while reader.remaining() != 0 {
            let page = reader.read_section().expect("raw page");
            assert!(page.len() <= first.len());
            decoded += page.len();
        }
        assert_eq!(decoded, total);
    }
    crate::blob::checkpoint::read(&frame).expect("valid checkpoint")
}
