#![cfg(all(feature = "dsp", not(target_arch = "wasm32")))]
#![forbid(unsafe_code)]

use kithara_blob::{BlobError, Reader};
use kithara_bufpool::PoolRegion;
use kithara_test_fixtures::analysis_fixtures::{
    spectrogram_click, spectrogram_octave, spectrogram_passage,
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_waveform::{
    AnalysisParams, AnalyzerError, Spectrogram, WaveformAnalyzer, WaveformResume,
};
use rangemap::RangeSet;

fn analyzer(region: &PoolRegion<TestPools>) -> WaveformAnalyzer {
    WaveformAnalyzer::new(
        44_100,
        AnalysisParams::builder().spectrogram(true).build(),
        region,
    )
    .expect("valid rate")
}

fn view(pass: &mut WaveformAnalyzer, frames: usize) -> Spectrogram {
    pass.spectrogram(1000, Some(frames as u64))
        .expect("bounded extent")
        .expect("enabled")
}

fn whole(pcm: &[f32]) -> Spectrogram {
    let region = pools();
    let mut pass = analyzer(&region);
    pass.push(&region, pcm, 1, 0).expect("finite samples");
    view(&mut pass, pcm.len())
}

#[kithara::test]
fn spectrogram_octave_peaks(spectrogram_octave: [Vec<f32>; 2]) {
    for (tone, row) in spectrogram_octave.iter().zip([33, 45]) {
        let image = whole(tone);
        assert_eq!(image.columns(), 8);
        for column in image.cells().as_chunks::<{ Spectrogram::ROWS }>().0 {
            assert_eq!(
                column
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, cell)| *cell)
                    .map(|(i, _)| i),
                Some(row)
            );
            assert_eq!(column[row], 255);
        }
    }
}

#[kithara::test]
fn spectrogram_absolute_and_progressive(spectrogram_passage: Vec<f32>) {
    let pcm = spectrogram_passage;
    let region = pools();
    let mut pass = analyzer(&region);
    let half = pcm.len() / 2;
    pass.push(&region, &pcm[..half], 1, 0).expect("quiet");
    let partial = view(&mut pass, pcm.len());
    let quiet = whole(&pcm[..half]);
    assert_eq!(
        partial.cells().split_at(quiet.cells().len()).0,
        quiet.cells()
    );
    assert!(
        partial.cells()[quiet.cells().len()..]
            .iter()
            .all(|cell| *cell == 0)
    );
    assert_eq!(quiet.cells()[45], 149);
    pass.push(&region, &pcm[half..], 1, half as u64)
        .expect("loud");
    assert!(
        view(&mut pass, pcm.len())
            .cells()
            .starts_with(quiet.cells())
    );
    assert!(
        whole(&vec![0.0; half])
            .cells()
            .iter()
            .all(|cell| *cell == 0)
    );
}

#[kithara::test]
fn spectrogram_shuffled_resume(spectrogram_passage: Vec<f32>) {
    let pcm = spectrogram_passage;
    let region = pools();
    let mut pass = analyzer(&region);
    let half = pcm.len() / 2;
    pass.push(&region, &pcm[half..], 1, half as u64)
        .expect("second half");
    let mut bytes = Vec::new();
    pass.write_resume(&mut bytes);
    let mut reader = Reader::new(&bytes);
    let record = WaveformResume::decode(&mut reader).expect("own record");
    reader.finish().expect("complete record");
    let mut restored = analyzer(&region);
    let coverage = RangeSet::from_iter(std::iter::once(half as u64..pcm.len() as u64));
    restored
        .restore(&region, record, &coverage, Some(pcm.len() as u64))
        .expect("matching coverage");
    for span in [4101..half, 0..111, 111..4101] {
        restored
            .push(&region, &pcm[span.clone()], 1, span.start as u64)
            .expect("valid range");
    }
    assert_eq!(view(&mut restored, pcm.len()), whole(&pcm));
}

#[kithara::test]
fn spectrogram_legacy_resume_version() {
    assert!(matches!(
        WaveformResume::decode(&mut Reader::new(&[0; 24])),
        Err(BlobError::Version { .. })
    ));
}

#[kithara::test]
fn spectrogram_fold_preserves_click(spectrogram_click: Vec<f32>) {
    let image = whole(&spectrogram_click);
    assert!(image.columns() <= 1000);
    let lit: Vec<_> = image
        .cells()
        .as_chunks::<{ Spectrogram::ROWS }>()
        .0
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.iter().any(|v| *v != 0).then_some(i))
        .collect();
    assert_eq!(lit, [250]);
}

#[kithara::test]
fn spectrogram_opt_in_keeps_peaks(spectrogram_octave: [Vec<f32>; 2]) {
    let region = pools();
    let mut peaks =
        WaveformAnalyzer::new(44_100, AnalysisParams::default(), &region).expect("setup");
    let mut both = analyzer(&region);
    for pass in [&mut peaks, &mut both] {
        pass.push(&region, &spectrogram_octave[0], 1, 0)
            .expect("finite samples");
    }
    assert!(peaks.spectrogram(100, None).expect("disabled").is_none());
    assert_eq!(
        peaks
            .snapshot(std::num::NonZeroU32::MIN, None)
            .expect("peaks"),
        both.snapshot(std::num::NonZeroU32::MIN, None)
            .expect("combined")
    );
    assert_eq!(
        both.spectrogram(0, None)
            .expect("zero ceiling")
            .expect("enabled")
            .columns(),
        0
    );
    let mut bytes = Vec::new();
    both.write_resume(&mut bytes);
    let record = WaveformResume::decode(&mut Reader::new(&bytes)).expect("own record");
    let coverage = RangeSet::from_iter(std::iter::once(0..24_576));
    assert!(matches!(
        peaks.restore(&region, record, &coverage, None),
        Err(BlobError::Corrupt)
    ));
}

#[kithara::test]
fn spectrogram_tail_excludes_later_samples_and_ultrasonic_rows(spectrogram_octave: [Vec<f32>; 2]) {
    let region = pools();
    let mut pass = WaveformAnalyzer::new(
        16_000,
        AnalysisParams::builder().spectrogram(true).build(),
        &region,
    )
    .expect("valid rate");
    let [tone, _] = spectrogram_octave;
    pass.push(&region, &tone[..750], 1, 0).expect("short tail");
    let first = view(&mut pass, 750);
    assert_eq!(first.columns(), 1);
    assert!(first.cells().iter().any(|cell| *cell > 0));
    for (row, cell) in first.cells().iter().enumerate() {
        if Spectrogram::row_hz(row).expect("in range") > 8000.0 {
            assert_eq!(*cell, 0);
        }
    }
    pass.push(&region, &tone[800..900], 1, 800)
        .expect("later range");
    assert_eq!(view(&mut pass, 750), first);
}

#[kithara::test]
fn spectrogram_energy_record_keeps_window_offsets() {
    let region = pools();
    let mut pass =
        WaveformAnalyzer::power_only(44_100, AnalysisParams::default(), &region).expect("setup");
    pass.push(&region, &[0.0; 4096], 1, 0).expect("one window");
    let mut bytes = Vec::new();
    pass.write_resume(&mut bytes);
    let mut reader = Reader::new(&bytes);
    assert_eq!(reader.read_u64().expect("count"), 1);
    assert_eq!(reader.read_u64().expect("index"), 0);
    assert!(!reader.read_bool().expect("power only"));
    assert_eq!(reader.read_u64().expect("partials"), 1);
    assert_eq!(reader.read_u64().expect("partial index"), 2);
}

#[kithara::test]
fn spectrogram_short_track_preserves_first_body() {
    let mut pcm = [0.0; 3500];
    pcm[1024] = 1.0;
    let image = whole(&pcm);
    assert_eq!(image.columns(), 2);
    assert!(
        image.cells()[..Spectrogram::ROWS]
            .iter()
            .any(|cell| *cell > 0)
    );
    assert!(
        image.cells()[Spectrogram::ROWS..]
            .iter()
            .all(|cell| *cell == 0)
    );
}

#[kithara::test]
fn spectrogram_fold_waits_for_every_window(spectrogram_passage: Vec<f32>) {
    let region = pools();
    let mut pass = analyzer(&region);
    let half = spectrogram_passage.len() / 2;
    let folded = |pass: &mut WaveformAnalyzer| {
        pass.spectrogram(1, Some(24_576))
            .expect("fixed extent")
            .expect("enabled")
    };
    pass.push(&region, &spectrogram_passage[..half], 1, 0)
        .expect("quiet");
    assert!(folded(&mut pass).cells().iter().all(|cell| *cell == 0));
    pass.push(&region, &spectrogram_passage[half..], 1, half as u64)
        .expect("loud");
    assert_eq!(folded(&mut pass).cells()[45], 255);
}

#[kithara::test]
fn spectrogram_sparse_ranges_survive_peak_eviction_limit() {
    let region = pools();
    let mut pass = analyzer(&region);
    let mut pcm = vec![0.0; 3072 * 257];
    pcm[1024] = 1.0;
    for at in (1024..pcm.len()).step_by(3072) {
        pass.push(&region, &pcm[at..=at], 1, at as u64)
            .expect("single frame");
    }
    let mut start = 0;
    for at in (1024..pcm.len()).step_by(3072).chain([pcm.len()]) {
        pass.push(&region, &pcm[start..at], 1, start as u64)
            .expect("gap");
        start = at + 1;
    }
    assert!(view(&mut pass, pcm.len()) == whole(&pcm));
}

#[kithara::test]
fn spectrogram_completed_window_respects_extent() {
    let region = pools();
    let mut pass = analyzer(&region);
    pass.push(&region, &[0.0; 3072], 1, 0)
        .expect("silent prefix");
    let silent = view(&mut pass, 3072);
    assert_eq!(silent.columns(), 1);
    assert!(silent.cells().iter().all(|cell| *cell == 0));
    let mut tail = [0.0; 1024];
    tail[0] = 1.0;
    pass.push(&region, &tail, 1, 3072).expect("complete window");
    assert_eq!(view(&mut pass, 3072), silent);
    assert!(
        view(&mut pass, 4096).cells()[..Spectrogram::ROWS]
            .iter()
            .any(|cell| *cell > 0)
    );
}

#[kithara::test]
fn spectrogram_clipped_windows_require_live_samples(spectrogram_octave: [Vec<f32>; 2]) {
    let region = pools();
    let mut pass = analyzer(&region);
    let [tone, _] = spectrogram_octave;
    pass.push(&region, &tone[4500..], 1, 4500).expect("suffix");
    pass.push(&region, &tone[..4500], 1, 0).expect("prefix");
    let mut bytes = Vec::new();
    pass.write_resume(&mut bytes);
    let resume = WaveformResume::decode(&mut Reader::new(&bytes)).expect("own record");
    let mut restored = analyzer(&region);
    let coverage = RangeSet::from_iter(std::iter::once(0..tone.len() as u64));
    restored
        .restore(&region, resume, &coverage, Some(tone.len() as u64))
        .expect("matching coverage");
    for extent in [1800, 3072, 3500, 5050, 6500, 12000] {
        let expected = whole(&tone[..extent]);
        assert!(expected.cells().iter().any(|cell| *cell > 0));
        assert_eq!(view(&mut pass, extent), expected);
        assert_eq!(
            restored.spectrogram(1000, Some(extent as u64)),
            Err(AnalyzerError::ClippedResume)
        );
    }
    assert_eq!(view(&mut restored, tone.len()), whole(&tone));
}

#[kithara::test]
fn spectrogram_checkpoint_preserves_shared_stereo_frames(spectrogram_octave: [Vec<f32>; 2]) {
    let region = pools();
    let mut pass = analyzer(&region);
    let [left, right] = spectrogram_octave;
    let pcm: Vec<_> = left
        .into_iter()
        .zip(right)
        .flat_map(|(l, r)| [l, r])
        .collect();
    let mut coverage = RangeSet::new();
    for span in [3100..3600, 2112..2200, 150..400] {
        pass.push(
            &region,
            &pcm[2 * span.start..2 * span.end],
            2,
            span.start as u64,
        )
        .unwrap();
        coverage.insert(span.start as u64..span.end as u64);
    }
    let mut bytes = Vec::new();
    pass.write_resume(&mut bytes);
    let mut restored = analyzer(&region);
    let record = WaveformResume::decode(&mut Reader::new(&bytes)).unwrap();
    let extent = pcm.len() as u64 / 2;
    restored
        .restore(&region, record, &coverage, Some(extent))
        .unwrap();
    for span in coverage.gaps(&(0..extent)) {
        let start = usize::try_from(span.start).unwrap();
        let end = usize::try_from(span.end).unwrap();
        restored
            .push(&region, &pcm[2 * start..2 * end], 2, span.start)
            .unwrap();
    }
    let mut uninterrupted = analyzer(&region);
    uninterrupted.push(&region, &pcm, 2, 0).unwrap();
    let fold = std::num::NonZeroU32::MIN;
    assert_eq!(
        restored.snapshot(fold, Some(extent)).unwrap(),
        uninterrupted.snapshot(fold, Some(extent)).unwrap()
    );
    assert_eq!(
        view(&mut restored, pcm.len() / 2),
        view(&mut uninterrupted, pcm.len() / 2)
    );
}
