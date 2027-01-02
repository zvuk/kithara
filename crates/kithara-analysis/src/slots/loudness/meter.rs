use std::{
    collections::BTreeMap,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_dsp::{
    deinterleave_channel_major,
    filter::{Biquad, Coefficients, FilterError},
    sum_squares,
};
use kithara_signal::{ChannelLayout, FrameCoverage, Speakers};
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use self::consts::HISTORY;
use super::{
    local::LocalStream,
    oversample::{LOOKAHEAD, Oversampler, TAPS},
    weighted::{self, WeightedStream},
};
use crate::{
    ActiveBounds, BlobError, LoudnessSummary, PassError, WeightedLoudness, WeightedPreparation,
    artifact::weighted::{segment_index, segment_range},
    blob::{Writer, energy::write_layout},
    consts::ACTIVE_THRESHOLD_DBFS,
    progress::LoudnessResume,
};

mod consts {
    pub(super) const RADIUS: usize = super::LOOKAHEAD;
    pub(super) const HISTORY: usize = super::TAPS - 1;
}

/// BS.1770-4 gated loudness and 4x true peak over position-addressed PCM,
/// measured per 100 ms source segment whatever order the source arrives in.
pub(crate) struct LoudnessAnalyzer {
    retained: BTreeMap<u64, Vec<f32>>,
    segments: BTreeMap<u64, Segment>,
    layout: Option<ChannelLayout>,
    run: Option<Run>,
    measured: RangeSet<u64>,
    true_peak: TruePeak,
    k_weighting: [Coefficients<f64>; 2],
    bounds: bool,
    sample_rate: NonZeroU32,
    weighted: Option<WeightedStream>,
    /// Last true-peak taps, kept so a resumed ordered pass does not invent them.
    prepared_lead: Vec<f32>,
    pub(super) local: Option<LocalStream>,
    pub(super) summary: bool,
}

#[derive(Default)]
struct Segment {
    k_power: f64,
    raw_power: f64,
    frames: u32,
}

struct Run {
    filter: Biquad,
    next: u64,
}

/// Peak of the shared four-phase reconstruction filter.
#[derive(Clone)]
struct TruePeak {
    filter: Oversampler,
    peak: f64,
}

/// Admission and measurement of source frames.
impl LoudnessAnalyzer {
    pub(crate) fn new(rate: NonZeroU32, bounds: bool) -> Self {
        Self {
            bounds,
            retained: BTreeMap::new(),
            segments: BTreeMap::new(),
            layout: None,
            run: None,
            measured: RangeSet::new(),
            true_peak: TruePeak::default(),
            k_weighting: weighted::coefficients(f64::from(rate.get())),
            sample_rate: rate,
            weighted: None,
            prepared_lead: Vec::new(),
            local: None,
            summary: true,
        }
    }

    /// Select ordered native K measurement. Call this before any source is admitted.
    pub(crate) fn prepare_weighted(&mut self, preparation: WeightedPreparation) {
        self.prepared_lead.clear();
        self.weighted = Some(WeightedStream::prepare(self.sample_rate, preparation));
    }

    /// Next raw source frame for an ordered K or local pass.
    #[must_use]
    pub(crate) fn ordered_next(&self) -> Option<u64> {
        self.local
            .as_ref()
            .map(LocalStream::cursor)
            .or_else(|| self.weighted.as_ref().map(WeightedStream::cursor))
    }

    #[must_use]
    pub(crate) fn weighted_next(&self) -> Option<u64> {
        self.weighted.as_ref().map(WeightedStream::cursor)
    }

    #[must_use]
    pub(crate) fn needs_weighted(&self, range: &Range<u64>) -> bool {
        self.weighted
            .as_ref()
            .is_some_and(|stream| range.start <= stream.cursor() && range.end > stream.cursor())
    }

    pub(crate) fn validate_input(&self, pcm: &[f32], range: &Range<u64>) -> Result<(), PassError> {
        if (self.local.is_some() || self.summary || self.bounds)
            && !range.is_empty()
            && pcm.iter().any(|sample| !sample.is_finite())
        {
            return if self.local.is_some() {
                Err(BlobError::Corrupt.into())
            } else {
                Err(FilterError::Parameters.into())
            };
        }
        if self.local.is_some() && range.end > crate::consts::LOCAL_MAX_SOURCE_FRAMES {
            return Err(BlobError::TooLarge.into());
        }
        Ok(())
    }

    /// Un-gated powers for the ordered prefix, once its native layout is known.
    ///
    /// # Errors
    /// Returns corruption when a completed summary is not finite.
    pub(crate) fn weighted_snapshot(&self) -> Result<Option<WeightedLoudness>, BlobError> {
        let Some((stream, layout)) = self.weighted.as_ref().zip(self.layout) else {
            return Ok(None);
        };
        stream.snapshot(layout).map(Some)
    }

    pub(crate) fn accepts(&self, layout: ChannelLayout) -> bool {
        layout.channels() > 0 && self.layout.is_none_or(|fixed| fixed == layout)
    }

    fn accumulate(
        &mut self,
        planes: &[&mut [f32]],
        weight_of: impl Fn(usize) -> f64,
        from: u64,
        Range { mut start, end }: Range<u64>,
        add: impl Fn(&mut Segment, u32, f64),
    ) -> Result<(), BlobError> {
        let rate = u64::from(self.sample_rate.get());
        while start < end {
            let index = segment_index(start, rate).ok_or(BlobError::TooLarge)?;
            let stop = end.min(segment_range(index, rate).ok_or(BlobError::TooLarge)?.end);
            let (low, high) = (frame_index(start - from)?, frame_index(stop - from)?);
            let power = planes
                .iter()
                .enumerate()
                .map(|(channel, plane)| {
                    plane
                        .get(low..high)
                        .map(|part| weight_of(channel) * f64::from(sum_squares(part)))
                        .ok_or(BlobError::Corrupt)
                })
                .sum::<Result<f64, BlobError>>()?;
            let frames = u32::try_from(high - low).map_err(|_| BlobError::TooLarge)?;
            add(self.segments.entry(index).or_default(), frames, power);
            start = stop;
        }
        Ok(())
    }

    fn filter(&self, lanes: NonZeroUsize) -> Result<Biquad, FilterError> {
        let mut filter = Biquad::new(lanes, NonZeroUsize::MIN.saturating_add(1))?;
        for (section, coefficients) in self.k_weighting.iter().enumerate() {
            filter.retune(section, *coefficients)?;
        }
        Ok(filter)
    }

    fn gather(
        &self,
        Range { start, end }: Range<u64>,
        channels: usize,
        out: &mut [f32],
    ) -> Result<(), BlobError> {
        let first = self
            .retained
            .range(..=start)
            .next_back()
            .map_or(start, |(at, _)| *at);
        let mut cursor = start;
        for (&at, block) in self.retained.range(first..end) {
            let stop = at + frame_count(block.len() / channels)?;
            if stop <= cursor {
                continue;
            }
            if at > cursor {
                break;
            }
            let stop = stop.min(end);
            let source = block
                .get(frame_index(cursor - at)? * channels..frame_index(stop - at)? * channels)
                .ok_or(BlobError::Corrupt)?;
            let offset = frame_index(cursor - start)? * channels;
            out.get_mut(offset..offset + source.len())
                .ok_or(BlobError::Corrupt)?
                .copy_from_slice(source);
            cursor = stop;
        }
        if cursor == end {
            Ok(())
        } else {
            Err(BlobError::Corrupt)
        }
    }

    pub(crate) fn latch(&mut self, layout: ChannelLayout) {
        self.layout.get_or_insert(layout);
    }

    /// Source frames read before `start`: the segment the filters settle
    /// over, or only the true-peak history when `cached` filters stand there.
    fn lead(&self, start: u64, cached: bool) -> u64 {
        let context = start.min(u64::from(self.sample_rate.get().div_ceil(10)));
        if cached {
            context.min(u64::try_from(HISTORY).unwrap_or(u64::MAX))
        } else {
            context
        }
    }

    /// Measure source frames `span` from the retained segment before them.
    /// The K-weighting filters forget their state well within one segment,
    /// so a measured frame depends on no source earlier than that.
    fn measure<S>(
        &mut self,
        pools: &PoolRegion<S>,
        layout: ChannelLayout,
        span: Range<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let channels = usize::from(layout.channels());
        let cached = self.run.take().filter(|run| run.next == span.start);
        let from = span.start - self.lead(span.start, cached.is_some());
        let frames = frame_index(span.end - from)?;
        let mut samples = pools
            .get_with_len::<f32>(channels * frames)
            .map_err(BlobError::from)?;
        self.read(pools, channels, from..span.end, &mut samples)?;
        let mut planes: Vec<&mut [f32]> = samples.chunks_exact_mut(frames).collect();
        self.true_peak
            .scan(pools, &planes, frame_index(span.start - from)?, from == 0)?;
        self.accumulate(
            &planes,
            |_| 1.0,
            from,
            span.clone(),
            |sums, _, power| {
                sums.raw_power += power;
            },
        )?;
        self.weigh(&mut planes, cached, layout, from, span)
    }

    fn retain(&mut self, at: u64, pcm: &[f32], channels: usize) -> Result<(), BlobError> {
        match self.retained.range_mut(..at).next_back() {
            Some((&start, block)) if start + frame_count(block.len() / channels)? == at => {
                block.extend_from_slice(pcm);
            }
            _ => {
                self.retained.insert(at, pcm.to_vec());
            }
        }
        Ok(())
    }

    /// Keep the raw frames an unmeasured frame still needs: the frame itself
    /// and the segment of source before it. A block that is mostly needed
    /// stays whole, so trimming copies each frame a bounded number of times.
    fn prune(&mut self, channels: usize) -> Result<(), BlobError> {
        let context = u64::from(self.sample_rate.get().div_ceil(10));
        let Some(first) = self.retained.keys().next().copied() else {
            return Ok(());
        };
        let mut end = first;
        for (start, block) in &self.retained {
            end = end.max(start + frame_count(block.len() / channels)?);
        }
        let mut keep = RangeSet::new();
        for gap in self.measured.gaps(&(first..end + context)) {
            keep.insert(gap.start.saturating_sub(context)..gap.end);
        }
        if keep.covers(&(first..end)) {
            return Ok(());
        }
        let mut trim: Vec<(u64, u64)> = Vec::new();
        for (&start, block) in &self.retained {
            let stop = start + frame_count(block.len() / channels)?;
            let needed: u64 = keep
                .overlapping(&(start..stop))
                .map(|part| part.end.min(stop) - part.start.max(start))
                .sum();
            if 2 * needed < stop - start {
                trim.push((start, stop));
            }
        }
        for (start, stop) in trim {
            let block = self.retained.remove(&start).ok_or(BlobError::Corrupt)?;
            for part in keep.overlapping(&(start..stop)) {
                let (from, to) = (part.start.max(start), part.end.min(stop));
                let kept = block
                    .get(frame_index(from - start)? * channels..frame_index(to - start)? * channels)
                    .ok_or(BlobError::Corrupt)?;
                self.retained.insert(from, kept.to_vec());
            }
        }
        Ok(())
    }

    /// Take interleaved `pcm` at source frame `range.start`; frames already in
    /// `coverage` keep their earlier measurement. A frame is measured once the
    /// segment before it, or everything from frame zero, has arrived.
    pub(crate) fn push<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        Range { start: at, .. }: Range<u64>,
        coverage: &RangeSet<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let Some(layout) = self.layout else {
            return Ok(());
        };
        if let Some(local) = &mut self.local {
            local.push(pcm, at, layout, &self.true_peak.filter)?;
        }
        if !self.summary && !self.bounds {
            return Ok(());
        }
        if let Some(stream) = &self.weighted {
            let cursor = stream.cursor();
            if self.local.is_some() && at > cursor {
                return Ok(());
            }
            return self.push_prepared(pools, pcm, at, cursor);
        }
        self.push_local(pools, pcm, at, coverage, layout)
    }

    fn push_local<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        at: u64,
        coverage: &RangeSet<u64>,
        layout: ChannelLayout,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let channels = usize::from(layout.channels());
        let frames = pcm.len().checked_div(channels).unwrap_or(0);
        if frames == 0 {
            return Ok(());
        }
        if pcm.iter().any(|sample| !sample.is_finite()) {
            return Err(FilterError::Parameters.into());
        }
        let end = at + frame_count(frames)?;
        let mut delivered = coverage.clone();
        for gap in coverage.gaps(&(at..end)) {
            let part = pcm
                .get(frame_index(gap.start - at)? * channels..frame_index(gap.end - at)? * channels)
                .ok_or(BlobError::Corrupt)?;
            self.retain(gap.start, part, channels)?;
            delivered.insert(gap);
        }
        let context = u64::from(self.sample_rate.get().div_ceil(10));
        let reach = end + context;
        let mut due = RangeSet::new();
        for run in delivered.overlapping(&(at..reach)) {
            let first = if run.start == 0 {
                0
            } else {
                run.start + context
            };
            let span = first.max(at)..run.end.min(reach);
            if span.start < span.end {
                due.extend(self.measured.gaps(&span));
            }
        }
        for span in due.iter() {
            self.measure(pools, layout, span.clone())?;
        }
        self.prune(channels)?;
        Ok(())
    }
}

/// Continuous source prefixes retain one causal K state across chunk boundaries.
impl LoudnessAnalyzer {
    fn admit_frame(&mut self, frame: u64, k_power: f64, raw_power: f64) -> Result<(), BlobError> {
        let index =
            segment_index(frame, u64::from(self.sample_rate.get())).ok_or(BlobError::TooLarge)?;
        let sums = self.segments.entry(index).or_default();
        sums.frames = sums.frames.checked_add(1).ok_or(BlobError::TooLarge)?;
        sums.k_power += k_power;
        sums.raw_power += raw_power;
        Ok(())
    }

    /// Ordered samples from `at`. An island is refused so the filter is not reset.
    fn push_prepared<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        at: u64,
        cursor: u64,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let Some(layout) = self.layout else {
            return Ok(());
        };
        let channels = usize::from(layout.channels());
        let frames = pcm.len().checked_div(channels).unwrap_or(0);
        if frames == 0 {
            return Ok(());
        }
        if pcm.iter().any(|sample| !sample.is_finite()) {
            return Err(FilterError::Parameters.into());
        }
        let end = at + frame_count(frames)?;
        if at > cursor {
            return Err(FilterError::Parameters.into());
        }
        if cursor >= end {
            return Ok(());
        }
        let pcm = pcm
            .get(frame_index(cursor - at)? * channels..frame_index(end - at)? * channels)
            .ok_or(BlobError::Corrupt)?;
        self.scan_prepared_peak(pools, channels, pcm)?;
        let mut frame = cursor;
        for input in pcm.chunks_exact(channels) {
            self.observe_frame(layout, input, frame)?;
            frame = frame.saturating_add(1);
        }
        self.measured.insert(cursor..frame);
        Ok(())
    }

    fn observe_frame(
        &mut self,
        layout: ChannelLayout,
        input: &[f32],
        frame: u64,
    ) -> Result<(), PassError> {
        let (raw, weighted_power, sum) = self
            .weighted
            .as_mut()
            .ok_or(FilterError::Parameters)?
            .filter_frame(input, |channel| weight(layout, channel))?;
        let mean = sum / f64::from(layout.channels());
        self.admit_frame(frame, weighted_power, raw)?;
        self.weighted
            .as_mut()
            .ok_or(FilterError::Parameters)?
            .observe(mean)?;
        Ok(())
    }

    fn scan_prepared_peak<S>(
        &mut self,
        pools: &PoolRegion<S>,
        channels: usize,
        pcm: &[f32],
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let lead_frames = HISTORY;
        let frames = pcm.len() / channels;
        let total = lead_frames + frames;
        if total == 0 {
            return Ok(());
        }
        let mut interleaved = pools
            .get_with_len::<f32>(channels * total)
            .map_err(BlobError::from)?;
        interleaved[..lead_frames * channels].fill(0.0);
        let offset = (lead_frames * channels)
            .checked_sub(self.prepared_lead.len())
            .ok_or(BlobError::Corrupt)?;
        interleaved[offset..lead_frames * channels].copy_from_slice(&self.prepared_lead);
        interleaved[lead_frames * channels..].copy_from_slice(pcm);
        let mut planar = pools
            .get_with_len::<f32>(channels * total)
            .map_err(BlobError::from)?;
        let lanes = NonZeroUsize::new(channels).ok_or(FilterError::Shape)?;
        let stride = NonZeroUsize::new(total).ok_or(FilterError::Shape)?;
        deinterleave_channel_major(&interleaved, lanes, &mut planar, stride, 0..total);
        let planes: Vec<&mut [f32]> = planar.chunks_exact_mut(total).collect();
        self.true_peak.scan(pools, &planes, lead_frames, false)?;
        let keep = HISTORY.min(self.prepared_lead.len() / channels + frames);
        let from = (total - keep) * channels;
        self.prepared_lead.clear();
        self.prepared_lead.extend_from_slice(&interleaved[from..]);
        Ok(())
    }
}

/// Retained range-local context seeds filters when a run starts after a source gap.
impl LoudnessAnalyzer {
    fn read<S>(
        &self,
        pools: &PoolRegion<S>,
        channels: usize,
        span: Range<u64>,
        out: &mut [f32],
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let lanes = NonZeroUsize::new(channels).ok_or(FilterError::Shape)?;
        let frames = frame_index(span.end - span.start)?;
        let stride = NonZeroUsize::new(frames).ok_or(FilterError::Shape)?;
        let mut interleaved = pools
            .get_with_len::<f32>(channels * frames)
            .map_err(BlobError::from)?;
        self.gather(span, channels, &mut interleaved)?;
        deinterleave_channel_major(&interleaved, lanes, out, stride, 0..frames);
        Ok(())
    }

    /// K-weight `planes`, read from source frame `from`, and add their powers
    /// over `span`: `cached` filters continue at `span`, fresh ones settle over
    /// the whole read. The filters then stand at the end of `span`.
    fn weigh(
        &mut self,
        planes: &mut [&mut [f32]],
        cached: Option<Run>,
        layout: ChannelLayout,
        from: u64,
        span: Range<u64>,
    ) -> Result<(), PassError> {
        let lanes = NonZeroUsize::new(planes.len()).ok_or(FilterError::Shape)?;
        let frames = planes.first().map_or(0, |plane| plane.len());
        let (mut filter, filtered) = match cached {
            Some(run) => (run.filter, frame_index(span.start - from)?),
            None => (self.filter(lanes)?, 0),
        };
        filter.process(planes, filtered..frames)?;
        self.accumulate(
            planes,
            |channel| weight(layout, channel),
            from,
            span.clone(),
            |sums, frames, power| {
                sums.frames += frames;
                sums.k_power += power;
            },
        )?;
        self.run = Some(Run {
            filter,
            next: span.end,
        });
        self.measured.insert(span);
        Ok(())
    }
}

/// Gated summaries, active bounds and resume state of the measured frames.
impl LoudnessAnalyzer {
    const SHORT_TERM_SEGMENTS: usize = 30;

    /// First and last measured frames of the segments whose unweighted mean
    /// channel power exceeds the active threshold, when this meter owns them.
    pub(crate) fn active_bounds(&self) -> Result<Option<ActiveBounds>, BlobError> {
        let Some(channels) = self
            .layout
            .filter(|_| self.bounds)
            .map(|layout| f64::from(layout.channels()))
        else {
            return Ok(None);
        };
        let threshold = 10.0_f64.powf(f64::from(ACTIVE_THRESHOLD_DBFS) / 10.0);
        let rate = u64::from(self.sample_rate.get());
        let mut active = self
            .segments
            .iter()
            .filter(|(_, sums)| sums.raw_power > threshold * channels * f64::from(sums.frames))
            .filter_map(|(&index, _)| segment_range(index, rate));
        let Some(first) = active.next() else {
            return Ok(None);
        };
        let last = active.next_back().unwrap_or_else(|| first.clone());
        let start = self
            .measured
            .overlapping(&first)
            .next()
            .map(|run| run.start.max(first.start));
        let end = self
            .measured
            .overlapping(&last)
            .next_back()
            .map(|run| run.end.min(last.end));
        start
            .zip(end)
            .map(|(start, end)| ActiveBounds::new(start, end - 1, ACTIVE_THRESHOLD_DBFS))
            .transpose()
    }

    fn blocks(&self, len: usize) -> impl Iterator<Item = f64> + '_ {
        let rate = u64::from(self.sample_rate.get());
        let mut ring = [(0.0, 0_u32); Self::SHORT_TERM_SEGMENTS];
        let mut filled = 0;
        let mut previous: Option<u64> = None;
        self.segments.iter().filter_map(move |(&index, sums)| {
            let contiguous = previous.is_some_and(|last| last + 1 == index);
            let span = segment_range(index, rate)?;
            previous = (u64::from(sums.frames) == span.end - span.start).then_some(index);
            previous?;
            filled = if contiguous { filled + 1 } else { 1 };
            ring.rotate_right(1);
            ring[0] = (sums.k_power, sums.frames);
            (filled >= len).then(|| {
                let power: f64 = ring[..len].iter().map(|(power, _)| power).sum();
                let frames: f64 = ring[..len]
                    .iter()
                    .map(|(_, frames)| f64::from(*frames))
                    .sum();
                power / frames
            })
        })
    }

    pub(crate) fn restore(&mut self, resume: LoudnessResume) -> Result<(), BlobError> {
        if resume.sample_rate != self.sample_rate
            || self.local.is_some() != resume.local.is_some()
            || self.weighted.is_some() != resume.continuous.is_some()
        {
            return Err(BlobError::Corrupt);
        }
        if resume.continuous.is_some() && !resume.retained.is_empty() {
            return Err(BlobError::Corrupt);
        }
        self.retained = resume
            .retained
            .into_iter()
            .map(|(start, block)| (start, block.into_vec()))
            .collect();
        self.segments = resume
            .segments
            .into_iter()
            .map(|(index, frames, k_power, raw_power)| {
                (
                    index,
                    Segment {
                        k_power,
                        raw_power,
                        frames,
                    },
                )
            })
            .collect();
        if let Some((local, state)) = self.local.as_mut().zip(resume.local) {
            local.restore(state, resume.layout)?;
        }
        self.layout = resume.layout;
        self.run = None;
        self.measured = resume.measured.into_iter().collect();
        self.true_peak.peak = resume.peak;
        if let Some(state) = resume.continuous {
            self.prepared_lead = state.lead.to_vec();
            self.weighted
                .as_mut()
                .ok_or(BlobError::Corrupt)?
                .restore(state)?;
        }
        Ok(())
    }

    /// Gated integrated loudness, true peak and loudness range of the
    /// complete segments so far; `None` while no block passes the gates.
    pub(crate) fn snapshot<S>(
        &self,
        pools: &PoolRegion<S>,
        finalized: Option<u64>,
    ) -> Result<Option<LoudnessSummary>, BlobError>
    where
        S: HasPool<f32>,
    {
        /// Gating blocks span four 100 ms segments.
        const MOMENTARY_SEGMENTS: usize = 4;
        const INTEGRATED_RELATIVE_LU: f64 = -10.0;
        const RANGE_RELATIVE_LU: f64 = -20.0;

        if !self.summary {
            return Ok(None);
        }

        let momentary = || self.blocks(MOMENTARY_SEGMENTS);
        let Some(threshold) = gate(momentary(), INTEGRATED_RELATIVE_LU) else {
            return Ok(None);
        };
        let (sum, count) = momentary()
            .filter(|power| *power > threshold)
            .fold((0.0, 0_u32), |(sum, count), power| (sum + power, count + 1));
        let integrated = lufs(sum / f64::from(count));

        let short_term = || self.blocks(Self::SHORT_TERM_SEGMENTS);
        let mut kept = pools.get::<f32>();
        if let Some(threshold) = gate(short_term(), RANGE_RELATIVE_LU) {
            for power in short_term().filter(|power| *power > threshold) {
                kept.try_extend_from_slice(&[lufs(power).to_f32().ok_or(BlobError::Corrupt)?])?;
            }
        }
        kept.sort_by(f32::total_cmp);
        let at = |share: f64| {
            let last = kept.len().checked_sub(1)?.to_f64()?;
            kept.get((last * share).round().to_usize()?).copied()
        };
        let range = at(0.95).zip(at(0.10)).map(|(high, low)| high - low);
        LoudnessSummary::new(
            integrated.to_f32().ok_or(BlobError::Corrupt)?,
            (20.0 * self.final_peak(pools, finalized)?.log10())
                .to_f32()
                .ok_or(BlobError::Corrupt)?,
            range,
        )
        .map(Some)
    }

    /// Flush only in-track fractional positions; checkpoint state stays unpadded.
    fn final_peak<S>(&self, pools: &PoolRegion<S>, finalized: Option<u64>) -> Result<f64, BlobError>
    where
        S: HasPool<f32>,
    {
        let Some(end) = finalized.filter(|end| *end > 0 && self.measured.covers(&(0..*end))) else {
            return Ok(self.true_peak.peak);
        };
        let channels = usize::from(self.layout.ok_or(BlobError::Corrupt)?.channels());
        let keep = frame_index(end.min(frame_count(HISTORY)?))?;
        let total = HISTORY + consts::RADIUS;
        let mut interleaved = pools.get_with_len::<f32>(channels * total)?;
        interleaved.fill(0.0);
        let tail = &mut interleaved[(HISTORY - keep) * channels..HISTORY * channels];
        if self.weighted.is_some() {
            if tail.len() != self.prepared_lead.len() {
                return Err(BlobError::Corrupt);
            }
            tail.copy_from_slice(&self.prepared_lead);
        } else {
            self.gather(end - frame_count(keep)?..end, channels, tail)?;
        }
        let mut planar = pools.get_with_len::<f32>(channels * total)?;
        let lanes = NonZeroUsize::new(channels).ok_or(BlobError::Corrupt)?;
        let stride = NonZeroUsize::new(total).ok_or(BlobError::Corrupt)?;
        deinterleave_channel_major(&interleaved, lanes, &mut planar, stride, 0..total);
        let planes: Vec<&mut [f32]> = planar.chunks_exact_mut(total).collect();
        let mut peak = self.true_peak.clone();
        peak.scan(pools, &planes, total - keep.min(consts::RADIUS), false)?;
        Ok(peak.peak)
    }

    pub(super) fn local_snapshot(
        &self,
        end: Option<u64>,
    ) -> Result<Option<crate::LocalPeakRms>, BlobError> {
        let Some((local, layout)) = self.local.as_ref().zip(self.layout) else {
            return Ok(None);
        };
        if local.origin().is_none_or(|origin| local.cursor() < origin) {
            return Ok(None);
        }
        local
            .snapshot(layout, end, &self.true_peak.filter)
            .map(Some)
    }

    pub(crate) fn write_resume(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        writer.write_u32(self.sample_rate.get());
        write_layout(&mut writer, self.layout);
        writer.write_f64(self.true_peak.peak);
        writer.write_len(self.measured.len());
        for run in self.measured.iter() {
            writer.write_u64(run.start);
            writer.write_u64(run.end);
        }
        writer.write_len(self.segments.len());
        for (index, sums) in &self.segments {
            writer.write_u64(*index);
            writer.write_u32(sums.frames);
            writer.write_f64(sums.k_power);
            writer.write_f64(sums.raw_power);
        }
        writer.write_len(self.retained.len());
        for (start, block) in &self.retained {
            writer.write_u64(*start);
            writer.write_samples(block);
        }
        writer.write_bool(self.local.is_some());
        if let Some(local) = &self.local {
            local.capture().write(&mut writer);
        }
        if let Some(stream) = &self.weighted {
            crate::blob::write_to(&stream.capture(&self.prepared_lead), &mut bytes);
        }
        bytes
    }
}

impl Default for TruePeak {
    fn default() -> Self {
        Self {
            filter: Oversampler::default(),
            peak: 0.0,
        }
    }
}

impl TruePeak {
    fn scan<S>(
        &mut self,
        _pools: &PoolRegion<S>,
        planes: &[&mut [f32]],
        measured: usize,
        initial: bool,
    ) -> Result<(), BlobError>
    where
        S: HasPool<f32>,
    {
        let lead = measured.min(HISTORY);
        for plane in planes {
            let real = plane.get(measured - lead..).ok_or(BlobError::Corrupt)?;
            if let Some(native) = real.get(lead..) {
                self.peak = native
                    .iter()
                    .fold(self.peak, |peak, sample| peak.max(f64::from(*sample).abs()));
            }
            if initial && measured <= HISTORY {
                let head = super::oversample::CENTER.min(real.len().saturating_sub(LOOKAHEAD));
                for native in 0..head {
                    for phase in 1..4 {
                        let value = self.filter.sample(phase, |index| {
                            (native + index)
                                .checked_sub(super::oversample::CENTER)
                                .map_or(0.0, |source| f64::from(real[source]))
                        });
                        self.peak = self.peak.max(value.abs());
                    }
                }
            }
            for window in real.windows(TAPS) {
                for phase in 1..4 {
                    let value = self.filter.sample(phase, |index| f64::from(window[index]));
                    self.peak = self.peak.max(value.abs());
                }
            }
        }
        Ok(())
    }
}

fn frame_count(frames: usize) -> Result<u64, BlobError> {
    frames.to_u64().ok_or(BlobError::TooLarge)
}

fn frame_index(frames: u64) -> Result<usize, BlobError> {
    frames.to_usize().ok_or(BlobError::TooLarge)
}

/// Power threshold of the absolute gate and of `relative_lu` below the mean
/// of the blocks above it; `None` when no block passes the absolute gate.
fn gate(blocks: impl Iterator<Item = f64>, relative_lu: f64) -> Option<f64> {
    const ABSOLUTE_GATE_LUFS: f64 = -70.0;

    let absolute = power(ABSOLUTE_GATE_LUFS);
    let (sum, count) = blocks
        .filter(|power| *power > absolute)
        .fold((0.0, 0_u32), |(sum, count), power| (sum + power, count + 1));
    (count > 0).then(|| absolute.max(sum / f64::from(count) * 10.0_f64.powf(relative_lu / 10.0)))
}

fn lufs(power: f64) -> f64 {
    crate::consts::LOUDNESS_OFFSET + 10.0 * power.log10()
}

fn power(lufs: f64) -> f64 {
    10.0_f64.powf((lufs - crate::consts::LOUDNESS_OFFSET) / 10.0)
}

/// BS.1770-4 channel weight of `channel` in `layout`: surrounds weigh 1.41,
/// the LFE is excluded, and front or unspecified channels weigh 1.
fn weight(layout: ChannelLayout, channel: usize) -> f64 {
    const SURROUND_WEIGHT: f64 = 1.41;

    let surround =
        Speakers::BACK_LEFT | Speakers::BACK_RIGHT | Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT;
    match layout
        .speakers()
        .and_then(|speakers| speakers.iter().nth(channel))
    {
        Some(Speakers::LFE) => 0.0,
        Some(speaker) if speaker.intersects(surround) => SURROUND_WEIGHT,
        _ => 1.0,
    }
}
