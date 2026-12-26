use std::{
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    ops::Range,
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::time::Duration;
use kithara_resampler::ResamplerBackend;
#[cfg(feature = "analysis-beat")]
use kithara_signal::AudioSpec;
use kithara_signal::{AudioChunk, ChannelLayout, FrameCoverage};
use num_traits::cast::ToPrimitive;
use rangemap::RangeSet;
use tracing::warn;

use super::{AnalysisFingerprint, AnalysisToken, Extent, PassError, TrackAnalysis};
use crate::{
    AnalysisProgress, BeatSnapshot, BeatState, BlobError,
    progress::{AnalysisResume, ResumeState},
    slots::{
        Intake, Opens,
        beat::{self, Slot},
        key, loudness, waveform,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Ingest {
    Accepted,
    Covered,
    Deferred,
    ForeignRate,
    ForeignClock,
    ForeignLayout,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct TrackAnalyzers<B, S>
where
    B: ResamplerBackend,
{
    pub(super) fingerprint: AnalysisFingerprint,
    pub(super) token: AnalysisToken,
    pub(super) source_sample_rate: NonZeroU32,
    pub(super) media_origin: Option<Duration>,
    #[field(get, copy, vis = "pub(crate)")]
    pub(super) visible_origin: Option<Duration>,
    pub(super) pools: PoolRegion<S>,
    #[field(get, vis = "pub(crate)")]
    pub(super) coverage: RangeSet<u64>,
    pub(super) beat: Slot<B>,
    pub(super) waveform: waveform::Slot,
    pub(super) key: key::Slot,
    pub(super) loudness: loudness::Slot,
    pub(super) settled: bool,
    pub(super) revision: u64,
}

impl<B, S> TrackAnalyzers<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32>,
{
    pub(crate) fn analysed(&self) -> &RangeSet<u64> {
        self.beat.coverage(&self.coverage)
    }

    fn beat_state(&self) -> BeatState {
        let analysed = self.analysed();
        let taken = self.coverage.iter().all(|run| analysed.covers(run));
        if self.settled && taken {
            BeatState::Final
        } else {
            BeatState::Provisional
        }
    }

    pub(crate) fn covered_frames(&self) -> u64 {
        self.coverage.frames()
    }

    /// Whether a layout-sensitive artifact refuses `layout`, decided before any state changes.
    fn foreign_layout(&self, layout: ChannelLayout, range: &Range<u64>) -> bool {
        let foreign =
            !waveform::accepts_layout(&self.waveform, layout) || !self.loudness.accepts(layout);
        if foreign {
            warn!(
                ?layout,
                ?range,
                "analysis: range layout differs from the pass layout; range dropped"
            );
        }
        foreign
    }

    fn ingest(
        &mut self,
        pcm: &[f32],
        layout: ChannelLayout,
        range: Range<u64>,
        opens: Opens,
        extent: &mut Extent,
        detector: Option<&mut beat::Detector>,
    ) -> Result<Ingest, PassError> {
        if !range.is_empty() {
            waveform::latch_layout(&mut self.waveform, layout);
            self.loudness.latch(layout);
        }
        let channels =
            NonZeroUsize::new(usize::from(layout.channels())).unwrap_or(NonZeroUsize::MIN);
        let seen = self.coverage.covers(&range);
        let weighted_before = self.loudness.weighted_next();
        let needs_loudness = !seen || self.loudness.needs_weighted(&range);
        if needs_loudness {
            self.loudness
                .push(&self.pools, pcm, range.clone(), &self.coverage)?;
        }
        let loudness_grew = self.loudness.weighted_next() != weighted_before;
        extent.deliver(&range);
        if !seen {
            self.coverage.insert(range.clone());
            waveform::push(
                &mut self.waveform,
                &self.pools,
                pcm,
                channels.get(),
                range.start,
            )?;
            self.key.push(&self.pools, pcm, channels, range.start)?;
        }
        let analysed = self.beat.coverage(&self.coverage).covers(&range);
        let took = self.beat.push(
            &self.pools,
            pcm,
            channels.get(),
            range.start,
            opens,
            detector,
        );
        tracing::debug!(
            ?range,
            seen,
            loudness_grew,
            beat_took = took,
            coverage = ?self.coverage,
            beat_coverage = ?self.beat.coverage(&RangeSet::new()),
            "analysis: PCM admission completed"
        );
        if took || !seen || loudness_grew {
            return Ok(Ingest::Accepted);
        }
        if analysed {
            return Ok(Ingest::Covered);
        }
        Ok(Ingest::Deferred)
    }

    pub(crate) fn prepare_detection(&mut self, trailing: bool) -> Option<beat::DetectRequest> {
        self.beat.prepare_detection(&self.pools, trailing)
    }

    pub(crate) fn progress(
        &mut self,
        detector: Option<&mut beat::Detector>,
        ending: bool,
        chunk_frames: NonZeroU64,
        extent: Option<u64>,
    ) -> Result<AnalysisProgress, PassError> {
        let analysis = self.snapshot(detector, ending, extent)?;
        let resume = if analysis.is_settled() {
            None
        } else {
            let waveform = waveform::write_resume(&self.waveform);
            let beat = self.beat.write_resume();
            let key = self.key.write_resume();
            #[cfg(feature = "analysis-energy")]
            let energy = self.waveform.write_energy_resume();
            #[cfg(not(feature = "analysis-energy"))]
            let energy: Option<Vec<u8>> = None;
            let loudness = self.loudness.write_resume();
            Some(AnalysisResume::capture(
                chunk_frames,
                waveform.as_deref(),
                beat.as_deref(),
                key.as_deref(),
                energy.as_deref(),
                loudness.as_deref(),
            ))
        };
        Ok(AnalysisProgress::new(analysis, resume))
    }

    pub(crate) fn push(
        &mut self,
        chunk: &AudioChunk,
        extent: &mut Extent,
        detector: Option<&mut beat::Detector>,
    ) -> Result<Ingest, PassError> {
        let rate = chunk.spec().sample_rate;
        if rate != self.source_sample_rate {
            warn!(
                axis = self.source_sample_rate.get(),
                rate = rate.get(),
                "analysis: chunk rate differs from the pass axis; range dropped"
            );
            return Ok(Ingest::ForeignRate);
        }
        let layout = chunk.spec().layout;
        let channels = usize::from(layout.channels());
        let frames = u64::from(chunk.meta.frames);
        let end = chunk
            .meta
            .frame_offset
            .checked_add(frames)
            .ok_or(BlobError::Corrupt)?;
        let range = chunk.meta.frame_offset..end;
        if self.foreign_layout(layout, &range) {
            return Ok(Ingest::ForeignLayout);
        }
        let whole_samples = if channels == 0 {
            if frames != 0 || !chunk.samples.is_empty() {
                return Err(BlobError::Corrupt.into());
            }
            0
        } else {
            let whole_frames = chunk.samples.len() / channels;
            if u64::try_from(whole_frames).ok() != Some(frames) {
                return Err(BlobError::Corrupt.into());
            }
            whole_frames * channels
        };
        let pcm = &chunk.samples[..whole_samples];
        self.loudness.validate_input(pcm, &range)?;
        if let Err(reason) =
            self.take_origins(&range, chunk.meta.media_origin, chunk.meta.visible_origin)
        {
            return Ok(reason);
        }
        self.ingest(pcm, layout, range, Opens::Run, extent, detector)
    }

    pub(crate) fn push_ingest(
        &mut self,
        pcm: &[f32],
        span: crate::producer::ring::Span,
        extent: &mut Extent,
        detector: Option<&mut beat::Detector>,
    ) -> Result<Ingest, PassError> {
        let channels = usize::from(span.spec.channels());
        if channels == 0 || !pcm.len().is_multiple_of(channels) {
            return Err(BlobError::Corrupt.into());
        }
        let frames = (pcm.len() / channels).to_u64().ok_or(BlobError::TooLarge)?;
        let range = span.start..span.start.checked_add(frames).ok_or(BlobError::TooLarge)?;
        if self.foreign_layout(span.spec.layout, &range) {
            return Ok(Ingest::ForeignLayout);
        }
        self.loudness.validate_input(pcm, &range)?;
        if let Err(reason) = self.take_origins(&range, span.media_origin, span.visible_origin) {
            return Ok(reason);
        }
        self.ingest(
            pcm,
            span.spec.layout,
            range,
            Opens::Extends,
            extent,
            detector,
        )
    }

    pub(crate) fn restore(
        &mut self,
        analysis: &TrackAnalysis,
        resume: ResumeState,
        chunk_frames: NonZeroU64,
    ) -> Result<(), BlobError> {
        if analysis.is_settled()
            || analysis.source_sample_rate() != self.source_sample_rate
            || analysis.token() != &self.token
            || analysis.fingerprint() != &self.fingerprint
            || resume.chunk_frames != chunk_frames
        {
            return Err(BlobError::Corrupt);
        }
        waveform::restore(
            &mut self.waveform,
            &self.pools,
            resume.waveform,
            analysis.coverage(),
            analysis.extent(),
        )?;
        self.beat.restore(&self.pools, resume.beat)?;
        self.key.restore(&self.pools, resume.key)?;
        #[cfg(feature = "analysis-energy")]
        {
            if let Some(energy) = &resume.energy {
                energy.validate_snapshot(analysis)?;
            }
            self.waveform.restore_energy(resume.energy)?;
        }
        #[cfg(not(feature = "analysis-energy"))]
        if resume.energy.is_some() {
            return Err(BlobError::Corrupt);
        }
        self.loudness.restore(resume.loudness, analysis)?;
        self.coverage = analysis.coverage().clone();
        self.media_origin = analysis.media_origin();
        self.settled = false;
        Ok(())
    }

    pub(crate) const fn settle(&mut self) {
        self.settled = true;
    }

    pub(crate) fn snapshot(
        &mut self,
        detector: Option<&mut beat::Detector>,
        ending: bool,
        extent: Option<u64>,
    ) -> Result<TrackAnalysis, PassError> {
        let key = self.key.snapshot(self.settled, extent)?;
        self.revision = self.revision.saturating_add(1);

        let waveform = waveform::snapshot(&mut self.waveform, extent)?;
        #[cfg(feature = "analysis-energy")]
        let (energy, bounds) = (self.waveform.energy(extent)?, self.waveform.bounds(extent)?);
        #[cfg(not(feature = "analysis-energy"))]
        let (energy, bounds) = (None, None);
        let finalized = extent.filter(|end| self.settled && self.coverage.covers(&(0..*end)));
        let local_peak_rms = self
            .loudness
            .local_snapshot(extent.filter(|_| self.settled))?;
        let loudness = self.loudness.snapshot(&self.pools, finalized)?;
        let bounds = bounds.or(self.loudness.bounds()?);
        let state = self.beat_state();
        let beat = self
            .beat
            .snapshot(&self.pools, detector, ending, extent)
            .map(|out| {
                let mut beat = BeatSnapshot::new(out.artifact, state, out.unanalysed);
                beat.set_observations(Some(out.observations));
                beat
            });

        Ok(TrackAnalysis::builder()
            .token(self.token.clone())
            .revision(self.revision)
            .source_sample_rate(self.source_sample_rate)
            .maybe_media_origin(self.media_origin)
            .maybe_extent(extent)
            .coverage(self.coverage.clone())
            .fingerprint(self.fingerprint.clone())
            .settled(self.settled)
            .maybe_waveform(waveform)
            .maybe_key(key)
            .maybe_energy(energy)
            .maybe_active_bounds(bounds)
            .maybe_weighted_loudness(self.loudness.weighted_snapshot()?)
            .maybe_local_peak_rms(local_peak_rms)
            .maybe_loudness(loudness)
            .maybe_beat(beat)
            .build())
    }

    fn take_origins(
        &mut self,
        range: &Range<u64>,
        media_origin: Option<Duration>,
        visible_origin: Option<Duration>,
    ) -> Result<(), Ingest> {
        if self
            .media_origin
            .zip(media_origin)
            .is_some_and(|(original, offered)| original != offered)
            || self
                .visible_origin
                .zip(visible_origin)
                .is_some_and(|(original, offered)| original != offered)
        {
            warn!(
                original_media_origin = ?self.media_origin,
                original_visible_origin = ?self.visible_origin,
                ?media_origin,
                ?visible_origin,
                "analysis: original source clock facts differ; range dropped"
            );
            return Err(Ingest::ForeignClock);
        }
        let media_origin = self.media_origin.or(media_origin);
        let local_origin = if self.fingerprint.local_peak_rms().is_some() {
            let frame = media_origin
                .and_then(|time| crate::artifact::local::media_frame(self.source_sample_rate, time))
                .ok_or(Ingest::ForeignClock)?;
            Some(frame)
        } else {
            None
        };
        let first = self.coverage.is_empty() && !range.is_empty();
        self.validate_ordered_range(range, local_origin, first)?;
        let visible_origin = self.visible_origin.or(visible_origin);
        #[cfg(feature = "analysis-beat")]
        if let Some(origin) = visible_origin {
            let Ok(frame) = AudioSpec::new(ChannelLayout::unspecified(1), self.source_sample_rate)
                .frame_at(origin)
            else {
                return Err(Ingest::ForeignClock);
            };
            if !self.beat.observe_origin(frame) {
                return Err(Ingest::ForeignClock);
            }
        }
        if let Some(frame) = local_origin {
            self.loudness
                .set_origin(frame, first.then_some(range.start));
        }
        self.media_origin = media_origin;
        self.visible_origin = visible_origin;
        Ok(())
    }

    fn validate_ordered_range(
        &self,
        range: &Range<u64>,
        local_origin: Option<u64>,
        first: bool,
    ) -> Result<(), Ingest> {
        if let Some(next) = self.ordered_next() {
            let raw_prefix = self.coverage.get(&0).map_or(0, |run| run.end);
            let weighted_next = self.loudness.weighted_next();
            let extends_raw =
                range.start <= weighted_next.map_or(raw_prefix, |cursor| cursor.min(raw_prefix));
            let extends_local = local_origin.is_some_and(|origin| {
                if first {
                    return range.start <= origin;
                }
                self.coverage
                    .iter()
                    .next_back()
                    .is_some_and(|tail| range.start <= next && range.end >= tail.start)
            });
            let admitted = extends_raw
                || extends_local
                || (self.coverage.covers(range)
                    && weighted_next.is_none_or(|cursor| range.end <= cursor));
            if !admitted {
                return Err(Ingest::Deferred);
            }
        }
        Ok(())
    }

    delegate::delegate! {
        to self.beat {
            pub(crate) fn apply_detection(&mut self, output: beat::DetectOutput);
            #[call(intake)]
            pub(crate) fn beat_intake(&self) -> Intake;
        }
        to self.loudness {
            pub(crate) fn ordered_next(&self) -> Option<u64>;
            pub(crate) fn weighted_next(&self) -> Option<u64>;
        }
    }
}
