use std::num::{NonZeroU32, NonZeroU64};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_resampler::ResamplerBackend;
use rangemap::RangeSet;

use super::{AnalysisDemand, AnalysisFingerprint, AnalysisToken, session::TrackAnalyzers};
use crate::{
    AnalysisParams, AnalysisProgress, BeatAnalysisConfig, BlobError, PassError,
    progress::ResumeShape,
    slots::{
        beat::{self, Config, Slot},
        key,
        loudness::{self, Slot as LoudnessSlot},
        waveform,
    },
};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[derive_where::derive_where(Clone; B: ResamplerBackend)]
pub struct AnalyzerBuilder<B, S>
where
    B: ResamplerBackend,
{
    beat: Config<B>,
    beat_config: Option<BeatAnalysisConfig<B>>,
    energy: Option<NonZeroU32>,
    energy_step_ms: Option<NonZeroU32>,
    /// Crossover boundaries and band layout of the shared window pass.
    params: AnalysisParams,
    /// Native windows folded into each bucket, when a waveform is configured.
    waveform: Option<NonZeroU32>,
    #[field(get, vis = "pub(crate)")]
    pools: PoolRegion<S>,
    /// Whether a key is estimated at all.
    key: bool,
    /// Whether a gated loudness summary is measured at all.
    loudness: bool,
    /// Whether active bounds are requested independently of loudness or energy.
    bounds: bool,
    weighted_loudness: Option<crate::WeightedPreparation>,
    local_peak_rms: bool,
}

impl<B, S> AnalyzerBuilder<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// Starts an analyzer configuration with caller-owned pooled storage.
    #[must_use]
    pub fn new(pools: PoolRegion<S>) -> Self {
        Self {
            pools,
            beat: Config::default(),
            beat_config: None,
            energy: None,
            energy_step_ms: None,
            params: AnalysisParams::default(),
            waveform: None,
            key: false,
            loudness: false,
            bounds: false,
            weighted_loudness: None,
            local_peak_rms: false,
        }
    }

    pub(crate) fn build(
        &self,
        rate: NonZeroU32,
        token: AnalysisToken,
        revision: u64,
        demand: AnalysisDemand,
    ) -> Result<TrackAnalyzers<B, S>, PassError> {
        if self.local_peak_rms && demand.local_peak_rms() && rate.get().checked_mul(4).is_none() {
            return Err(BlobError::TooLarge.into());
        }
        let waveform = match self.waveform.filter(|_| demand.waveform()) {
            Some(fold) => waveform::Slot::try_from((fold, rate, self.params, &self.pools))?,
            None => waveform::Slot::default(),
        };
        let energy = self.energy.filter(|_| demand.energy());
        #[cfg(feature = "analysis-energy")]
        let (waveform, resolved_energy) = waveform.enable_energy(
            rate,
            energy,
            self.energy_step_ms.filter(|_| demand.energy()),
            self.params,
            &self.pools,
        )?;
        #[cfg(not(feature = "analysis-energy"))]
        let resolved_energy = energy;
        let has_energy = resolved_energy.is_some();
        let wants_loudness = self.loudness && demand.loudness();
        let wants_bounds = (wants_loudness || self.bounds) && !has_energy;
        Ok(TrackAnalyzers {
            revision,
            token,
            beat: if demand.beat() {
                self.beat.build(rate, &self.pools)
            } else {
                Slot::default()
            },
            waveform,
            key: if self.key && demand.key() {
                key::Slot::new(rate, &self.pools)?
            } else {
                key::Slot::default()
            },
            loudness: LoudnessSlot::new(rate, wants_loudness, wants_bounds)
                .with_weighted(self.weighted_loudness.clone().filter(|_| demand.loudness()))
                .with_local(rate, self.local_peak_rms && demand.local_peak_rms()),
            coverage: RangeSet::new(),
            fingerprint: self.fingerprint_for(demand),
            settled: false,
            source_sample_rate: rate,
            media_origin: None,
            visible_origin: None,
            pools: self.pools.clone(),
        })
    }

    /// The default crossovers are implied; any other layout names its edges.
    fn energy_tag(&self, windows: NonZeroU32) -> String {
        let layout = self.params.layout_tag();
        if layout == AnalysisParams::default().layout_tag() {
            format!("energy:lr4:w{windows}:v3")
        } else {
            format!("energy:lr4:e{layout}:w{windows}:v3")
        }
    }

    fn energy_step_ms_tag(&self, step_ms: NonZeroU32) -> String {
        let layout = self.params.layout_tag();
        if layout == AnalysisParams::default().layout_tag() {
            format!("energy:lr4:ms{step_ms}:v3")
        } else {
            format!("energy:lr4:e{layout}:ms{step_ms}:v3")
        }
    }

    /// What this configuration produces, per artifact. The tags are separate
    /// so a waveform resolution change cannot invalidate stored beat results.
    #[must_use]
    pub fn fingerprint(&self) -> AnalysisFingerprint {
        self.fingerprint_for(AnalysisDemand::ALL)
    }

    /// What a pass opened for `demand` produces. A narrowed pass carries a
    /// narrowed fingerprint, so its result is never read as a full one.
    #[must_use]
    pub fn fingerprint_for(&self, demand: AnalysisDemand) -> AnalysisFingerprint {
        let has_energy =
            (self.energy.is_some() || self.energy_step_ms.is_some()) && demand.energy();
        AnalysisFingerprint::builder()
            .maybe_beat(
                demand
                    .beat()
                    .then(|| {
                        self.beat_config
                            .as_ref()
                            .and_then(BeatAnalysisConfig::cache_tag)
                    })
                    .flatten(),
            )
            .maybe_waveform(
                demand
                    .waveform()
                    .then(|| waveform::cache_tag(self.waveform, self.params))
                    .flatten(),
            )
            .maybe_local_peak_rms(
                (self.local_peak_rms && demand.local_peak_rms())
                    .then_some(crate::consts::LOCAL_METHOD),
            )
            .maybe_key(demand.key().then(|| key::cache_tag(self.key)).flatten())
            .maybe_energy(
                self.energy
                    .filter(|_| demand.energy())
                    .map(|windows| self.energy_tag(windows))
                    .or_else(|| {
                        self.energy_step_ms
                            .filter(|_| demand.energy())
                            .map(|step_ms| self.energy_step_ms_tag(step_ms))
                    }),
            )
            .maybe_weighted_loudness(loudness::cache_tag(
                self.weighted_loudness
                    .as_ref()
                    .filter(|_| demand.loudness()),
            ))
            .maybe_bounds(if has_energy {
                Some("active:rms48:lr4-window:v1")
            } else {
                ((self.loudness && demand.loudness()) || self.bounds)
                    .then_some("active:rms48:segment:v1")
            })
            .maybe_loudness((self.loudness && demand.loudness()).then_some(
                if self.weighted_loudness.is_some() {
                    "loudness:bs1770-4:tp4:zero:v4"
                } else {
                    "loudness:bs1770-4:tp4:v4"
                },
            ))
            .build()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.waveform.is_none()
            && self.energy.is_none()
            && self.energy_step_ms.is_none()
            && !self.key
            && !self.loudness
            && !self.bounds
            && !self.local_peak_rms
            && self.beat.is_empty()
    }

    pub(crate) fn restore(
        &self,
        progress: &AnalysisProgress,
        chunk_frames: NonZeroU64,
    ) -> Result<TrackAnalyzers<B, S>, BlobError> {
        let analysis = progress.analysis();
        if analysis.fingerprint() != &self.fingerprint() {
            return Err(BlobError::Fingerprint);
        }
        let resume = progress.decode_resume()?.ok_or(BlobError::Corrupt)?;
        let mut analyzers = self
            .build(
                analysis.source_sample_rate(),
                analysis.token().clone(),
                analysis.revision(),
                AnalysisDemand::ALL,
            )
            .map_err(|_| BlobError::Corrupt)?;
        analyzers.restore(analysis, resume, chunk_frames)?;
        Ok(analyzers)
    }

    pub(crate) fn resume_shape(&self) -> ResumeShape {
        let has_energy = self.energy.is_some() || self.energy_step_ms.is_some();
        ResumeShape {
            beat: !self.beat.is_empty(),
            energy: has_energy,
            key: self.key,
            loudness: self.loudness || self.local_peak_rms || (self.bounds && !has_energy),
            waveform: self.waveform.is_some() || has_energy,
        }
    }

    pub(crate) fn take_detector(
        &mut self,
    ) -> Result<Option<beat::Detector>, kithara_beat::BeatDetectError> {
        let beat_enabled = !self.beat.is_empty();
        let detector = self.beat.take_detector(&self.pools)?;
        if beat_enabled && detector.is_none() {
            self.beat_config = None;
        }
        Ok(detector)
    }

    #[must_use]
    pub fn with_beat(self) -> Self
    where
        B: Default,
    {
        let mut builder = self;
        let beat_config = builder.beat_config.clone().unwrap_or_default();
        builder.beat.with_default(beat_config.clone());
        builder.beat_config = Some(beat_config);
        builder
    }

    #[must_use]
    pub fn with_beat_config(self, config: BeatAnalysisConfig<B>) -> Self {
        let mut builder = self;
        builder.beat_config = Some(config.clone());
        builder.beat.set_resampler(config);
        builder
    }

    #[cfg(all(test, feature = "analysis-beat"))]
    pub(crate) fn with_beat_detector(
        self,
        detector: Box<dyn crate::beat::BeatDetector>,
        params: crate::beat::GridParams,
    ) -> Self
    where
        B: Default,
    {
        let mut builder = self;
        let beat_config = builder.beat_config.clone().unwrap_or_default();
        builder
            .beat
            .with_detector(detector, params, beat_config.clone());
        builder.beat_config = Some(beat_config);
        builder
    }

    #[must_use]
    pub const fn with_key(self) -> Self {
        let mut builder = self;
        builder.key = true;
        builder
    }
}

#[cfg(feature = "analysis-waveform")]
impl<B, S> AnalyzerBuilder<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// Set the crossover boundaries and band layout (four or five bands) of the
    /// shared window pass; waveform columns and energy bands both follow it.
    #[must_use]
    pub const fn with_analysis_params(mut self, params: AnalysisParams) -> Self {
        self.params = params;
        self
    }

    /// Enable waveform analysis, folding this many native windows per bucket.
    #[must_use]
    pub const fn with_waveform(self, fold: NonZeroU32) -> Self {
        let mut builder = self;
        builder.waveform = Some(fold);
        builder
    }
}

#[cfg(feature = "analysis-energy")]
impl<B, S> AnalyzerBuilder<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// Enable energy analysis at four native windows per frame, about 250 ms.
    #[must_use]
    pub const fn with_energy(self) -> Self {
        self.with_energy_windows(NonZeroU32::MIN.saturating_add(3))
    }

    /// Enable energy analysis with this many native LR4 windows per energy frame.
    /// Four windows give a 256 ms step at 48 kHz; one or two give finer resolution.
    #[must_use]
    pub const fn with_energy_windows(mut self, windows: NonZeroU32) -> Self {
        self.energy = Some(windows);
        self.energy_step_ms = None;
        self
    }

    /// Enable energy analysis targeting `step_ms`, snapped per track to the
    /// nearest positive multiple of the source rate's native LR4 window body.
    #[must_use]
    pub const fn with_energy_step_ms(mut self, step_ms: NonZeroU32) -> Self {
        self.energy = None;
        self.energy_step_ms = Some(step_ms);
        self
    }
}

#[cfg(feature = "analysis-loudness")]
impl<B, S> AnalyzerBuilder<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// Enable active bounds without requesting a loudness summary.
    #[must_use]
    pub const fn with_bounds(mut self) -> Self {
        self.bounds = true;
        self
    }

    /// Enable the ITU-R BS.1770-4 / EBU R128 loudness summary: integrated
    /// loudness, 4x oversampled true peak and loudness range.
    #[must_use]
    pub const fn with_loudness(mut self) -> Self {
        self.loudness = true;
        self
    }

    /// Enable unweighted half-second blocks at four times the source rate.
    /// Requires known media zero. Source gaps stay unavailable until filled.
    #[must_use]
    pub const fn with_local_peak_rms(mut self) -> Self {
        self.local_peak_rms = true;
        self
    }

    /// Prepare exact native-source K powers for these confirmed source-clock bars.
    /// The pass admits contiguous source frames from media zero and uses the
    /// existing loudness state for both gated and un-gated measurements.
    #[must_use]
    pub fn with_weighted_loudness(mut self, preparation: crate::WeightedPreparation) -> Self {
        self.loudness = true;
        self.weighted_loudness = Some(preparation);
        self
    }
}

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use kithara_platform::{sync::Arc, time::Duration};
    use kithara_resampler::{NoResamplerBackend, rubato::RubatoBackend};
    use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout, FrameCoverage};
    use kithara_test_fixtures::analysis_fixtures::analysis_silence;
    use kithara_test_utils::{
        bufpool::{Pools, TestPools, pools, sample_buffer},
        kithara,
    };
    use num_traits::cast::ToPrimitive;
    use unimock::{MockFn, Unimock, matching};

    use super::{
        super::{
            demand::AnalysisDemand,
            extent::Extent,
            session::{Ingest, TrackAnalyzers},
        },
        AnalyzerBuilder,
    };
    use crate::{
        BeatGridModel, BeatGridState, BeatState,
        beat::{BeatDetector, BeatDetectorMock, BeatMark, GridParams, RawBeats},
    };

    fn spec() -> AudioSpec {
        AudioSpec {
            layout: ChannelLayout::STEREO,
            sample_rate: NonZeroU32::new(44_100).expect("test sample rate is non-zero"),
        }
    }

    fn chunk(pools: &Pools, pcm: &[f32], frames: usize, at: u64) -> AudioChunk {
        let samples = &pcm[..frames * 2];
        AudioChunk::new(
            AudioChunkInfo {
                spec: spec(),
                frames: u32::try_from(frames).unwrap_or(0),
                frame_offset: at,
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(pools, samples),
        )
    }

    fn beat_detector() -> Box<dyn BeatDetector> {
        let raw = RawBeats::new(
            Vec::<BeatMark>::new(),
            (0..9u8)
                .map(|n| BeatMark::new(f32::from(n) * 2.0, 0.9))
                .collect(),
        );
        let mock = Unimock::new(
            BeatDetectorMock
                .next_call(matching!(_))
                .answers_arc(Arc::new(move |_, _| Ok(raw.clone()))),
        );
        Box::new(mock)
    }

    fn waveform_pass(
        pools: Pools,
        fold: NonZeroU32,
    ) -> TrackAnalyzers<NoResamplerBackend, TestPools> {
        AnalyzerBuilder::<NoResamplerBackend, _>::new(pools)
            .with_waveform(fold)
            .build(spec().sample_rate, "track-a".into(), 0, AnalysisDemand::ALL)
            .expect("waveform buffers fit the test region")
    }

    #[kithara::test(native)]
    fn a_waveform_pass_publishes_a_waveform_and_no_beat(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut analyzers = waveform_pass(pools.clone(), NonZeroU32::MIN);
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");

        let snapshot = analyzers
            .snapshot(None, true, Some(8192))
            .expect("key estimation succeeds");
        assert!(snapshot.waveform().is_some(), "the waveform slot is filled");
        assert!(snapshot.beat().is_none(), "no beat pass was configured");
    }

    #[kithara::test(native)]
    fn a_beat_pass_publishes_both_artifacts_at_once(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .with_beat_detector(beat_detector(), GridParams::default());
        let mut detector = builder
            .take_detector()
            .expect("the fixture detector is configured");
        let mut analyzers = builder
            .build(spec().sample_rate, "track-a".into(), 0, AnalysisDemand::ALL)
            .expect("analysis buffers fit the test region");
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                detector.as_mut(),
            )
            .expect("key estimation succeeds");

        let snapshot = analyzers
            .snapshot(detector.as_mut(), true, Some(8192))
            .expect("key estimation succeeds");
        assert!(snapshot.waveform().is_some(), "the waveform is published");
        assert!(
            snapshot.beat().is_some(),
            "the grid rides the same snapshot"
        );
    }

    #[kithara::test(native)]
    fn a_rejected_range_leaves_the_coverage_alone(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut extent = Extent::default();
        let mut analyzers = waveform_pass(pools.clone(), NonZeroU32::MIN);
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut extent,
                None,
            )
            .expect("key estimation succeeds");
        let covered = analyzers
            .snapshot(None, false, None)
            .expect("key estimation succeeds")
            .coverage()
            .clone();

        // A rate the pass was not opened with.
        let foreign = AudioChunk::new(
            AudioChunkInfo {
                spec: AudioSpec {
                    layout: ChannelLayout::STEREO,
                    sample_rate: NonZeroU32::new(48_000).expect("test rate is non-zero"),
                },
                frames: 1024,
                frame_offset: 0,
                media_origin: Some(Duration::ZERO),
                visible_origin: Some(Duration::ZERO),
                ..Default::default()
            },
            sample_buffer(&pools, &analysis_silence[..2048]),
        );
        assert_eq!(
            analyzers
                .push(&foreign, &mut Extent::default(), None)
                .expect("key estimation succeeds"),
            Ingest::ForeignRate
        );
        assert_eq!(
            analyzers
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .coverage(),
            &covered,
            "a foreign rate must not move the coverage"
        );

        assert_eq!(
            analyzers
                .push(
                    &chunk(&pools, &analysis_silence, 8192, 0),
                    &mut extent,
                    None
                )
                .expect("key estimation succeeds"),
            Ingest::Covered
        );
        assert_eq!(
            analyzers
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .coverage(),
            &covered
        );
    }

    #[kithara::test(native)]
    fn a_pass_keeps_the_axis_it_was_opened_on(analysis_silence: Vec<f32>) {
        let pools = pools();
        // Opened at 48 kHz; the reader turns out to decode at 44.1 kHz.
        let axis = NonZeroU32::new(48_000).expect("test rate is non-zero");
        let mut analyzers = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .build(axis, "track-a".into(), 0, AnalysisDemand::ALL)
            .expect("analysis buffers fit the test region");

        assert_eq!(
            analyzers
                .push(
                    &chunk(&pools, &analysis_silence, 8192, 0),
                    &mut Extent::default(),
                    None
                )
                .expect("key estimation succeeds"),
            Ingest::ForeignRate,
            "the first chunk does not get to redefine the axis"
        );

        let snapshot = analyzers
            .snapshot(None, false, None)
            .expect("key estimation succeeds");
        assert_eq!(
            snapshot.source_sample_rate(),
            axis,
            "the snapshot is measured on the axis the pass was opened with"
        );
        assert_eq!(
            snapshot.coverage().frames(),
            0,
            "a range on another axis is not covered"
        );
    }

    #[kithara::test(native)]
    fn a_range_no_one_covered_is_missing_until_it_arrives(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut analyzers = waveform_pass(pools.clone(), NonZeroU32::MIN);
        // A producer was starved over [8192, 16384) and carried on past it.
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 16_384),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");

        assert_eq!(
            analyzers
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .missing(),
            vec![8192..8192 + 8192],
            "the hole is known to exist because something landed past it"
        );

        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 8192),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");
        assert!(
            analyzers
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .missing()
                .is_empty(),
            "a range taken on a second offer leaves the missing set"
        );
    }

    #[kithara::test(native)]
    fn a_scattered_coverage_is_measured_against_where_it_reaches(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut analyzers = waveform_pass(pools.clone(), NonZeroU32::MIN);
        // A range decoded away from the start, which is what a schedule
        // covers first.
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 65_536),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");

        let snapshot = analyzers
            .snapshot(None, false, None)
            .expect("key estimation succeeds");
        assert_eq!(
            snapshot.source_frames(),
            73_728,
            "the denominator must reach the covered range, not just count it"
        );
        assert!(
            snapshot
                .coverage()
                .iter()
                .all(|run| run.end <= snapshot.source_frames()),
            "no covered frame may sit past the denominator it is divided by"
        );
    }

    #[kithara::test(native)]
    fn nothing_past_the_frontier_is_claimed_missing(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut analyzers = waveform_pass(pools.clone(), NonZeroU32::MIN);
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");

        assert!(
            analyzers
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .missing()
                .is_empty(),
            "a pass that has not been told how long the track is claims nothing beyond what it saw"
        );

        // End of stream proves the extent is the frontier, so still nothing.
        assert!(
            analyzers
                .snapshot(None, true, Some(8192))
                .expect("key estimation succeeds")
                .missing()
                .is_empty()
        );
    }

    #[kithara::test(native)]
    fn revisions_strictly_increase_across_publications(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut analyzers = waveform_pass(pools.clone(), NonZeroU32::MIN);
        let mut revisions = Vec::new();
        for block in 0..3u64 {
            analyzers
                .push(
                    &chunk(&pools, &analysis_silence, 8192, block * 8192),
                    &mut Extent::default(),
                    None,
                )
                .expect("key estimation succeeds");
            revisions.push(
                analyzers
                    .snapshot(None, false, None)
                    .expect("key estimation succeeds")
                    .revision(),
            );
        }
        revisions.push(
            analyzers
                .snapshot(None, true, Some(8192))
                .expect("key estimation succeeds")
                .revision(),
        );

        assert!(
            revisions.windows(2).all(|pair| pair[1] > pair[0]),
            "each publication must outrank the last: {revisions:?}"
        );
    }

    #[kithara::test(native)]
    fn a_pass_opened_above_a_held_revision_publishes_above_it(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut analyzers = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .build(spec().sample_rate, "track-a".into(), 3, AnalysisDemand::ALL)
            .expect("waveform buffers fit the test region");
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");

        assert_eq!(
            analyzers
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .revision(),
            4
        );
    }

    #[kithara::test(native)]
    fn a_snapshot_carries_the_token_its_pass_was_opened_with(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut first = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .build(spec().sample_rate, "track-a".into(), 0, AnalysisDemand::ALL)
            .expect("analysis buffers fit the test region");
        let mut second = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .build(spec().sample_rate, "track-b".into(), 0, AnalysisDemand::ALL)
            .expect("analysis buffers fit the test region");
        first
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");
        second
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                None,
            )
            .expect("key estimation succeeds");

        assert_eq!(
            first
                .snapshot(None, true, Some(8192))
                .expect("key estimation succeeds")
                .token()
                .as_str(),
            "track-a"
        );
        assert_eq!(
            second
                .snapshot(None, true, Some(8192))
                .expect("key estimation succeeds")
                .token()
                .as_str(),
            "track-b"
        );
    }

    #[kithara::test(native)]
    fn a_waveform_resolution_change_leaves_the_beat_fingerprint_alone() {
        let fingerprint = |fold: NonZeroU32| {
            AnalyzerBuilder::<RubatoBackend, _>::new(pools())
                .with_waveform(fold)
                .with_beat()
                .build(spec().sample_rate, "track-a".into(), 0, AnalysisDemand::ALL)
                .expect("analysis buffers fit the test region")
                .snapshot(None, false, None)
                .expect("key estimation succeeds")
                .fingerprint()
                .clone()
        };

        let coarse = fingerprint(NonZeroU32::new(4).unwrap());
        let fine = fingerprint(NonZeroU32::MIN);
        assert_eq!(
            coarse.beat(),
            fine.beat(),
            "the fold factor is not part of beat identity"
        );
        assert_ne!(
            coarse.waveform(),
            fine.waveform(),
            "the fold factor is part of waveform identity"
        );
    }

    #[kithara::test(native)]
    fn a_pass_without_key_demand_carries_no_key_tag(analysis_silence: Vec<f32>) {
        let pools = pools();
        let builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .with_beat()
            .with_key();
        let full = builder.fingerprint();
        let narrowed = AnalysisDemand::ALL.difference(AnalysisDemand::KEY);
        assert!(full.key().is_some(), "a key-enabled builder tags its key");
        assert_eq!(builder.fingerprint_for(narrowed).key(), None);
        assert_eq!(
            builder.fingerprint_for(narrowed).beat(),
            full.beat(),
            "the key leaves the beat tag alone"
        );
        assert_eq!(
            builder.fingerprint_for(narrowed).waveform(),
            full.waveform()
        );

        let mut pass = builder
            .build(spec().sample_rate, "track-a".into(), 0, narrowed)
            .expect("analysis buffers fit the test region");
        pass.push(
            &chunk(&pools, &analysis_silence, 8192, 0),
            &mut Extent::default(),
            None,
        )
        .expect("key estimation succeeds");
        pass.settle();
        let snapshot = pass
            .snapshot(None, true, Some(8192))
            .expect("key estimation succeeds");
        assert_eq!(snapshot.fingerprint().key(), None);
        assert_eq!(snapshot.key(), None);
    }

    #[kithara::test(native)]
    fn a_grid_is_provisional_until_the_pass_settles_over_a_covered_extent(
        analysis_silence: Vec<f32>,
    ) {
        let pools = pools();
        let mut builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .with_beat_detector(beat_detector(), GridParams::default());
        let mut detector = builder
            .take_detector()
            .expect("the fixture detector is configured");
        let mut analyzers = builder
            .build(spec().sample_rate, "track-a".into(), 0, AnalysisDemand::ALL)
            .expect("analysis buffers fit the test region");
        analyzers
            .push(
                &chunk(&pools, &analysis_silence, 8192, 0),
                &mut Extent::default(),
                detector.as_mut(),
            )
            .expect("key estimation succeeds");

        let early = analyzers
            .snapshot(detector.as_mut(), false, None)
            .expect("key estimation succeeds");
        assert!(early.extent().is_none(), "the extent is not known yet");
        assert!(
            early
                .beat()
                .is_none_or(|beat| beat.state() == BeatState::Provisional),
            "a grid without a known extent cannot be final"
        );

        let read = analyzers
            .snapshot(detector.as_mut(), false, Some(8192))
            .expect("key estimation succeeds");
        assert!(
            read.beat()
                .is_none_or(|beat| beat.state() == BeatState::Provisional),
            "a pass still to settle can change its grid"
        );

        analyzers.settle();
        let ended = analyzers
            .snapshot(detector.as_mut(), true, Some(8192))
            .expect("key estimation succeeds");
        assert_eq!(
            ended.extent(),
            Some(8192),
            "end of stream proves the extent"
        );
        assert!(
            ended
                .beat()
                .is_none_or(|beat| beat.state() == BeatState::Final),
            "the pass settled over a covered extent, so the grid is final"
        );
        assert_eq!(ended.coverage().frames(), ended.extent().unwrap_or(0));
    }

    /// A detector that hears a beat every half second, whatever it is handed:
    /// the pass, not the hearing, is what this test is about.
    fn steady_detector() -> Box<dyn BeatDetector> {
        let raw = RawBeats::new(
            (0..8u8)
                .map(|n| BeatMark::new(f32::from(n) * 0.5, 0.9))
                .collect(),
            (0..2u8)
                .map(|n| BeatMark::new(f32::from(n) * 2.0, 0.9))
                .collect(),
        );
        Box::new(Unimock::new(
            BeatDetectorMock
                .each_call(matching!(_))
                .answers_arc(Arc::new(move |_, _| Ok(raw.clone())))
                .at_least_times(1),
        ))
    }

    /// Every real pass states the shared grid in media seconds on the source
    /// axis, not artifact frames. A server run writes these documents. A
    /// client without a detector reads them back unchanged, which this round
    /// trip checks.
    #[kithara::test(native)]
    fn every_publication_of_a_pass_states_the_grid_it_found(analysis_silence: Vec<f32>) {
        /// Chunks of source the pass reads before it is asked for a grid: enough
        /// to cover the markers the steady detector states.
        const COVERED_CHUNKS: u32 = 24;

        let pools = pools();
        let mut builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN)
            .with_beat_detector(steady_detector(), GridParams::default());
        let mut detector = builder
            .take_detector()
            .expect("the fixture detector is configured");
        let mut analyzers = builder
            .build(spec().sample_rate, "track-a".into(), 0, AnalysisDemand::ALL)
            .expect("analysis buffers fit the test region");
        // Four seconds of source, so the markers the detector states all fall
        // inside what the pass has covered.
        let mut extent = Extent::default();
        for index in 0..COVERED_CHUNKS {
            let at = u64::from(index) * 8192;
            analyzers
                .push(
                    &chunk(&pools, &analysis_silence, 8192, at),
                    &mut extent,
                    detector.as_mut(),
                )
                .expect("key estimation succeeds");
        }
        let covered = u64::from(COVERED_CHUNKS) * 8192;

        let early = analyzers
            .snapshot(detector.as_mut(), true, None)
            .expect("key estimation succeeds");
        let provisional = early.grid().expect("the pass states what it heard");
        assert_eq!(provisional.as_raw().state, BeatGridState::Provisional);
        assert!(
            provisional.as_raw().duration.is_none(),
            "an unknown length is absent rather than zero"
        );
        assert!(
            (provisional.as_raw().bpm - 120.0).abs() < 1e-6,
            "half-second beats are 120 bpm, got {}",
            provisional.as_raw().bpm
        );
        let seconds: Vec<f64> = provisional
            .as_raw()
            .beats
            .iter()
            .map(|beat| beat.at)
            .collect();
        assert!(
            seconds
                .iter()
                .enumerate()
                .all(|(index, at)| (at - 0.5 * index.to_f64().unwrap_or(f64::NAN)).abs() < 1e-9),
            "the markers stand on the source axis in media seconds: {seconds:?}"
        );
        assert_eq!(
            provisional
                .as_raw()
                .beats
                .iter()
                .map(|beat| beat.ordinal)
                .collect::<Vec<_>>(),
            (0..seconds.len().to_i64().unwrap_or(0)).collect::<Vec<_>>(),
            "the ordinals are the beats the music names, not array positions"
        );

        analyzers.settle();
        let ended = analyzers
            .snapshot(detector.as_mut(), true, Some(covered))
            .expect("key estimation succeeds");
        let settled = ended.grid().expect("the settled pass states its grid");
        assert_eq!(settled.as_raw().state, BeatGridState::Final);
        assert!(
            settled.as_raw().revision > provisional.as_raw().revision,
            "a later publication carries a later revision"
        );

        let document = serde_json::to_string(settled).expect("a grid serializes");
        let read_back: BeatGridModel =
            serde_json::from_str(&document).expect("a client reads the stored grid");
        assert_eq!(
            &read_back, settled,
            "what a server stores is what a client without an analyzer gets back"
        );
    }

    #[kithara::test]
    fn direct_intake_and_restore_keep_origins_separate_from_raw_coverage(
        analysis_silence: Vec<f32>,
    ) {
        let pools = pools();
        let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_waveform(NonZeroU32::MIN);
        let mut pass = builder
            .build(
                spec().sample_rate,
                "origin-track".into(),
                0,
                AnalysisDemand::ALL,
            )
            .expect("analysis buffers fit");
        let mut audio = chunk(&pools, &analysis_silence, 1024, 22_050);
        audio.meta.media_origin = Some(Duration::from_nanos(25_056_689));
        audio.meta.visible_origin = Some(Duration::from_nanos(11_995_465));
        assert_eq!(
            pass.push(&audio, &mut Extent::default(), None)
                .expect("key estimation succeeds"),
            Ingest::Accepted
        );
        assert_eq!(pass.visible_origin(), audio.meta.visible_origin);
        let chunk_frames = NonZeroU64::new(44_100).expect("resume chunk size is non-zero");
        let progress = pass
            .progress(None, false, chunk_frames, Some(100_000))
            .expect("key estimation succeeds");
        assert_eq!(progress.analysis().media_origin(), audio.meta.media_origin);
        assert_eq!(
            progress.analysis().coverage().iter().collect::<Vec<_>>(),
            [&(22_050..23_074)]
        );
        assert_eq!(progress.analysis().extent(), Some(100_000));
        let mut restored = builder
            .restore(&progress, chunk_frames)
            .expect("the pass resumes");
        assert_eq!(
            restored.visible_origin(),
            None,
            "the persisted raw extent does not invent the visible basis"
        );
        let after = restored
            .snapshot(None, false, progress.analysis().extent())
            .expect("key estimation succeeds");
        assert_eq!(after.media_origin(), audio.meta.media_origin);
        assert_eq!(after.coverage(), progress.analysis().coverage());
        assert_eq!(after.waveform(), progress.analysis().waveform());
    }

    #[kithara::test]
    fn unknown_origin_intake_still_publishes_raw_waveform_and_coverage(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut pass = waveform_pass(pools.clone(), NonZeroU32::MIN);
        let mut audio = chunk(&pools, &analysis_silence, 1024, 529);
        audio.meta.media_origin = None;
        audio.meta.visible_origin = None;
        assert_eq!(
            pass.push(&audio, &mut Extent::default(), None)
                .expect("key estimation succeeds"),
            Ingest::Accepted
        );
        let snapshot = pass
            .snapshot(None, false, Some(1553))
            .expect("key estimation succeeds");
        assert_eq!(snapshot.media_origin(), None);
        assert_eq!(
            snapshot.coverage().iter().collect::<Vec<_>>(),
            [&(529..1553)]
        );
        assert_eq!(snapshot.extent(), Some(1553));
        assert!(snapshot.waveform().is_some());
    }

    #[kithara::test]
    fn conflicting_original_clock_facts_are_refused_before_artifact_ingest(
        analysis_silence: Vec<f32>,
    ) {
        let pools = pools();
        let mut pass = waveform_pass(pools.clone(), NonZeroU32::MIN);
        let mut extent = Extent::default();
        let first = chunk(&pools, &analysis_silence, 1024, 22_050);
        assert_eq!(
            pass.push(&first, &mut extent, None)
                .expect("key estimation succeeds"),
            Ingest::Accepted
        );
        let before = pass
            .snapshot(None, false, None)
            .expect("key estimation succeeds");
        for (media_origin, visible_origin) in [
            (Some(Duration::from_millis(25)), Some(Duration::ZERO)),
            (Some(Duration::ZERO), Some(Duration::from_millis(12))),
        ] {
            let mut foreign = chunk(&pools, &analysis_silence, 1024, 44_100);
            foreign.meta.media_origin = media_origin;
            foreign.meta.visible_origin = visible_origin;
            assert_eq!(
                pass.push(&foreign, &mut extent, None)
                    .expect("key estimation succeeds"),
                Ingest::ForeignClock
            );
            let after = pass
                .snapshot(None, false, None)
                .expect("key estimation succeeds");
            assert_eq!(after.media_origin(), before.media_origin());
            assert_eq!(after.coverage(), before.coverage());
            assert_eq!(after.waveform(), before.waveform());
            extent.prove_end(0);
            assert_eq!(
                extent.frames(),
                Some(23_074),
                "refused audio did not extend the raw frontier"
            );
        }
    }

    #[kithara::test]
    fn producer_intake_keeps_original_facts_and_refuses_a_foreign_clock(
        analysis_silence: Vec<f32>,
    ) {
        let pools = pools();
        let mut pass = waveform_pass(pools.clone(), NonZeroU32::MIN);
        let mut extent = Extent::default();
        let (mut writer, mut reader) =
            crate::producer::ring::open(&pools, 64, 4).expect("ring fits");
        let mut out = pools.get::<f32>();
        let metadata = AudioChunkInfo {
            media_origin: Some(Duration::from_nanos(25_056_689)),
            visible_origin: Some(Duration::from_nanos(11_995_465)),
            frame_offset: 22_050,
            spec: spec(),
            ..Default::default()
        };
        assert!(writer.push(&metadata, &analysis_silence[..8]));
        let span = reader.pop(&mut out).expect("the first span is accepted");
        assert_eq!(
            pass.push_ingest(&out, span, &mut extent, None)
                .expect("key estimation succeeds"),
            Ingest::Accepted
        );
        let before = pass
            .snapshot(None, false, None)
            .expect("key estimation succeeds");
        assert_eq!(before.media_origin(), metadata.media_origin);
        assert_eq!(
            before.coverage().iter().collect::<Vec<_>>(),
            [&(22_050..22_054)]
        );
        for media_origin in [None, Some(Duration::from_millis(50))] {
            let info = AudioChunkInfo {
                media_origin,
                frame_offset: 44_100,
                ..metadata
            };
            assert!(writer.push(&info, &analysis_silence[..8]));
            let span = reader
                .pop(&mut out)
                .expect("the ring carries the source facts");
            let expected = if media_origin.is_none() {
                Ingest::Accepted
            } else {
                Ingest::ForeignClock
            };
            assert_eq!(
                pass.push_ingest(&out, span, &mut extent, None)
                    .expect("key estimation succeeds"),
                expected
            );
            assert_eq!(
                pass.snapshot(None, false, None)
                    .expect("key estimation succeeds")
                    .media_origin(),
                metadata.media_origin
            );
        }
        assert_eq!(
            pass.snapshot(None, false, None)
                .expect("key estimation succeeds")
                .coverage()
                .iter()
                .collect::<Vec<_>>(),
            [&(22_050..22_054), &(44_100..44_104)]
        );
    }

    #[kithara::test]
    fn a_foreign_visible_clock_cannot_supply_an_unknown_media_origin(analysis_silence: Vec<f32>) {
        let pools = pools();
        let mut pass = waveform_pass(pools.clone(), NonZeroU32::MIN);
        let mut first = chunk(&pools, &analysis_silence, 1024, 529);
        first.meta.media_origin = None;
        assert_eq!(
            pass.push(&first, &mut Extent::default(), None)
                .expect("key estimation succeeds"),
            Ingest::Accepted
        );
        let before = pass
            .snapshot(None, false, None)
            .expect("key estimation succeeds");
        let mut foreign = chunk(&pools, &analysis_silence, 1024, 22_050);
        foreign.meta.media_origin = Some(Duration::from_nanos(25_056_689));
        foreign.meta.visible_origin = Some(Duration::from_millis(12));
        assert_eq!(
            pass.push(&foreign, &mut Extent::default(), None)
                .expect("key estimation succeeds"),
            Ingest::ForeignClock
        );
        assert_eq!(
            pass.snapshot(None, false, None)
                .expect("key estimation succeeds")
                .media_origin(),
            None
        );
        assert_eq!(
            pass.snapshot(None, false, None)
                .expect("key estimation succeeds")
                .coverage(),
            before.coverage()
        );
        foreign.meta.visible_origin = first.meta.visible_origin;
        assert_eq!(
            pass.push(&foreign, &mut Extent::default(), None)
                .expect("key estimation succeeds"),
            Ingest::Accepted
        );
        assert_eq!(
            pass.snapshot(None, false, None)
                .expect("key estimation succeeds")
                .media_origin(),
            foreign.meta.media_origin
        );
    }

    #[kithara::test(native)]
    fn runtime_beat_detector_failure_fails_the_pass(analysis_silence: Vec<f32>) {
        let pools = pools();
        let failing = Unimock::new(BeatDetectorMock.next_call(matching!(_)).answers(&|_, _| {
            Err(kithara_beat::BeatDetectError::Detect {
                reason: "injected runtime failure".to_owned(),
            })
        }));
        let mut builder = AnalyzerBuilder::<RubatoBackend, _>::new(pools.clone())
            .with_beat_detector(Box::new(failing), GridParams::default());
        let mut detector = builder.take_detector().expect("mock detector init");
        let mut analyzers = builder
            .build(
                spec().sample_rate,
                "track-fail".into(),
                0,
                AnalysisDemand::ALL,
            )
            .expect("analysis buffers fit the test region");
        let pushed = analyzers.push(
            &chunk(&pools, &analysis_silence, 8192, 0),
            &mut Extent::default(),
            detector.as_mut(),
        );
        let outcome = match pushed {
            Err(error) => Err(error),
            Ok(_) => analyzers.snapshot(detector.as_mut(), true, Some(8192)),
        };
        assert!(matches!(outcome, Err(crate::PassError::Beat(_))));
    }

    #[kithara::test(native, cfg(feature = "analysis-energy"))]
    fn energy_step_ms_snaps_against_actual_sample_rate_without_overflow() {
        use crate::slots::waveform::energy_windows_for_rate;

        let rate_48k = NonZeroU32::new(48_000).expect("rate");
        let rate_44k = NonZeroU32::new(44_100).expect("rate");
        assert_eq!(
            energy_windows_for_rate(NonZeroU32::new(250).expect("ms"), 3_072, rate_48k).get(),
            4
        );
        assert_eq!(
            energy_windows_for_rate(NonZeroU32::new(100).expect("ms"), 3_072, rate_44k).get(),
            1
        );
        assert!(energy_windows_for_rate(NonZeroU32::MAX, 3_072, rate_48k).get() >= 1);
    }

    #[kithara::test(native, cfg(feature = "analysis-loudness"))]
    fn bounds_only_pass_omits_loudness_summary_and_fingerprint() {
        let pools = pools();
        let mut analyzers = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_bounds()
            .build(
                spec().sample_rate,
                "bounds-only".into(),
                0,
                AnalysisDemand::ALL,
            )
            .expect("bounds pass builds");
        let loud = vec![0.5_f32; 8192 * 2];
        analyzers
            .push(&chunk(&pools, &loud, 8192, 0), &mut Extent::default(), None)
            .expect("bounds ingest succeeds");
        let snapshot = analyzers
            .snapshot(None, true, Some(8192))
            .expect("bounds snapshot succeeds");
        assert!(snapshot.active_bounds().is_some());
        assert!(snapshot.fingerprint().bounds().is_some());
        assert!(snapshot.loudness().is_none());
        assert!(snapshot.fingerprint().loudness().is_none());
    }

    #[kithara::test(
        native,
        cfg(all(feature = "analysis-energy", feature = "analysis-loudness"))
    )]
    fn energy_step_ms_checkpoint_resumes_and_energy_bounds_omits_loudness_resume() {
        let pools = pools();
        let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
            .with_energy_step_ms(NonZeroU32::new(250).expect("ms"))
            .with_bounds();
        assert!(!builder.resume_shape().loudness);
        let chunk_frames = NonZeroU64::new(8192).expect("chunk frames");
        let mut pass = builder
            .build(
                spec().sample_rate,
                "energy-resume".into(),
                0,
                AnalysisDemand::ALL,
            )
            .expect("energy pass builds");
        let loud = vec![0.5_f32; 8192 * 2];
        pass.push(&chunk(&pools, &loud, 8192, 0), &mut Extent::default(), None)
            .expect("energy ingest succeeds");
        let progress = pass
            .progress(None, false, chunk_frames, Some(16_384))
            .expect("checkpoint builds");
        assert_eq!(progress.analysis().fingerprint(), &builder.fingerprint());
        let restored = builder
            .restore(&progress, chunk_frames)
            .expect("energy_step_ms checkpoint restores cleanly");
        assert_eq!(restored.covered_frames(), 8192);
    }
}
