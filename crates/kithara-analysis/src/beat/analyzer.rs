use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    ops::Range,
};

use kithara_beat::{BeatDetector, BeatMark, RawBeats};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_config::Config;
use kithara_dsp::downmix;
use kithara_resampler::ResamplerBackend;
use num_traits::cast::ToPrimitive;
use rangemap::RangeSet;

use super::{
    detector::BeatPassError,
    grid::{GridBuffers, GridParams, build_grid_with},
    percussion::PercussionKernel,
    runs::Runs,
};
use crate::{
    BeatArtifact, BlobError, PercussionObservations,
    blob::Writer,
    config::BeatAnalysisConfig,
    progress::{BeatMarkResume, BeatResume, RawBeatsResume},
    slots::{Intake, Opens},
};

#[derive(Clone, Copy)]
struct WindowMeta {
    full: bool,
    keep_seconds: f32,
    offset_seconds: f32,
    index: usize,
}

pub(crate) struct DetectRequest {
    input: SampleBuffer,
    window: WindowMeta,
}

pub(crate) struct DetectOutput {
    result: Result<RawBeats, BeatPassError>,
    window: WindowMeta,
}

impl DetectRequest {
    pub(crate) fn detect(self, detector: &dyn BeatDetector) -> DetectOutput {
        DetectOutput {
            result: detector.detect(&self.input).map_err(Into::into),
            window: self.window,
        }
    }
}

#[derive(Config)]
#[config(construction)]
pub(crate) struct BeatPassConfig<B, S>
where
    B: ResamplerBackend,
{
    #[config(skip = "transferred to the beat analyzer")]
    resampler: BeatAnalysisConfig<B>,
    #[config(skip = "transferred to the beat analyzer", builder(default))]
    params: GridParams,
    #[config(skip = "transferred to the beat analyzer")]
    pools: PoolRegion<S>,
    #[config(value)]
    source_rate: u32,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct BeatAnalyzer<B>
where
    B: ResamplerBackend,
{
    windows: BTreeMap<usize, RawBeats>,
    origin: Option<u64>,
    short: BTreeSet<usize>,
    grid: GridBuffers,
    params: GridParams,
    failure: Option<BeatPassError>,
    runs: Runs<B>,
    percussion: PercussionKernel,
    downmix: SampleBuffer,
    source_rate: u32,
    hop_frames: usize,
    min_frames: usize,
    ready_frames: usize,
    window_frames: usize,
}

impl<B> BeatAnalyzer<B>
where
    B: ResamplerBackend,
{
    #[must_use]
    pub(crate) fn new<S>(config: BeatPassConfig<B, S>) -> Self
    where
        S: HasPool<f32>,
    {
        const BUDGET_RUNS: usize = 4;

        let BeatPassConfig {
            source_rate,
            params,
            resampler: config,
            pools,
        } = config;

        let detector_rate = config.target_rate().max(1);
        let window_frames =
            frames_for_seconds(detector_rate, config.detector_window_seconds().max(1));
        let overlap_seconds = config
            .detector_overlap_seconds()
            .min(config.detector_window_seconds().saturating_sub(1));
        let overlap_frames = frames_for_seconds(detector_rate, overlap_seconds);
        let ready_frames = window_frames.saturating_add(overlap_frames);
        let hop_frames = window_frames.saturating_sub(overlap_frames).max(1);
        let budget = hop_frames
            .saturating_add(ready_frames)
            .saturating_mul(BUDGET_RUNS.saturating_add(1));

        let (percussion, failure) = match PercussionKernel::new(source_rate, &pools) {
            Ok(kernel) => (kernel, None),
            Err(error) => (PercussionKernel::unavailable(), Some(error)),
        };

        Self {
            params,
            hop_frames,
            min_frames: frames_for_seconds(detector_rate, config.detector_min_window_seconds())
                .min(window_frames)
                .max(1),
            ready_frames,
            window_frames,
            runs: Runs::new(config, source_rate, budget, BUDGET_RUNS),
            percussion,
            windows: BTreeMap::new(),
            origin: None,
            short: BTreeSet::new(),
            failure,
            downmix: pools.get::<f32>(),
            grid: GridBuffers::new(&pools),
            source_rate,
        }
    }

    pub(crate) fn apply_detection(&mut self, output: DetectOutput) {
        match output.result {
            Ok(raw) => self.apply_raw(output.window, raw),
            Err(error) => self.failure = Some(error),
        }
    }

    fn apply_raw(&mut self, window: WindowMeta, raw: RawBeats) {
        self.windows.insert(
            window.index,
            RawBeats::new(
                window_marks(raw.beats, window.offset_seconds, window.keep_seconds),
                window_marks(raw.downbeats, window.offset_seconds, window.keep_seconds),
            ),
        );
        if window.full {
            self.short.remove(&window.index);
        } else {
            self.short.insert(window.index);
        }
        self.release_detected();
    }

    fn build_artifact(
        &mut self,
        ending: bool,
    ) -> Result<(BeatArtifact, PercussionObservations), BeatPassError> {
        if let Some(error) = self.failure.take() {
            return Err(error);
        }

        let mut raw = RawBeats::new(Vec::new(), Vec::new());
        for window in self.windows.values() {
            raw.beats.extend_from_slice(&window.beats);
            raw.downbeats.extend_from_slice(&window.downbeats);
        }
        normalize_marks(&mut raw.beats);
        normalize_marks(&mut raw.downbeats);

        let artifact = build_grid_with(&raw, self.source_rate, &self.params, &mut self.grid)?;
        let observations = self.percussion.snapshot(ending);
        Ok((artifact, observations))
    }

    fn detect<S>(
        &mut self,
        pools: &PoolRegion<S>,
        detector: &dyn BeatDetector,
        trailing: bool,
    ) -> Result<(), BeatPassError>
    where
        S: HasPool<f32>,
    {
        while let Some(request) = self.prepare_detection(pools, trailing) {
            let DetectOutput { result, window } = request.detect(detector);
            let raw = result?;
            self.apply_raw(window, raw);
        }
        Ok(())
    }

    pub(crate) fn failure(&self) -> Option<&BeatPassError> {
        self.failure.as_ref()
    }

    pub(crate) fn observe_origin(&mut self, origin: u64) -> bool {
        if self.origin.is_some_and(|known| known != origin) {
            return false;
        }
        self.origin = Some(origin);
        true
    }

    pub(crate) fn prepare_detection<S>(
        &mut self,
        pools: &PoolRegion<S>,
        trailing: bool,
    ) -> Option<DetectRequest>
    where
        S: HasPool<f32>,
    {
        if self.failure.is_some() {
            return None;
        }
        if trailing && let Err(error) = self.runs.flush() {
            self.failure = Some(error);
            return None;
        }
        let rate = self.runs.target_rate().to_f32().unwrap_or(1.0);

        for (start, mono) in self.runs.spans() {
            let Some((range, window)) = self.select_span_window(start, mono.len(), trailing, rate)
            else {
                continue;
            };
            let input = mono.get(range)?;
            let mut owned = match pools.get_with_len::<f32>(input.len()) {
                Ok(owned) => owned,
                Err(error) => {
                    self.failure = Some(error.into());
                    return None;
                }
            };
            owned.copy_from_slice(input);
            return Some(DetectRequest {
                input: owned,
                window,
            });
        }
        None
    }

    pub(crate) fn push_interleaved<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        channels: usize,
        at: u64,
        opens: Opens,
        detector: &dyn BeatDetector,
    ) -> bool
    where
        S: HasPool<f32>,
    {
        let took = self.push_interleaved_deferred(pools, pcm, channels, at, opens);
        if self.failure.is_none() {
            self.failure = self.detect(pools, detector, false).err();
        }
        took
    }

    pub(crate) fn push_interleaved_deferred<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        channels: usize,
        at: u64,
        opens: Opens,
    ) -> bool
    where
        S: HasPool<f32>,
    {
        let Some(channels) = NonZeroUsize::new(channels) else {
            return false;
        };
        if self.failure.is_some() {
            return false;
        }
        let frames = pcm.len() / channels;
        if frames == 0 {
            return false;
        }

        let ch = channels.get();
        if let Err(error) = self.percussion.check_channels(channels) {
            self.failure = Some(error);
            return false;
        }
        if let Err(error) = self.downmix.ensure_len(frames) {
            self.failure = Some(error.into());
            return false;
        }
        let written = downmix(pcm, channels, &mut self.downmix);
        self.downmix.truncate(written);
        let percussion = &mut self.percussion;
        match self.runs.push(pools, &self.downmix, at, opens, |piece| {
            let rel_start = usize::try_from(piece.start.saturating_sub(at))
                .ok()
                .and_then(|s| s.checked_mul(ch))
                .ok_or_else(|| BeatPassError::Resample {
                    reason: "percussion slice offset overflow".into(),
                })?;
            let rel_end = usize::try_from(piece.end.saturating_sub(at))
                .ok()
                .and_then(|e| e.checked_mul(ch))
                .ok_or_else(|| BeatPassError::Resample {
                    reason: "percussion slice end overflow".into(),
                })?;
            let slice = pcm
                .get(rel_start..rel_end)
                .ok_or_else(|| BeatPassError::Resample {
                    reason: "percussion slice out of bounds".into(),
                })?;
            percussion.push(slice, channels, piece.start)
        }) {
            Ok(took) => took,
            Err(error) => {
                self.failure = Some(error);
                false
            }
        }
    }
}

impl<B> BeatAnalyzer<B>
where
    B: ResamplerBackend,
{
    fn release_detected(&mut self) {
        let (windows, short, hop) = (&self.windows, &self.short, self.hop_frames);
        let origin = self.origin.map(|at| self.runs.offset_in_run(0, at));
        self.runs.release(|base| {
            let first = if origin == Some(base) {
                base / hop
            } else {
                base.div_ceil(hop)
            };
            let mut index = first;
            while windows.contains_key(&index) && !short.contains(&index) {
                index = index.saturating_add(1);
            }
            if index == first {
                base
            } else {
                index.saturating_mul(hop)
            }
        });
    }

    pub(crate) fn restore<S>(
        &mut self,
        pools: &PoolRegion<S>,
        resume: BeatResume,
    ) -> Result<(), BlobError>
    where
        S: HasPool<f32>,
    {
        let BeatResume {
            runs,
            taken,
            windows,
            short,
            origin,
            percussion,
        } = resume;
        self.runs.restore(pools, runs, taken)?;
        self.percussion.restore(percussion, self.runs.taken())?;
        self.origin = origin;
        self.windows = windows
            .into_iter()
            .map(|(index, raw)| (index, raw_beats(raw)))
            .collect();
        self.short = short;
        if self
            .short
            .iter()
            .any(|index| !self.windows.contains_key(index))
        {
            return Err(BlobError::Corrupt);
        }
        self.failure = None;
        Ok(())
    }

    fn select_span_window(
        &self,
        start: u64,
        frames: usize,
        trailing: bool,
        rate: f32,
    ) -> Option<(Range<usize>, WindowMeta)> {
        let base = self.runs.offset_in_run(0, start);
        let mut index = self.window_index(start, base);
        loop {
            let span = index.saturating_mul(self.hop_frames);
            let offset = span.saturating_sub(base);
            let Some(available) = frames.checked_sub(offset).filter(|left| *left > 0) else {
                break;
            };

            let full = available >= self.ready_frames;
            if !full && !trailing && available < self.min_frames {
                break;
            }
            let known = self.windows.contains_key(&index);
            if !known || (full && self.short.contains(&index)) {
                let end = if full {
                    offset.saturating_add(self.window_frames)
                } else {
                    frames
                };
                let keep = if full {
                    self.hop_frames.saturating_sub(base.saturating_sub(span))
                } else {
                    available
                };
                let offset_seconds = self.window_offset(start, base, span, rate);
                return Some((
                    offset..end,
                    WindowMeta {
                        full,
                        index,
                        keep_seconds: keep.to_f32().unwrap_or(f32::MAX) / rate,
                        offset_seconds,
                    },
                ));
            }
            if !full {
                break;
            }
            index = index.saturating_add(1);
        }
        None
    }

    pub(crate) fn snapshot<S>(
        &mut self,
        pools: &PoolRegion<S>,
        detector: &dyn BeatDetector,
        ending: bool,
    ) -> Result<(BeatArtifact, PercussionObservations), BeatPassError>
    where
        S: HasPool<f32>,
    {
        if ending {
            self.runs.flush()?;
        }
        self.detect(pools, detector, ending)?;

        self.build_artifact(ending)
    }

    pub(crate) fn snapshot_deferred(
        &mut self,
        ending: bool,
    ) -> Result<(BeatArtifact, PercussionObservations), BeatPassError> {
        if ending {
            self.runs.flush()?;
        }
        self.build_artifact(ending)
    }

    pub(crate) fn unanalysed(&self, extent: Option<u64>) -> Vec<Range<u64>> {
        extent.map_or_else(Vec::new, |extent| {
            self.runs.taken().gaps(&(0..extent)).collect()
        })
    }

    fn window_index(&self, start: u64, base: usize) -> usize {
        if self.origin == Some(start) {
            base / self.hop_frames
        } else {
            base.div_ceil(self.hop_frames)
        }
    }

    fn window_offset(&self, start: u64, base: usize, span: usize, rate: f32) -> f32 {
        if span < base {
            start.to_f32().unwrap_or(f32::MAX) / self.source_rate.to_f32().unwrap_or(1.0)
        } else {
            span.to_f32().unwrap_or(f32::MAX) / rate
        }
    }

    pub(crate) fn write_resume(&mut self, out: &mut Vec<u8>) {
        let mut writer = Writer::new(out);
        writer.write_bool(self.origin.is_some());
        if let Some(origin) = self.origin {
            writer.write_u64(origin);
        }
        self.runs.write_resume(&mut writer);
        writer.write_len(self.windows.len());
        for (index, raw) in &self.windows {
            writer.write_u64(u64::try_from(*index).unwrap_or(u64::MAX));
            write_marks(&mut writer, &raw.beats);
            write_marks(&mut writer, &raw.downbeats);
        }
        writer.write_len(self.short.len());
        for index in &self.short {
            writer.write_u64(u64::try_from(*index).unwrap_or(u64::MAX));
        }
        let percussion = self.percussion.write_resume();
        writer.write_bool(percussion.is_some());
        if let Some(percussion) = percussion {
            percussion.encode(&mut writer);
        }
    }

    delegate::delegate! {
        to self.runs {
            pub(crate) fn intake(&self) -> Intake;
            #[call(taken)]
            pub(crate) fn coverage(&self) -> &RangeSet<u64>;
            #[cfg(test)]
            #[call(held)]
            pub(crate) fn held_frames(&self) -> usize;
        }
    }
}

fn window_marks(marks: Vec<BeatMark>, offset: f32, keep_until: f32) -> Vec<BeatMark> {
    marks
        .into_iter()
        .filter(|mark| mark.at.is_finite() && mark.at >= 0.0 && mark.at < keep_until)
        .map(|mark| BeatMark::new(offset + mark.at, mark.confidence))
        .collect()
}

fn write_marks(writer: &mut Writer<'_>, marks: &[BeatMark]) {
    writer.write_len(marks.len());
    for mark in marks {
        writer.write_f32(mark.at);
        writer.write_f32(mark.confidence);
    }
}

fn raw_beats(raw: RawBeatsResume) -> RawBeats {
    RawBeats::new(
        raw.beats.into_iter().map(beat_mark).collect(),
        raw.downbeats.into_iter().map(beat_mark).collect(),
    )
}

const fn beat_mark(mark: BeatMarkResume) -> BeatMark {
    BeatMark::new(mark.at, mark.confidence)
}

fn frames_for_seconds(sample_rate: u32, seconds: u32) -> usize {
    usize::try_from(u64::from(sample_rate) * u64::from(seconds)).unwrap_or(usize::MAX)
}

fn normalize_marks(marks: &mut Vec<BeatMark>) {
    marks.retain(|mark| mark.at.is_finite() && mark.at >= 0.0);
    marks.sort_by(|a, b| a.at.total_cmp(&b.at));
    marks.dedup_by(|dropped, kept| {
        if dropped.at != kept.at {
            return false;
        }
        kept.confidence = kept.confidence.max(dropped.confidence);
        true
    });
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_beat::{
        BeatDetectError, BeatDetector, BeatDetectorMock, BeatMark, RawBeats, SpectralBeats, Tempo,
    };
    use kithara_platform::sync::{Arc, Mutex};
    use kithara_resampler::rubato::RubatoBackend;
    use kithara_signal::FrameSpan;
    use kithara_test_fixtures::{
        analysis_beat_fixtures::{
            cancelling, quarter_4096, quarter_10000, quarter_44100, quarter_88200, quarter_132300,
            quarter_176400, quarter_529200, quarter_2646000, sine_220, sine_440, step, tenth_4096,
            tenth_816000,
        },
        unit_fixtures::clicks_120_20s,
    };
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };
    use num_traits::cast::{AsPrimitive, ToPrimitive};
    use unimock::{MockFn, Unimock, matching};

    use super::{
        super::detector::BeatPassError, BeatAnalyzer, Opens, normalize_marks, window_marks,
    };
    use crate::{BeatAnalysisConfig, beat::BeatPassConfig, consts};

    #[kithara::test(native)]
    fn a_block_boundary_moves_a_mark_without_touching_its_confidence() {
        let marks = vec![BeatMark::new(0.25, 0.9), BeatMark::new(0.75, 0.1)];

        let moved = window_marks(marks, 10.0, 1.0);

        assert_eq!(
            moved.iter().map(|mark| mark.at).collect::<Vec<_>>(),
            vec![10.25, 10.75],
            "positions move onto the track timeline"
        );
        assert_eq!(
            moved.iter().map(|mark| mark.confidence).collect::<Vec<_>>(),
            vec![0.9, 0.1],
            "confidences ride along untouched"
        );
    }

    #[kithara::test(native)]
    fn two_windows_reporting_one_beat_keep_the_surer_answer() {
        let mut marks = vec![
            BeatMark::new(1.0, 0.4),
            BeatMark::new(1.0, 0.8),
            BeatMark::new(2.0, 0.6),
        ];

        normalize_marks(&mut marks);

        assert_eq!(marks.len(), 2, "the doubled beat is one mark");
        assert_eq!(marks[0].confidence, 0.8, "the surer window wins");
        assert_eq!(marks[1].confidence, 0.6);
    }

    fn empty_raw() -> RawBeats {
        RawBeats::new(Vec::new(), Vec::new())
    }

    struct Pass {
        analyzer: BeatAnalyzer<RubatoBackend>,
        pools: kithara_bufpool::PoolRegion<TestPools>,
    }

    impl Pass {
        fn prepare_detection(&mut self, trailing: bool) -> Option<super::DetectRequest> {
            self.analyzer.prepare_detection(&self.pools, trailing)
        }

        fn push_interleaved(
            &mut self,
            pcm: &[f32],
            channels: usize,
            at: u64,
            opens: Opens,
            detector: &dyn BeatDetector,
        ) -> bool {
            self.analyzer
                .push_interleaved(&self.pools, pcm, channels, at, opens, detector)
        }

        fn push_interleaved_deferred(
            &mut self,
            pcm: &[f32],
            channels: usize,
            at: u64,
            opens: Opens,
        ) -> bool {
            self.analyzer
                .push_interleaved_deferred(&self.pools, pcm, channels, at, opens)
        }

        fn snapshot(
            &mut self,
            detector: &dyn BeatDetector,
            ending: bool,
        ) -> Result<crate::BeatArtifact, BeatPassError> {
            self.analyzer
                .snapshot(&self.pools, detector, ending)
                .map(|(artifact, _)| artifact)
        }

        delegate::delegate! {
            to self.analyzer {
                fn apply_detection(&mut self, output: super::DetectOutput);
                fn held_frames(&self) -> usize;
                fn unanalysed(&self, extent: Option<u64>) -> Vec<std::ops::Range<u64>>;
                fn write_resume(&mut self, out: &mut Vec<u8>);
            }
        }
    }

    fn analyzer(source_rate: u32, config: BeatAnalysisConfig<RubatoBackend>) -> Pass {
        let pools = pools();
        let analyzer = BeatAnalyzer::new(
            BeatPassConfig::builder()
                .source_rate(source_rate)
                .resampler(config)
                .pools(pools.clone())
                .build(),
        );
        Pass { analyzer, pools }
    }

    fn detector(check: impl Fn(&[f32]) -> RawBeats + Send + Sync + 'static) -> Unimock {
        Unimock::new(
            BeatDetectorMock
                .each_call(matching!(_))
                .answers_arc(Arc::new(move |_, mono| Ok(check(mono)))),
        )
    }

    fn push_chunked(
        analyzer: &mut Pass,
        pcm: &[f32],
        frames_per_chunk: usize,
        detector: &dyn BeatDetector,
    ) {
        let mut at = 0;
        for chunk in pcm.chunks(frames_per_chunk * 2) {
            analyzer.push_interleaved(chunk, 2, at, Opens::Run, detector);
            at += u64::try_from(chunk.len() / 2).unwrap_or(0);
        }
    }

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let n: f32 = samples.len().as_();
        (samples.iter().map(|s| s * s).sum::<f32>() / n).sqrt()
    }

    #[kithara::test]
    fn resume_between_blocks_leaves_no_step_in_the_audio(sine_440: Vec<f32>) {
        // A 440 Hz sine at 22 050 Hz moves at most 0.063 between neighbouring
        // samples; anything larger is a seam an onset detector reads as a beat.
        let pcm = sine_440;
        let mut analyzer = analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
        let detector = detector(|mono| {
            let worst = mono
                .windows(2)
                .map(|pair| (pair[1] - pair[0]).abs())
                .fold(0.0f32, f32::max);
            assert!(
                worst < 0.1,
                "neighbouring samples jump by {worst} in a 440 Hz sine"
            );
            empty_raw()
        });

        let mut resume = Vec::new();
        let mut at = 0;
        for chunk in pcm.chunks(1000 * 2) {
            analyzer.push_interleaved(chunk, 2, at, Opens::Run, &detector);
            at += u64::try_from(chunk.len() / 2).unwrap_or(0);
            resume.clear();
            analyzer.write_resume(&mut resume);
        }
        analyzer.snapshot(&detector, true).expect("mock detects");
    }

    #[kithara::test]
    fn resamples_all_input_without_tail_loss(sine_440: Vec<f32>) {
        // 2.0 s of 440 Hz at 44.1 kHz must reach the detector as exactly
        // 2.0 s at 22 050 Hz, with real signal all the way to the end —
        // the resampler tail must be flushed, not dropped.
        let pcm = sine_440;
        for origin in [0, 529, 576, 1105] {
            let mut analyzer =
                analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
            assert!(analyzer.analyzer.observe_origin(origin));
            let calls = Arc::new(Mutex::new(0));
            let detector_calls = Arc::clone(&calls);
            let detector = detector(move |mono| {
                *detector_calls.lock() += 1;
                assert_eq!(mono.len(), 2 * consts::TARGET);
                let whole = rms(mono);
                assert!((whole - 0.354).abs() < 0.05, "sine RMS: {whole}");
                let tail = rms(&mono[mono.len() - 256..]);
                assert!(tail > 0.2, "resampled signal tail: {tail}");
                empty_raw()
            });
            let mut at = origin;
            for chunk in pcm.chunks(1000 * 2) {
                assert!(analyzer.push_interleaved(chunk, 2, at, Opens::Run, &detector));
                at += u64::try_from(chunk.len() / 2).expect("fixture frame count fits u64");
            }
            analyzer.snapshot(&detector, true).expect("mock detects");
            assert_eq!(
                *calls.lock(),
                1,
                "the detector reads the complete run at {origin}"
            );
        }
    }

    #[kithara::test(native, timeout(Long))]
    fn observed_leading_origin_preserves_detector_input_and_raw_beats(clicks_120_20s: Vec<f32>) {
        let pcm: Vec<_> = clicks_120_20s
            .iter()
            .copied()
            .cycle()
            .take(30 * consts::TARGET)
            .flat_map(|sample| [sample; 4])
            .collect();
        let block = usize::try_from(consts::SRC).expect("rate fits usize") * 16;
        let mut baseline = None;
        let mut input_frames = None;
        for origin in [0, 576] {
            let mut pass = analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
            assert!(pass.analyzer.observe_origin(origin));
            let detector = SpectralBeats::new(pass.pools.clone(), Tempo::default())
                .expect("existing spectral backend");
            let mut at = origin;
            let mut calls = 0;
            for chunk in pcm.chunks(block * 2) {
                assert!(pass.push_interleaved_deferred(chunk, 2, at, Opens::Run));
                at += u64::try_from(chunk.len() / 2).expect("fixture count fits u64");
                while let Some(request) = pass.prepare_detection(false) {
                    calls += 1;
                    assert_eq!(request.window.index, 0);
                    assert_eq!(
                        request.input.len(),
                        *input_frames.get_or_insert(request.input.len())
                    );
                    assert_eq!(
                        request.window.offset_seconds,
                        origin.to_f32().expect("origin fits f32")
                            / consts::SRC.to_f32().expect("rate fits f32")
                    );
                    let output = request.detect(&detector);
                    assert!(
                        !output
                            .result
                            .as_ref()
                            .expect("click detection")
                            .beats
                            .is_empty()
                    );
                    pass.apply_detection(output);
                }
            }
            assert_eq!(calls, 1, "a valid short estimate waits for full readiness");
            assert!(pass.prepare_detection(true).is_none());
            let grid = pass.snapshot(&detector, true).expect("real click grid");
            assert!(!grid.beats().is_empty());
            let zero = baseline.get_or_insert_with(|| grid.beats().to_vec());
            assert_eq!(grid.beats().len(), zero.len());
            for (raw, relative) in grid.beats().iter().zip(zero.iter()) {
                assert!(
                    raw.abs_diff(relative + origin) <= 1,
                    "raw beat {raw} preserves source origin {origin} beside {relative}"
                );
            }
            assert_eq!(
                pass.unanalysed(Some(at)),
                if origin == 0 {
                    Vec::new()
                } else {
                    std::iter::once(0..origin).collect()
                }
            );
            let mut beat = Vec::new();
            pass.write_resume(&mut beat);
            let state = crate::progress::AnalysisResume::capture(
                std::num::NonZeroU64::MIN,
                None,
                Some(&beat),
                None,
                None,
                None,
            )
            .decode()
            .expect("observed source origin round trips");
            let mut resumed = analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
            resumed
                .analyzer
                .restore(&resumed.pools, state.beat.expect("beat resume"))
                .expect("resumed buffers fit");
            assert_eq!(resumed.analyzer.origin, Some(origin));
            assert!(resumed.analyzer.observe_origin(origin));
            assert!(!resumed.analyzer.observe_origin(origin + 1));
        }
    }

    #[kithara::test]
    fn resampler_delay_is_trimmed_so_positions_stay_aligned(step: Vec<f32>) {
        // 1 s silence then 1 s of DC 0.5: the step must sit at output
        // sample ~22050. An untrimmed resampler delay shifts it late.
        let pcm = step;
        let mut analyzer = analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
        let detector = detector(|mono| {
            assert_eq!(mono.len(), 2 * consts::TARGET);
            let crossing = mono
                .iter()
                .position(|s| s.abs() > 0.25)
                .expect("the step must appear in the output");
            let expected = consts::TARGET;
            assert!(
                crossing.abs_diff(expected) <= 64,
                "step must stay at its source position: got {crossing}, want ~{expected}"
            );
            empty_raw()
        });
        push_chunked(&mut analyzer, &pcm, 4096, &detector);
        analyzer.snapshot(&detector, true).expect("mock detects");
    }

    #[kithara::test]
    fn downmix_is_channel_mean(cancelling: Vec<f32>) {
        // L = +0.8, R = -0.8 cancels to mono silence.
        let pcm = cancelling;
        let mut analyzer = analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
        let detector = detector(|mono| {
            assert_eq!(mono.len(), consts::TARGET);
            let peak = mono.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
            assert!(peak < 0.05, "cancelling stereo must downmix to ~0: {peak}");
            empty_raw()
        });
        analyzer.push_interleaved(&pcm, 2, 0, Opens::Run, &detector);
        analyzer.snapshot(&detector, true).expect("mock detects");
    }

    #[kithara::test]
    fn passthrough_at_detector_rate(quarter_10000: Vec<f32>) {
        // A 22 050 Hz source needs no resampling: the detector sees the input.
        let pcm = quarter_10000;
        let mut analyzer = analyzer(22_050, BeatAnalysisConfig::<RubatoBackend>::default());
        let detector = detector(|mono| {
            assert_eq!(mono, vec![0.25_f32; 10_000].as_slice());
            empty_raw()
        });
        push_chunked(&mut analyzer, &pcm, 999, &detector);
        analyzer.snapshot(&detector, true).expect("mock detects");
    }

    #[kithara::test]
    fn custom_detector_rate_controls_passthrough_domain(quarter_4096: Vec<f32>) {
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .build();
        let pcm = quarter_4096;
        let mut analyzer = analyzer(consts::SRC, config);
        let detector = detector(|mono| {
            assert_eq!(mono, vec![0.25_f32; 4096].as_slice());
            empty_raw()
        });
        analyzer.push_interleaved(&pcm, 2, 0, Opens::Run, &detector);
        analyzer.snapshot(&detector, true).expect("mock detects");
    }

    #[kithara::test]
    fn detector_input_is_bounded_by_configured_window(quarter_132300: Vec<f32>) {
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(1)
            .detector_overlap_seconds(0)
            .build();
        let pcm = quarter_132300;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_for_detector = Arc::clone(&seen);
        let detector = detector(move |mono| {
            seen_for_detector.lock().push(mono.len());
            assert!(mono.len() <= usize::try_from(consts::SRC).unwrap_or(0));
            empty_raw()
        });
        let mut analyzer = analyzer(consts::SRC, config);

        push_chunked(&mut analyzer, &pcm, 2048, &detector);
        analyzer.snapshot(&detector, true).expect("mock detects");

        let seen = seen.lock().clone();
        assert_eq!(seen.as_slice(), &[44_100, 44_100, 44_100]);
    }

    #[kithara::test]
    fn a_run_at_the_minimum_is_detected_before_the_flush(quarter_88200: Vec<f32>) {
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(2)
            .detector_overlap_seconds(1)
            .build();
        let pcm = quarter_88200;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_for_detector = Arc::clone(&seen);
        let detector = detector(move |mono| {
            seen_for_detector.lock().push(mono.len());
            empty_raw()
        });
        let mut analyzer = analyzer(consts::SRC, config);

        analyzer.push_interleaved(&pcm, 2, 0, Opens::Run, &detector);
        assert_eq!(
            seen.lock().as_slice(),
            &[2 * 44_100],
            "the run is usable as soon as it reaches the minimum"
        );
        analyzer.snapshot(&detector, true).expect("mock detects");

        let seen = seen.lock().clone();
        assert_eq!(
            seen.as_slice(),
            &[2 * 44_100],
            "the flush must not re-run a window that cannot grow"
        );
    }

    #[kithara::test]
    fn a_short_run_yields_a_grid_and_is_refined_when_it_fills(quarter_529200: Vec<f32>) {
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(8)
            .detector_overlap_seconds(1)
            .detector_min_window_seconds(2)
            .build();
        let second = usize::try_from(consts::SRC).unwrap_or(1);
        let pcm = quarter_529200;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_for_detector = Arc::clone(&seen);
        let detector = detector(move |mono| {
            seen_for_detector.lock().push(mono.len());
            RawBeats::new(vec![BeatMark::new(0.5, 0.9)], vec![BeatMark::new(0.5, 0.9)])
        });
        let mut analyzer = analyzer(consts::SRC, config);

        // Three seconds: past the minimum, far short of a window.
        analyzer.push_interleaved(&pcm[..3 * second * 2], 2, 0, Opens::Run, &detector);
        let early = analyzer
            .snapshot(&detector, false)
            .expect("a short run still builds a grid");
        assert!(
            !early.beats().is_empty(),
            "one covered piece must already carry markers"
        );
        assert_eq!(
            seen.lock().len(),
            1,
            "the short run is detected once, not once per push"
        );

        // The rest arrives: the window fills and the estimate is replaced.
        analyzer.push_interleaved(
            &pcm[3 * second * 2..],
            2,
            u64::try_from(3 * second).unwrap_or(0),
            Opens::Run,
            &detector,
        );
        analyzer.snapshot(&detector, true).expect("mock detects");
        let seen = seen.lock().clone();
        assert!(
            seen.contains(&(8 * second)),
            "a filled window must be re-detected at its full length, saw {seen:?}"
        );
    }

    #[kithara::test]
    fn finalize_builds_grid_in_source_frames(tenth_816000: Vec<f32>) {
        // 9 downbeats every 2.0 s -> 120 bpm, positions converted at the
        // SOURCE rate (48 kHz here), not the detector's 22 050 Hz.
        let raw = RawBeats::new(
            (0..33)
                .map(|n| {
                    let t: f32 = n.as_();
                    BeatMark::new(t * 0.5, 0.9)
                })
                .collect(),
            (0..9)
                .map(|n| {
                    let t: f32 = n.as_();
                    BeatMark::new(t * 2.0, 0.9)
                })
                .collect(),
        );
        let mut analyzer = analyzer(48_000, BeatAnalysisConfig::<RubatoBackend>::default());
        let detector = detector(move |_| raw.clone());
        analyzer.push_interleaved(&tenth_816000, 2, 0, Opens::Run, &detector);
        let grid = analyzer.snapshot(&detector, true).expect("mock detects");

        assert!(
            (grid.bpm() - 120.0).abs() < 1e-6,
            "2 s bars are 120 bpm, got {}",
            grid.bpm()
        );
        assert_eq!(grid.downbeats().len(), 9);
        assert_eq!(grid.downbeats()[1], 96_000, "downbeats are source frames");
        assert_eq!(grid.beats()[1], 24_000, "beats are source frames");
        assert!(
            grid.regions().is_empty(),
            "9 downbeats are below the stable window: tempo only"
        );
    }

    #[kithara::test]
    fn a_run_holds_what_waits_rather_than_the_track(quarter_2646000: Vec<f32>) {
        // Window 2 s, overlap 1 s: a 3 s window, a 12 s budget. Detection
        // keeps pace, so what waits is one window however long the track is.
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(2)
            .detector_overlap_seconds(1)
            .build();
        let second = usize::try_from(consts::SRC).unwrap_or(1);
        let pcm = quarter_2646000;
        for origin in [0, 576] {
            let mut analyzer = analyzer(consts::SRC, config.clone());
            assert!(analyzer.analyzer.observe_origin(origin));
            let detector = detector(|_| empty_raw());
            let mut worst = 0;
            for (index, chunk) in pcm.chunks(second * 2).enumerate() {
                let at = origin + u64::try_from(index * second).expect("fixture frames fit u64");
                analyzer.push_interleaved_deferred(chunk, 2, at, Opens::Run);
                while let Some(request) = analyzer.prepare_detection(false) {
                    analyzer.apply_detection(request.detect(&detector));
                }
                worst = worst.max(analyzer.held_frames());
            }
            assert!(worst <= 6 * second, "origin {origin} held {worst} frames");
        }
    }

    #[kithara::test]
    fn a_run_that_fed_no_window_keeps_what_it_holds(
        quarter_44100: Vec<f32>,
        quarter_88200: Vec<f32>,
    ) {
        // Window 2 s, no overlap. The first run opens half a second in and is
        // too short for any window; the second is a whole one.
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(2)
            .detector_overlap_seconds(0)
            .build();
        let second = usize::try_from(consts::SRC).unwrap_or(1);
        let mut analyzer = analyzer(consts::SRC, config);
        let detector = detector(|_| empty_raw());

        let at = u64::try_from(second / 2).unwrap_or(0);
        analyzer.push_interleaved_deferred(&quarter_44100, 2, at, Opens::Run);
        let held = analyzer.held_frames();
        assert!(held > 0, "the short run holds what it was given");

        // One whole window on the grid, so releasing on it leaves nothing of
        // its own behind and the hold that remains is the short run's.
        let far = u64::try_from(10 * second).unwrap_or(0);
        analyzer.push_interleaved_deferred(&quarter_88200, 2, far, Opens::Run);
        while let Some(request) = analyzer.prepare_detection(false) {
            analyzer.apply_detection(request.detect(&detector));
        }

        assert!(
            analyzer.held_frames() >= held,
            "the run that fed no window gave up {} of its {held} frames",
            held.saturating_sub(analyzer.held_frames())
        );
    }

    #[kithara::test]
    fn a_track_past_the_budget_is_taken_whole_by_waiting(quarter_2646000: Vec<f32>) {
        // A detector too slow to keep pace fills the hold. Offered the same
        // second again once room appears, the pass takes the whole track.
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(2)
            .detector_overlap_seconds(1)
            .build();
        let second = usize::try_from(consts::SRC).unwrap_or(1);
        let seconds = 60;
        let pcm = quarter_2646000;
        let mut analyzer = analyzer(consts::SRC, config);
        let detector = detector(|_| empty_raw());

        let mut taken = 0;
        let mut offers = 0;
        while taken < seconds {
            offers += 1;
            assert!(
                offers <= 4 * seconds,
                "the pass stalled after {taken} seconds"
            );
            let from = taken * second * 2;
            if let Some(block) = pcm.get(from..from + second * 2)
                && analyzer.push_interleaved_deferred(
                    block,
                    2,
                    u64::try_from(taken * second).unwrap_or(0),
                    Opens::Run,
                )
            {
                taken += 1;
            }
            // One window per offer: a detector that lags is what fills the hold.
            if let Some(request) = analyzer.prepare_detection(false) {
                analyzer.apply_detection(request.detect(&detector));
            }
        }
        analyzer.snapshot(&detector, true).expect("mock detects");
        let track = u64::try_from(seconds * second).unwrap_or(0);
        let lost: u64 = analyzer
            .unanalysed(Some(track))
            .iter()
            .map(FrameSpan::frames)
            .sum();
        assert_eq!(lost, 0, "{lost} frames were never taken");
    }

    #[kithara::test]
    fn detector_failure_propagates(tenth_4096: Vec<f32>) {
        let mut analyzer = analyzer(consts::SRC, BeatAnalysisConfig::<RubatoBackend>::default());
        let detector = Unimock::new(BeatDetectorMock.next_call(matching!(_)).answers(&|_, _| {
            Err(BeatDetectError::Detect {
                reason: "scripted".to_string(),
            })
        }));
        analyzer.push_interleaved(&tenth_4096, 2, 0, Opens::Run, &detector);
        assert!(analyzer.snapshot(&detector, true).is_err());
    }

    #[kithara::test]
    fn shuffled_blocks_place_markers_where_ascending_does(sine_220: Vec<f32>) {
        // One detector window per second, so a 6 s source yields several
        // windows and the shuffle actually reorders detected spans.
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(22_050)
            .detector_window_seconds(1)
            .detector_overlap_seconds(0)
            .build();
        // Short enough that the mono budget never reclaims a span before its
        // window completes: marker equality across arrival orders holds below
        // the budget, and the budget's own behaviour is asserted separately.
        let pcm = sine_220;

        // Each window reports one beat a quarter of the way in, so the marker
        // positions are a pure function of where the window sits.
        let beats = |_: &[f32]| {
            RawBeats::new(
                vec![BeatMark::new(0.25, 0.9)],
                vec![BeatMark::new(0.25, 0.9)],
            )
        };

        let block = usize::try_from(consts::SRC).unwrap_or(1) * 2;
        let blocks: Vec<(u64, &[f32])> = pcm
            .chunks(block)
            .enumerate()
            .map(|(i, part)| (u64::try_from(i).unwrap_or(0) * 44_100, part))
            .collect();

        let run = |order: &[usize]| {
            let mut analyzer = analyzer(consts::SRC, config.clone());
            let detector = detector(beats);
            for index in order {
                let Some((at, part)) = blocks.get(*index) else {
                    continue;
                };
                analyzer.push_interleaved(part, 2, *at, Opens::Run, &detector);
            }
            analyzer
                .snapshot(&detector, true)
                .expect("mock detects")
                .downbeats()
                .to_vec()
        };

        let ascending = run(&[0, 1, 2]);
        let shuffled = run(&[2, 0, 1]);
        assert!(
            !ascending.is_empty(),
            "the ascending pass must find markers"
        );
        assert_eq!(
            ascending.len(),
            shuffled.len(),
            "shuffled ingestion must find the same markers"
        );
        for (want, got) in ascending.iter().zip(shuffled.iter()) {
            assert!(
                want.abs_diff(*got) <= 64,
                "marker must keep its absolute source frame: want {want}, got {got}"
            );
        }
    }

    #[kithara::test]
    fn a_hold_the_detector_cannot_read_still_takes_the_audio_that_completes_a_window(
        quarter_44100: Vec<f32>,
        quarter_176400: Vec<f32>,
    ) {
        // 3 s windows at 2 s hops are ready 4 s past a window's start, so four
        // runs opening 1 s past a hop boundary hold four windows' worth with
        // nothing to read.
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(RubatoBackend::default())
            .target_rate(consts::SRC)
            .detector_window_seconds(3)
            .detector_overlap_seconds(1)
            .detector_min_window_seconds(1)
            .build();
        let mut analyzer = analyzer(consts::SRC, config);
        let detector = detector(|_| empty_raw());
        for run in 0..4u64 {
            let at = (1 + 10 * run) * u64::from(consts::SRC);
            let took = analyzer.push_interleaved(&quarter_176400, 2, at, Opens::Run, &detector);
            assert!(took, "a run of its own is taken while there is room");
        }
        assert!(
            analyzer.prepare_detection(false).is_none(),
            "the scenario holds nothing the detector can read"
        );

        // This second fills the window of the run at 11 s.
        let took = analyzer.push_interleaved(
            &quarter_44100,
            2,
            15 * u64::from(consts::SRC),
            Opens::Extends,
            &detector,
        );
        assert!(
            took,
            "audio that completes a window must be taken, or the detector never frees room"
        );
    }

    #[kithara::test]
    fn push_interleaved_preserves_ingest_failure_when_detect_runs() {
        let pools = pools();
        let config = BeatAnalysisConfig::builder()
            .resampler_backend(kithara_resampler::NoResamplerBackend)
            .target_rate(22_050)
            .build();
        let mut analyzer = BeatAnalyzer::new(
            BeatPassConfig::builder()
                .source_rate(64)
                .resampler(config)
                .pools(pools.clone())
                .build(),
        );
        let detector = detector(|_| empty_raw()).no_verify_in_drop();
        let pcm = [0.0_f32; 16];
        assert!(!analyzer.push_interleaved(&pools, &pcm, 2, 0, Opens::Run, &detector));
        assert!(analyzer.failure().is_some());
    }
}
